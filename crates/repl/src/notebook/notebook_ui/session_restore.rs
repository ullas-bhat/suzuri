//! Brings open notebooks back when Suzuri starts again, with the changes that were
//! never saved, also after a force quit or a crash.
//!
//! The workspace already does this for ordinary files: an item that implements
//! `SerializableItem` keeps a row in the app's database, and the workspace asks for the
//! item back from that row on the next start. This is the same for notebooks. A row
//! says which file the notebook shows and where the user was in it, and holds the cells
//! only while they differ from the file. The file itself is never written here.
//!
//! A force quit gives no warning, so the state has to be stored while the user works.
//! Two things keep that cheap:
//!
//! - It is stored at most once per `SAVE_INTERVAL`, and only when a `Stamp`, which is
//!   made without copying any text, says that something changed.
//! - Outputs are stored apart from the cells, and only the cells whose outputs changed
//!   write them again. One Plotly figure takes megabytes, which typing in some other
//!   cell must not write to disk every second.
//!
//! A kernel's memory cannot be stored, so variables are gone and cells have to be run
//! again for them.

use super::*;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use anyhow::{anyhow, bail};
use collections::HashSet;
use db::{
    sqlez::{
        bindable::{Bind, Column, StaticColumnCount},
        domain::Domain,
        statement::Statement,
        thread_safe_connection::ThreadSafeConnection,
    },
    sqlez_macros::sql,
};
use futures::channel::oneshot;
use gpui::{ListOffset, WeakEntity, Window};
use project::{MTime, project_settings::ProjectSettings};
use serde::{Deserialize, Serialize};
use workspace::{ItemId, SerializableItem, Workspace, WorkspaceDb, WorkspaceId};

/// How long changes may stay unstored, which is how much a force quit can lose.
const SAVE_INTERVAL: Duration = Duration::from_secs(1);

pub(super) fn init(cx: &mut App) {
    workspace::register_serializable_item::<NotebookEditor>(cx);
}

/// What a row holds, as JSON, so that adding something needs no database migration.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct StoredNotebook {
    /// The cells and metadata, without outputs. `None` when the file has them all.
    unsaved: Option<serde_json::Value>,
    /// The file's modification time when the unsaved cells were based on it, or `None`
    /// if the file had already changed underneath them.
    base_mtime: Option<(u64, u32)>,
    view: ViewState,
}

/// Where the user was. Cells are given by position, because a file older than format
/// 4.5 has no cell ids and its cells get new ones every time it is read.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct ViewState {
    selected_cell: usize,
    top_cell: usize,
    top_cell_offset: f32,
    collapsed_sections: Vec<usize>,
    folded_cells: Vec<usize>,
}

/// Identifies everything that is stored, without copying it. Equal stamps mean that
/// there is nothing new to store.
#[derive(Clone, PartialEq)]
struct Stamp {
    workspace_id: WorkspaceId,
    path: PathBuf,
    /// `None` when the notebook has no unsaved changes to store.
    unsaved: Option<UnsavedStamp>,
    view: ViewState,
}

#[derive(Clone, PartialEq)]
struct UnsavedStamp {
    base_mtime: Option<(u64, u32)>,
    kernel_name: Option<String>,
    cells: Vec<CellStamp>,
}

#[derive(Clone, PartialEq)]
struct CellStamp {
    id: CellId,
    /// A cell that is replaced keeps its id but becomes a new entity.
    entity: gpui::EntityId,
    text_version: Option<clock::Global>,
    execution_count: Option<i32>,
    run_groups: cell_groups::RunGroups,
    outputs_revision: usize,
}

/// Which outputs a cell has in the database.
type OutputsStamp = (gpui::EntityId, usize);

#[derive(Default)]
pub(super) struct SessionState {
    /// Known once the notebook has been stored for the first time.
    workspace_id: Option<WorkspaceId>,
    stored: Option<Stamp>,
    stored_outputs: HashMap<CellId, OutputsStamp>,
    /// Set when a write failed. The database then holds something older than `stored`
    /// and `stored_outputs` say, so everything is written again.
    write_failed: Arc<AtomicBool>,
    /// Resolves when the last write is over. Each write waits for the one before it, so
    /// that an older state never replaces a newer one.
    last_write: Option<oneshot::Receiver<()>>,
    scheduled: Option<Task<()>>,
}

struct OutputsUpdate {
    /// Every cell with stored outputs once the update is applied.
    cells: Vec<CellId>,
    changed: Vec<(CellId, Vec<nbformat::v4::Output>)>,
}

impl NotebookEditor {
    /// Stores the notebook at once when its window stops being the active one.
    ///
    /// macOS gives an app no notice of a force quit, but the Force Quit window, the Dock
    /// and Activity Monitor all take the focus first. So does switching to another app.
    pub(super) fn save_session_on_deactivation(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.save_session_if_changed(cx);
            }
        })
        .detach();
    }

    fn save_session_if_changed(&mut self, cx: &mut Context<Self>) {
        let Some(workspace_id) = self.session.workspace_id else {
            return;
        };
        if self.has_session_changes(workspace_id, cx) {
            // The workspace answers this event by calling `serialize`.
            cx.emit(());
        }
    }

    /// Stores the notebook soon if anything changed.
    ///
    /// Cells change in many places, most of them upstream code, so instead of a call in
    /// each one this runs on every render, and when a kernel sends an output, which can
    /// happen in a tab that is not drawn.
    pub(super) fn schedule_session_save(&mut self, cx: &mut Context<Self>) {
        if self.session.scheduled.is_some() {
            return;
        }
        self.session.scheduled = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SAVE_INTERVAL).await;
            this.update(cx, |this, cx| {
                this.session.scheduled = None;
                this.save_session_if_changed(cx);
            })
            .ok();
        }));
    }

    fn has_session_changes(&self, workspace_id: WorkspaceId, cx: &App) -> bool {
        self.session.write_failed.load(Ordering::SeqCst)
            || self
                .session_stamp(workspace_id, cx)
                .is_some_and(|stamp| self.session.stored.as_ref() != Some(&stamp))
    }

    fn session_stamp(&self, workspace_id: WorkspaceId, cx: &App) -> Option<Stamp> {
        let item = self.notebook_item.read(cx);
        let path = self
            .project
            .read(cx)
            .absolute_path(&item.project_path, cx)?;
        let unsaved =
            (restores_unsaved_changes(cx) && Item::is_dirty(self, cx)).then(|| UnsavedStamp {
                base_mtime: self.base_mtime(cx),
                kernel_name: disk_sync::kernel_name(&item.notebook),
                cells: self
                    .cell_order
                    .iter()
                    .filter_map(|id| Some(cell_stamp(id, self.cell_map.get(id)?, cx)))
                    .collect(),
            });
        Some(Stamp {
            workspace_id,
            path,
            unsaved,
            view: self.view_state(),
        })
    }

    fn base_mtime(&self, cx: &App) -> Option<(u64, u32)> {
        if self.is_out_of_sync(cx) {
            return None;
        }
        self.notebook_item
            .read(cx)
            .buffer
            .read(cx)
            .saved_mtime()?
            .to_seconds_and_nanos_for_persistence()
    }

    fn view_state(&self) -> ViewState {
        let scroll_top = self.cell_list.logical_scroll_top();
        let (collapsed_sections, folded_cells) = self.sections.closed_cells(&self.cell_order);
        ViewState {
            selected_cell: self.selected_cell_index,
            top_cell: scroll_top.item_ix,
            top_cell_offset: scroll_top.offset_in_item.into(),
            collapsed_sections,
            folded_cells,
        }
    }

    fn restore_view_state(&mut self, view: ViewState, cx: &mut Context<Self>) {
        // The file can have fewer cells than when the positions were stored.
        let last_cell = self.cell_order.len().saturating_sub(1);
        self.selected_cell_index = view.selected_cell.min(last_cell);
        self.sections.close_cells(
            &self.cell_order,
            &view.collapsed_sections,
            &view.folded_cells,
        );
        self.cell_list.scroll_to(if view.top_cell > last_cell {
            ListOffset {
                item_ix: last_cell,
                offset_in_item: px(0.),
            }
        } else {
            ListOffset {
                item_ix: view.top_cell,
                offset_in_item: px(view.top_cell_offset),
            }
        });
        cx.notify();
    }

    /// Puts unsaved cells back over the ones just read from the file. Saving, reloading
    /// from disk and the unsaved-changes dot then work as if the app had never closed.
    fn restore_unsaved_cells(
        &mut self,
        cells: &[nbformat::v4::Cell],
        kernel_changed: bool,
        file_changed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file_cells = self
            .notebook_item
            .read(cx)
            .notebook
            .cells
            .iter()
            .map(|cell| (cell.id().clone(), cell.clone()))
            .collect::<HashMap<_, _>>();

        let mut cell_order = Vec::with_capacity(cells.len());
        let mut cell_map = HashMap::default();
        // What the cells cannot tell by themselves once they are loaded again: outputs,
        // numbers, run groups and the kernel.
        let mut outputs_changed = kernel_changed;
        for cell in cells {
            let id = cell.id().clone();
            let restored = match (file_cells.get(&id), self.cell_map.get(&id)) {
                (Some(file_cell), Some(loaded))
                    if disk_sync::contents_without_id(file_cell)
                        == disk_sync::contents_without_id(cell) =>
                {
                    loaded.clone()
                }
                // Loaded with the file's text and then edited, so that the cell knows it
                // differs from the file. That is what makes a later change to the file a
                // conflict instead of a reason to reload.
                (Some(file_cell), _) => {
                    let mut base = cell.clone();
                    *source_mut(&mut base) = source(file_cell).to_vec();
                    outputs_changed |= matches!(cell, nbformat::v4::Cell::Raw { .. })
                        || disk_sync::contents_without_id(&base)
                            != disk_sync::contents_without_id(file_cell);
                    let restored = self.load_cell(&base, window, cx);
                    set_restored_text(&restored, source(cell).concat(), cx);
                    restored
                }
                (None, _) => self.load_cell(cell, window, cx),
            };
            if cell_map.insert(id.clone(), restored).is_none() {
                cell_order.push(id);
            }
        }

        self.cell_order = cell_order;
        self.cell_map = cell_map;
        self.cell_list.reset(self.cell_order.len());
        self.clear_cell_history();
        self.synced_contents.outputs_changed = outputs_changed;
        self.synced_contents.file_changed_while_closed = file_changed;
        cx.emit(());
        cx.notify();
    }

    /// Takes what has to be written now, and records it as stored.
    fn take_session_update(
        &mut self,
        stamp: &Stamp,
        cx: &App,
    ) -> (Option<nbformat::v4::Notebook>, OutputsUpdate) {
        let same_row = self
            .session
            .stored
            .as_ref()
            .is_some_and(|stored| stored.workspace_id == stamp.workspace_id);
        if self.session.write_failed.swap(false, Ordering::SeqCst) || !same_row {
            self.session.stored_outputs.clear();
        }

        let mut outputs = OutputsUpdate {
            cells: Vec::new(),
            changed: Vec::new(),
        };
        let mut stored_outputs = HashMap::default();
        let unsaved = stamp.unsaved.as_ref().map(|_| {
            let mut cells = Vec::with_capacity(self.cell_order.len());
            for id in &self.cell_order {
                match self.cell_map.get(id) {
                    Some(Cell::Code(code_cell)) => {
                        let entity = code_cell.entity_id();
                        let code_cell = code_cell.read(cx);
                        cells.push(code_cell.to_nbformat_cell_without_outputs(cx));
                        if !code_cell.has_outputs() {
                            continue;
                        }
                        let outputs_stamp = (entity, code_cell.outputs_revision());
                        if self.session.stored_outputs.get(id) != Some(&outputs_stamp) {
                            outputs
                                .changed
                                .push((id.clone(), code_cell.outputs_to_nbformat()));
                        }
                        outputs.cells.push(id.clone());
                        stored_outputs.insert(id.clone(), outputs_stamp);
                    }
                    Some(cell) => cells.push(cell.to_nbformat_cell(cx)),
                    None => {}
                }
            }
            nbformat::v4::Notebook {
                metadata: self.notebook_item.read(cx).notebook.metadata.clone(),
                nbformat: 4,
                nbformat_minor: 5,
                cells,
            }
        });
        self.session.stored = Some(stamp.clone());
        self.session.stored_outputs = stored_outputs;
        (unsaved, outputs)
    }
}

/// The setting that also decides this for ordinary files.
fn restores_unsaved_changes(cx: &App) -> bool {
    ProjectSettings::get_global(cx)
        .session
        .restore_unsaved_buffers
}

fn cell_stamp(id: &CellId, cell: &Cell, cx: &App) -> CellStamp {
    use crate::notebook::RunnableCell as _;

    let text_version = cell.editor(cx).and_then(|editor| {
        let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
        Some(buffer.read(cx).version())
    });
    let (entity, execution_count, run_groups, outputs_revision) = match cell {
        Cell::Code(cell) => {
            let entity = cell.entity_id();
            let cell = cell.read(cx);
            (
                entity,
                cell.execution_count(),
                cell.run_groups(),
                cell.outputs_revision(),
            )
        }
        Cell::Markdown(cell) => (cell.entity_id(), None, Default::default(), 0),
        Cell::Raw(cell) => (cell.entity_id(), None, Default::default(), 0),
    };
    CellStamp {
        id: id.clone(),
        entity,
        text_version,
        execution_count,
        run_groups,
        outputs_revision,
    }
}

fn source(cell: &nbformat::v4::Cell) -> &[String] {
    match cell {
        nbformat::v4::Cell::Markdown { source, .. }
        | nbformat::v4::Cell::Code { source, .. }
        | nbformat::v4::Cell::Raw { source, .. } => source,
    }
}

fn source_mut(cell: &mut nbformat::v4::Cell) -> &mut Vec<String> {
    match cell {
        nbformat::v4::Cell::Markdown { source, .. }
        | nbformat::v4::Cell::Code { source, .. }
        | nbformat::v4::Cell::Raw { source, .. } => source,
    }
}

/// Edits a cell's text without leaving the edit in its undo history: undoing it would
/// throw away the restored work in one step.
fn set_restored_text(cell: &Cell, text: String, cx: &mut App) {
    let buffer = cell
        .editor(cx)
        .and_then(|editor| editor.read(cx).buffer().read(cx).as_singleton());
    let Some(buffer) = buffer else {
        return;
    };
    buffer.update(cx, |buffer, cx| {
        buffer.set_text(text, cx);
        if let Some(entry) = buffer.peek_undo_stack() {
            buffer.forget_transaction(entry.transaction_id());
        }
    });
    if let Cell::Markdown(cell) = cell {
        cell.update(cx, |cell, cx| cell.reparse_markdown(cx));
    }
}

/// Whether the file already has everything that was stored as unsaved, as when the app
/// ended right after a save.
fn is_saved(unsaved: &nbformat::v4::Notebook, file: &nbformat::v4::Notebook) -> bool {
    unsaved.cells.len() == file.cells.len()
        && disk_sync::kernel_name(unsaved) == disk_sync::kernel_name(file)
        && unsaved
            .cells
            .iter()
            .zip(&file.cells)
            .all(|(a, b)| disk_sync::contents_without_id(a) == disk_sync::contents_without_id(b))
}

/// Opens the notebook that unsaved cells belong to, even when its file is gone or no
/// longer parses. The cells are then all there is, and saving writes the file again.
async fn open_notebook_item(
    project: &Entity<Project>,
    path: ProjectPath,
    has_unsaved: bool,
    cx: &mut gpui::AsyncWindowContext,
) -> Result<Entity<NotebookItem>> {
    let opened = cx
        .update(|_, cx| <NotebookItem as project::ProjectItem>::try_open(project, &path, cx))?
        .context("not a notebook")?
        .await;
    match opened {
        Err(error) if has_unsaved => {
            log::warn!("restoring a notebook without its file: {error:#}");
        }
        opened => return opened,
    }

    let buffer = project
        .update(cx, |project, cx| project.open_buffer(path.clone(), cx))
        .await?;
    project.update(cx, |project, cx| {
        let entry_id = project.entry_for_path(&path, cx).map(|entry| entry.id);
        Ok(cx.new(|cx| NotebookItem {
            project_path: path,
            languages: project.languages().clone(),
            notebook: nbformat::v4::Notebook {
                metadata: Default::default(),
                nbformat: 4,
                nbformat_minor: 5,
                cells: Vec::new(),
            },
            // Matches no entry in the project.
            id: entry_id.unwrap_or(ProjectEntryId::MAX),
            synced_version: buffer.read(cx).version(),
            buffer,
        }))
    })
}

impl SerializableItem for NotebookEditor {
    fn serialized_item_kind() -> &'static str {
        "NotebookEditor"
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        // The outputs go with their notebook, by `ON DELETE CASCADE`.
        let db = NotebookSessionDb::global(cx);
        workspace::delete_unloaded_items(alive_items, workspace_id, "notebook_sessions", &db, cx)
    }

    fn deserialize(
        project: Entity<Project>,
        _workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = NotebookSessionDb::global(cx);
        let restores_unsaved_changes = restores_unsaved_changes(cx);
        window.spawn(cx, async move |cx| {
            let (path, mut stored, outputs) = cx
                .background_spawn(async move { db.load(item_id, workspace_id) })
                .await?;
            // SUZURI: as for ordinary files; see `suzuri_recovery`.
            if cx.update(|_, cx| suzuri_recovery::should_skip_restore(&path, cx))? {
                bail!(
                    "not restoring {}: Suzuri crashed twice right after opening it",
                    path.display()
                );
            }
            if !restores_unsaved_changes {
                stored.unsaved = None;
            }
            let unsaved = stored
                .unsaved
                .map(|unsaved| unsaved_notebook(unsaved, outputs))
                .transpose()?;

            let (worktree, relative_path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(path.clone(), false, cx)
                })
                .await?;
            let project_path = ProjectPath {
                worktree_id: worktree.read_with(cx, |worktree, _| worktree.id()),
                path: relative_path,
            };
            let item = open_notebook_item(&project, project_path, unsaved.is_some(), cx).await?;

            cx.update(|window, cx| {
                let unsaved = unsaved.filter(|unsaved| !is_saved(unsaved, &item.read(cx).notebook));
                let kernel_changed = unsaved.as_ref().is_some_and(|unsaved| {
                    disk_sync::kernel_name(unsaved)
                        != disk_sync::kernel_name(&item.read(cx).notebook)
                });
                let mtime = item.read(cx).buffer.read(cx).saved_mtime();
                let file_changed = stored.base_mtime.is_none()
                    || mtime.and_then(MTime::to_seconds_and_nanos_for_persistence)
                        != stored.base_mtime;
                if let Some(unsaved) = &unsaved {
                    // Before the notebook is created, because that starts the kernel
                    // named here, which may be one that was chosen but not saved.
                    item.update(cx, |item, _| {
                        item.notebook.metadata = unsaved.metadata.clone();
                    });
                }
                cx.new(|cx| {
                    let mut notebook = Self::new(project, item, window, cx);
                    if let Some(unsaved) = &unsaved {
                        notebook.restore_unsaved_cells(
                            &unsaved.cells,
                            kernel_changed,
                            file_changed,
                            window,
                            cx,
                        );
                    }
                    notebook.restore_view_state(stored.view, cx);
                    notebook
                })
            })
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        // Returning `None` as the window closes makes the workspace ask about saving.
        if closing && !restores_unsaved_changes(cx) {
            return None;
        }
        let workspace_id = workspace.database_id()?;
        self.session.workspace_id = Some(workspace_id);
        let changed = self.has_session_changes(workspace_id, cx);
        if !changed && !closing {
            return None;
        }

        let (done, is_done) = oneshot::channel::<()>();
        let previous_write = self.session.last_write.replace(is_done);
        let write_failed = self.session.write_failed.clone();
        if !changed {
            // The window closes once this resolves, so wait for the write under way.
            return Some(cx.background_spawn(async move {
                if let Some(previous_write) = previous_write {
                    previous_write.await.ok();
                }
                drop(done);
                if write_failed.load(Ordering::SeqCst) {
                    bail!("failed to store the notebook's unsaved changes");
                }
                Ok(())
            }));
        }

        let stamp = self.session_stamp(workspace_id, cx)?;
        let (unsaved, outputs) = self.take_session_update(&stamp, cx);
        let base_mtime = stamp
            .unsaved
            .as_ref()
            .and_then(|unsaved| unsaved.base_mtime);
        let Stamp { path, view, .. } = stamp;
        let db = NotebookSessionDb::global(cx);
        Some(cx.background_spawn(async move {
            if let Some(previous_write) = previous_write {
                previous_write.await.ok();
            }
            let result = async {
                let stored = StoredNotebook {
                    unsaved: unsaved.map(serde_json::to_value).transpose()?,
                    base_mtime,
                    view,
                };
                db.store(item_id, workspace_id, path, stored, outputs).await
            }
            .await;
            if result.is_err() {
                write_failed.store(true, Ordering::SeqCst);
            }
            drop(done);
            result.context("failed to store the notebook's session")
        }))
    }

    fn should_serialize(&self, _event: &Self::Event) -> bool {
        true
    }
}

/// Joins the cells with their outputs again.
fn unsaved_notebook(
    mut unsaved: serde_json::Value,
    mut outputs: HashMap<String, String>,
) -> Result<nbformat::v4::Notebook> {
    let cells = unsaved
        .get_mut("cells")
        .and_then(|cells| cells.as_array_mut());
    for cell in cells.into_iter().flatten() {
        let outputs = cell
            .get("id")
            .and_then(|id| id.as_str())
            .and_then(|id| outputs.remove(id));
        if let Some(outputs) = outputs {
            cell["outputs"] = serde_json::from_str(&outputs)?;
        }
    }
    serde_json::from_value(unsaved).context("failed to read the stored notebook")
}

pub(super) struct NotebookSessionDb(ThreadSafeConnection);

impl Domain for NotebookSessionDb {
    const NAME: &str = stringify!(NotebookSessionDb);

    const MIGRATIONS: &[&str] = &[sql!(
        CREATE TABLE notebook_sessions (
            workspace_id INTEGER NOT NULL,
            item_id INTEGER NOT NULL,
            path BLOB NOT NULL,
            state TEXT NOT NULL,
            PRIMARY KEY(workspace_id, item_id),
            FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
            ON DELETE CASCADE
            ON UPDATE CASCADE
        ) STRICT;

        CREATE TABLE notebook_session_outputs (
            workspace_id INTEGER NOT NULL,
            item_id INTEGER NOT NULL,
            cell_id TEXT NOT NULL,
            outputs TEXT NOT NULL,
            PRIMARY KEY(workspace_id, item_id, cell_id),
            FOREIGN KEY(workspace_id, item_id)
            REFERENCES notebook_sessions(workspace_id, item_id)
            ON DELETE CASCADE
            ON UPDATE CASCADE
        ) STRICT;
    )];
}

db::static_connection!(NotebookSessionDb, [WorkspaceDb]);

impl NotebookSessionDb {
    fn load(
        &self,
        item_id: ItemId,
        workspace_id: WorkspaceId,
    ) -> Result<(PathBuf, StoredNotebook, HashMap<String, String>)> {
        let (path, state) = self.select_row_bound::<_, (PathBuf, String)>(sql!(
            SELECT path, state FROM notebook_sessions
            WHERE workspace_id = ? AND item_id = ?
        ))?((workspace_id, item_id))?
        .with_context(|| format!("no stored notebook for item {item_id}"))?;
        let outputs = self.select_bound::<_, (String, String)>(sql!(
            SELECT cell_id, outputs FROM notebook_session_outputs
            WHERE workspace_id = ? AND item_id = ?
        ))?((workspace_id, item_id))?;
        Ok((
            path,
            serde_json::from_str(&state)?,
            outputs.into_iter().collect(),
        ))
    }

    async fn store(
        &self,
        item_id: ItemId,
        workspace_id: WorkspaceId,
        path: PathBuf,
        stored: StoredNotebook,
        outputs: OutputsUpdate,
    ) -> Result<()> {
        let state = serde_json::to_string(&stored)?;
        let changed = outputs
            .changed
            .into_iter()
            .map(|(id, outputs)| Ok((id.to_string(), serde_json::to_string(&outputs)?)))
            .collect::<Result<Vec<_>>>()?;
        let cells = outputs
            .cells
            .iter()
            .map(|id| id.to_string())
            .collect::<HashSet<_>>();

        // All or nothing, so that a force quit halfway leaves the state before it.
        self.write(move |connection| {
            connection.with_savepoint("store_notebook_session", || {
                connection.exec_bound(sql!(
                    INSERT INTO notebook_sessions (workspace_id, item_id, path, state)
                    VALUES (?1, ?2, ?3, ?4)
                    ON CONFLICT DO UPDATE SET path = ?3, state = ?4
                ))?((workspace_id, item_id, path, state))?;

                let mut stored_cells = connection.select_bound::<_, String>(sql!(
                    SELECT cell_id FROM notebook_session_outputs
                    WHERE workspace_id = ? AND item_id = ?
                ))?((workspace_id, item_id))?
                .into_iter()
                .collect::<HashSet<_>>();
                for cell in stored_cells.difference(&cells) {
                    connection.exec_bound(sql!(
                        DELETE FROM notebook_session_outputs
                        WHERE workspace_id = ? AND item_id = ? AND cell_id = ?
                    ))?((workspace_id, item_id, cell.as_str()))?;
                }
                for (cell, outputs) in changed {
                    connection.exec_bound(sql!(
                        INSERT INTO notebook_session_outputs
                            (workspace_id, item_id, cell_id, outputs)
                        VALUES (?1, ?2, ?3, ?4)
                        ON CONFLICT DO UPDATE SET outputs = ?4
                    ))?((workspace_id, item_id, cell.as_str(), outputs))?;
                    stored_cells.insert(cell);
                }
                // Outputs written earlier are taken to be there still. Failing here has
                // everything written again.
                if !cells.is_subset(&stored_cells) {
                    return Err(anyhow!("outputs stored earlier are missing"));
                }
                Ok(())
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::super::disk_sync::tests::{cell_editor, edit_cell, notebook_json, sources, state};
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext};
    use project::Fs as _;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use workspace::{AppState, MultiWorkspace, OpenOptions, OpenVisible, open_paths};

    const FOLDER: &str = path!("/project");
    const NOTEBOOK: &str = path!("/project/test.ipynb");

    /// Starts the app on a folder that holds one notebook.
    async fn start(contents: &str, cx: &mut TestAppContext) -> Arc<AppState> {
        let app_state = cx.update(|cx| {
            let app_state = AppState::test(cx);
            cx.set_global(db::AppDatabase::test_new());
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::notebook::init(cx);
            // Without a test's own choice, a notebook saves itself.
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.workspace.autosave = Some(settings::AutosaveSetting::Off);
                });
            });
            ReplStore::init(app_state.fs.clone(), cx);
            app_state
        });
        app_state
            .fs
            .as_fake()
            .insert_tree(FOLDER, json!({ "test.ipynb": contents }))
            .await;
        cx.executor().allow_parking();
        app_state
    }

    /// Opens the folder's window, with whatever the last session left in it.
    async fn open_window(
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, VisualTestContext) {
        open_window_with(&[FOLDER], app_state, cx).await
    }

    async fn open_window_with(
        paths: &[&str],
        app_state: &Arc<AppState>,
        cx: &mut TestAppContext,
    ) -> (Entity<Workspace>, VisualTestContext) {
        let paths = paths.iter().map(PathBuf::from).collect::<Vec<_>>();
        cx.update(|cx| open_paths(&paths, app_state.clone(), OpenOptions::default(), cx))
            .await
            .unwrap();
        cx.run_until_parked();
        let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
        let workspace = window
            .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
            .unwrap();
        (workspace, VisualTestContext::from_window(window.into(), cx))
    }

    async fn open_notebook(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<NotebookEditor> {
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_abs_path(
                    PathBuf::from(NOTEBOOK),
                    OpenOptions {
                        visible: Some(OpenVisible::None),
                        ..Default::default()
                    },
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        restored_notebook(workspace, cx).expect("the notebook should be open")
    }

    fn restored_notebook(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Option<Entity<NotebookEditor>> {
        workspace.read_with(cx, |workspace, cx| {
            workspace.items_of_type::<NotebookEditor>(cx).next()
        })
    }

    /// Lets the changes be stored, without anything that a normal quit would do.
    fn wait_for_save(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            cx.executor().advance_clock(SAVE_INTERVAL);
            cx.run_until_parked();
        }
    }

    /// Takes the window away without asking or telling anything in it.
    fn force_quit(cx: &mut VisualTestContext) {
        cx.update(|window, _| window.remove_window());
        cx.run_until_parked();
    }

    fn push_output(notebook: &Entity<NotebookEditor>, text: &str, cx: &mut VisualTestContext) {
        notebook.update_in(cx, |notebook, window, cx| {
            let Some(Cell::Code(cell)) = notebook.cell_map.get(&notebook.cell_order[0]).cloned()
            else {
                panic!("expected a code cell");
            };
            cell.update(cx, |cell, cx| cell.show_kernel_error(text, window, cx));
            notebook.outputs_changed(cx);
        });
    }

    fn notebook_as_json(notebook: &Entity<NotebookEditor>, cx: &VisualTestContext) -> String {
        notebook.read_with(cx, |notebook, cx| {
            serde_json::to_string(&notebook.to_notebook(cx)).unwrap()
        })
    }

    #[gpui::test]
    async fn test_unsaved_changes_survive_a_force_quit(cx: &mut TestAppContext) {
        let contents = notebook_json(&["one", "two", "three"], true);
        let app_state = start(&contents, cx).await;
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = open_notebook(&workspace, &mut window).await;

        edit_cell(&notebook, 1, "two\nedited", &mut window);
        push_output(&notebook, "an output", &mut window);
        notebook.update_in(&mut window, |notebook, window, cx| {
            notebook.selected_cell_index = 2;
            notebook.delete_cell(window, cx);
            notebook.add_code_block(window, cx);
        });
        edit_cell(&notebook, 2, "new", &mut window);
        let before = notebook_as_json(&notebook, &window);
        assert!(before.contains("an output"));
        wait_for_save(&mut window);
        drop((workspace, notebook));
        force_quit(&mut window);

        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).expect("its tab comes back");
        assert_eq!(sources(&notebook, &window), ["one", "two\nedited", "new"]);
        assert_eq!(notebook_as_json(&notebook, &window), before);
        assert_eq!(state(&notebook, &window), (true, false));
        assert_eq!(
            notebook.read_with(&window, |notebook, _| notebook.selected_cell_index),
            2
        );
        let fs = app_state.fs.as_fake();
        assert_eq!(
            fs.load(Path::new(NOTEBOOK)).await.unwrap(),
            contents,
            "only the user saves the file"
        );

        // Undoing in a restored cell does not take the restored text away.
        cell_editor(&notebook, 1, &window).update_in(&mut window, |editor, window, cx| {
            editor.undo(&editor::actions::Undo, window, cx);
            assert_eq!(editor.text(cx), "two\nedited");
        });

        // The restored notebook is stored again under its new id, so a second force
        // quit without any change in between loses nothing.
        wait_for_save(&mut window);
        drop((workspace, notebook));
        force_quit(&mut window);
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert_eq!(notebook_as_json(&notebook, &window), before);

        let project = workspace.read_with(&window, |workspace, _| workspace.project().clone());
        notebook
            .update_in(&mut window, |notebook, window, cx| {
                notebook.save(SaveOptions::default(), project, window, cx)
            })
            .await
            .unwrap();
        window.run_until_parked();
        assert_eq!(state(&notebook, &window), (false, false));
        let saved = fs.load(Path::new(NOTEBOOK)).await.unwrap();
        assert!(saved.contains("edited") && saved.contains("an output"));

        // Saved, so the file is what comes back, including what is written to it while
        // the app is closed.
        wait_for_save(&mut window);
        drop((workspace, notebook));
        force_quit(&mut window);
        fs.insert_file(NOTEBOOK, notebook_json(&["agent"], true).into_bytes())
            .await;
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert_eq!(sources(&notebook, &window), ["agent"]);
        assert_eq!(state(&notebook, &window), (false, false));
    }

    #[gpui::test]
    async fn test_a_file_changed_while_closed_is_a_conflict(cx: &mut TestAppContext) {
        let app_state = start(&notebook_json(&["one"], true), cx).await;
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = open_notebook(&workspace, &mut window).await;
        edit_cell(&notebook, 0, "mine", &mut window);
        wait_for_save(&mut window);
        drop((workspace, notebook));
        force_quit(&mut window);

        app_state
            .fs
            .as_fake()
            .insert_file(NOTEBOOK, notebook_json(&["agent"], true).into_bytes())
            .await;
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert_eq!(sources(&notebook, &window), ["mine"]);
        assert_eq!(state(&notebook, &window), (true, true));

        // Still a conflict after another force quit, though the file did not change again.
        wait_for_save(&mut window);
        drop((workspace, notebook));
        force_quit(&mut window);
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert_eq!(state(&notebook, &window), (true, true));

        let project = workspace.read_with(&window, |workspace, _| workspace.project().clone());
        notebook
            .update_in(&mut window, |notebook, window, cx| {
                notebook.reload(project, window, cx)
            })
            .await
            .unwrap();
        window.run_until_parked();
        assert_eq!(sources(&notebook, &window), ["agent"]);
        assert_eq!(state(&notebook, &window), (false, false));
    }

    /// Nothing but an output, the kernel's name and what is closed or scrolled to: the
    /// changes no cell's text shows.
    #[gpui::test]
    async fn test_outputs_kernel_and_view_are_restored(cx: &mut TestAppContext) {
        let app_state = start(&notebook_json(&["one", "two", "three"], true), cx).await;
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = open_notebook(&workspace, &mut window).await;
        push_output(&notebook, "an output", &mut window);
        let view = ViewState {
            selected_cell: 1,
            folded_cells: vec![2],
            ..Default::default()
        };
        notebook.update(&mut window, |notebook, cx| {
            notebook.notebook_item.update(cx, |item, _| {
                item.notebook.metadata.kernelspec = serde_json::from_value(json!({
                    "display_name": "Course", "name": "course", "language": "python",
                }))
                .unwrap();
            });
            notebook.restore_view_state(view.clone(), cx);
        });
        wait_for_save(&mut window);
        drop((workspace, notebook));
        force_quit(&mut window);

        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert!(notebook_as_json(&notebook, &window).contains("an output"));
        assert_eq!(state(&notebook, &window), (true, false));
        notebook.read_with(&window, |notebook, cx| {
            assert_eq!(notebook.view_state(), view);
            assert_eq!(
                disk_sync::kernel_name(&notebook.notebook_item.read(cx).notebook).as_deref(),
                Some("course")
            );
        });
    }

    /// Opening the Force Quit window deactivates the app's own.
    #[gpui::test]
    async fn test_deactivating_the_window_stores_at_once(cx: &mut TestAppContext) {
        let app_state = start(&notebook_json(&["one"], true), cx).await;
        let (workspace, mut window) = open_window(&app_state, cx).await;
        window.update(|window, _| window.activate_window());
        let notebook = open_notebook(&workspace, &mut window).await;
        wait_for_save(&mut window);

        edit_cell(&notebook, 0, "mine", &mut window);
        window.deactivate_window();
        // Less than `SAVE_INTERVAL`, so the regular save has not run.
        window.executor().advance_clock(SAVE_INTERVAL / 4);
        window.run_until_parked();
        drop((workspace, notebook));
        force_quit(&mut window);

        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert_eq!(sources(&notebook, &window), ["mine"]);
    }

    /// `suzuri folder folder/test.ipynb`, run again after a normal quit.
    #[gpui::test]
    async fn test_starting_with_the_folder_and_the_notebook(cx: &mut TestAppContext) {
        let app_state = start(&notebook_json(&["one"], true), cx).await;
        let paths = [FOLDER, NOTEBOOK];
        let (workspace, mut window) = open_window_with(&paths, &app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        edit_cell(&notebook, 0, "mine", &mut window);
        let may_quit = workspace
            .update_in(&mut window, |workspace, window, cx| {
                workspace.prepare_to_close(workspace::CloseIntent::Quit, window, cx)
            })
            .await
            .unwrap();
        assert!(may_quit && !window.has_pending_prompt());
        workspace
            .update_in(&mut window, |workspace, window, cx| {
                workspace.flush_serialization(window, cx)
            })
            .await;
        drop((workspace, notebook));
        force_quit(&mut window);

        let (workspace, mut window) = open_window_with(&paths, &app_state, cx).await;
        let notebooks = workspace.read_with(&window, |workspace, cx| {
            workspace.items_of_type::<NotebookEditor>(cx).count()
        });
        assert_eq!(notebooks, 1, "the notebook is not opened twice");
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert_eq!(sources(&notebook, &window), ["mine"]);
        assert_eq!(state(&notebook, &window), (true, false));
    }

    /// Notebooks older than format 4.5 get new cell ids each time they are read.
    #[gpui::test]
    async fn test_a_notebook_without_cell_ids_is_restored(cx: &mut TestAppContext) {
        let app_state = start(&notebook_json(&["one", "two"], false), cx).await;
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = open_notebook(&workspace, &mut window).await;
        edit_cell(&notebook, 1, "edited", &mut window);
        wait_for_save(&mut window);
        drop((workspace, notebook));
        force_quit(&mut window);

        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert_eq!(sources(&notebook, &window), ["one", "edited"]);
        assert_eq!(state(&notebook, &window), (true, false));
    }

    #[gpui::test]
    async fn test_unsaved_changes_survive_their_file(cx: &mut TestAppContext) {
        let app_state = start(&notebook_json(&["one"], true), cx).await;
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = open_notebook(&workspace, &mut window).await;
        edit_cell(&notebook, 0, "mine", &mut window);
        wait_for_save(&mut window);
        drop((workspace, notebook));
        force_quit(&mut window);

        let fs = app_state.fs.as_fake();
        fs.remove_file(Path::new(NOTEBOOK), Default::default())
            .await
            .unwrap();
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert_eq!(sources(&notebook, &window), ["mine"]);

        let project = workspace.read_with(&window, |workspace, _| workspace.project().clone());
        notebook
            .update_in(&mut window, |notebook, window, cx| {
                notebook.save(SaveOptions::default(), project, window, cx)
            })
            .await
            .unwrap();
        window.run_until_parked();
        assert!(fs.load(Path::new(NOTEBOOK)).await.unwrap().contains("mine"));
    }

    /// Typing must not write every output to the database again.
    #[gpui::test]
    async fn test_only_changed_outputs_are_written(cx: &mut TestAppContext) {
        let app_state = start(&notebook_json(&["one", "two"], true), cx).await;
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = open_notebook(&workspace, &mut window).await;
        push_output(&notebook, "first", &mut window);
        wait_for_save(&mut window);

        let pending_update = |notebook: &Entity<NotebookEditor>, cx: &mut VisualTestContext| {
            notebook.update(cx, |notebook, cx| {
                let workspace_id = notebook.session.workspace_id.unwrap();
                let stamp = notebook.session_stamp(workspace_id, cx).unwrap();
                let changed = notebook.session.stored.as_ref() != Some(&stamp);
                let (_, outputs) = notebook.take_session_update(&stamp, cx);
                (changed, outputs.cells.len(), outputs.changed.len())
            })
        };
        assert_eq!(pending_update(&notebook, &mut window), (false, 1, 0));
        edit_cell(&notebook, 1, "typed", &mut window);
        assert_eq!(pending_update(&notebook, &mut window), (true, 1, 0));
        push_output(&notebook, "second", &mut window);
        assert_eq!(pending_update(&notebook, &mut window), (true, 1, 1));
        notebook
            .read_with(&window, |notebook, _| notebook.session.write_failed.clone())
            .store(true, Ordering::SeqCst);
        assert_eq!(pending_update(&notebook, &mut window), (false, 1, 1));
    }

    #[gpui::test]
    async fn test_the_setting_turns_it_off(cx: &mut TestAppContext) {
        let app_state = start(&notebook_json(&["one"], true), cx).await;
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .session
                        .get_or_insert_default()
                        .restore_unsaved_buffers = Some(false);
                });
            });
        });
        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = open_notebook(&workspace, &mut window).await;
        edit_cell(&notebook, 0, "mine", &mut window);
        wait_for_save(&mut window);
        let asks_on_quit = workspace.update(&mut window, |workspace, cx| {
            notebook.update(cx, |notebook, cx| {
                SerializableItem::serialize(notebook, workspace, 1, true, cx).is_none()
            })
        });
        assert!(asks_on_quit);
        drop((workspace, notebook));
        force_quit(&mut window);

        let (workspace, mut window) = open_window(&app_state, cx).await;
        let notebook = restored_notebook(&workspace, &mut window).unwrap();
        assert_eq!(sources(&notebook, &window), ["one"]);
        assert_eq!(state(&notebook, &window), (false, false));
    }
}
