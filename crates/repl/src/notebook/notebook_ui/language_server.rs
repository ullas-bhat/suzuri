//! Python language support for code cells: completions, hovers and definitions.
//!
//! Each cell is an editor of its own whose buffer has no file, so no language server
//! is ever told about it, and one that was told would see each cell as a separate
//! program. Here the code cells are joined, in order, into one hidden Python document
//! that the project's language servers open as if it were a file beside the notebook.
//! Nothing writes it to disk.
//!
//! A cell occupies whole lines of the document, and every line keeps its length, so a
//! position in one is a row offset away from the same position in the other. The cells'
//! editors get providers that translate each request and its response that way.

use super::*;
use std::{borrow::Cow, cell::RefCell, ops::Range};

use collections::HashSet;
use editor::{
    Addon, CompletionContext, CompletionProvider, Editor, GotoDefinitionKind, RenameTarget,
    SelectionEffects, SemanticsProvider, scroll::Autoscroll,
};
use gpui::{Subscription, WeakEntity, Window};
use language::{
    Bias, Buffer, BufferEvent, BufferId, BufferRow, Capability, DiagnosticSourceKind, DiskState,
    LanguageServerId, Point as TextPoint, ToOffset as _, ToPoint as _, Transaction, range_from_lsp,
};
use project::{
    Completion, CompletionResponse, CompletionSource, DocumentHighlight, Hover, InlayHint,
    InvalidationStrategy, Location, LocationLink, ProjectTransaction,
    lsp_store::{
        BufferSemanticTokens, CacheInlayHints, DocumentDiagnosticsUpdate, LspStore, LspStoreEvent,
        OpenLspBufferHandle,
    },
};

type TextAnchor = language::Anchor;

/// Cell magics whose cell is still Python after its first line.
const PYTHON_CELL_MAGICS: &[&str] = &["capture", "prun", "python", "python3", "time", "timeit"];

pub(super) struct CellsDocument {
    project: WeakEntity<Project>,
    notebook: WeakEntity<NotebookEditor>,
    notebook_path: Option<ProjectPath>,
    cells: Vec<DocumentCell>,
    /// Whether `cells` gained, lost or moved cells since the document was last written.
    cells_changed: bool,
    document: Option<OpenDocument>,
    /// The interpreter of the notebook's kernel, when it is a local Python one.
    kernel_python: Option<PathBuf>,
    /// The environment this notebook chose for the project, if it chose one.
    chosen_environment: Option<SharedString>,
    /// `None` until the environment has been looked at for the current kernel.
    environment_task: Option<Task<()>>,
}

struct DocumentCell {
    id: CellId,
    buffer: Entity<Buffer>,
    /// The first of the document's rows that this cell occupies.
    start_row: u32,
    row_count: u32,
    /// The cell's lines in the document, and the version of `buffer` they were made from.
    text: String,
    text_version: Option<clock::Global>,
    is_python: bool,
    _subscription: Subscription,
}

struct OpenDocument {
    buffer: Entity<Buffer>,
    _language_servers: OpenLspBufferHandle,
    _diagnostics: Subscription,
}

/// A cell's text as the language server should see it: with the lines that only
/// IPython understands commented out. Lines keep their count and their length.
struct CellText {
    text: String,
    is_python: bool,
}

fn python_text(source: &str) -> CellText {
    let mut lines = source.split('\n').collect::<Vec<_>>();
    let first_line = lines.iter().position(|line| !line.trim().is_empty());
    if let Some(magic) = first_line.and_then(|index| lines[index].strip_prefix("%%")) {
        let name = magic.split_whitespace().next().unwrap_or_default();
        if !PYTHON_CELL_MAGICS.contains(&name) {
            lines.fill("");
            return CellText {
                text: lines.join("\n"),
                is_python: false,
            };
        }
    }

    let mut text = String::with_capacity(source.len());
    for (index, line) in lines.into_iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        let code = line.trim_start();
        let indentation = &line[..line.len() - code.len()];
        // `%` and `!=` can also start the continuation of a Python expression.
        let is_magic = code
            .strip_prefix('%')
            .is_some_and(|rest| rest.starts_with(|c: char| c == '%' || c.is_alphabetic()))
            || (code.starts_with('!') && !code.starts_with("!="))
            || code.starts_with('?');
        if is_magic {
            text.push_str(indentation);
            text.push('#');
            text.push_str(&code[1..]);
        } else if !code.starts_with('#')
            && let Some(help) = line.strip_suffix('?')
        {
            let help_without_marks = help.trim_end_matches('?');
            text.push_str(help_without_marks);
            text.extend(std::iter::repeat_n(
                ' ',
                line.len() - help_without_marks.len(),
            ));
        } else {
            text.push_str(line);
        }
    }
    CellText {
        text,
        is_python: true,
    }
}

impl NotebookEditor {
    /// Starts keeping the cells' document in step with the cells. Everything that adds,
    /// removes, moves or replaces cells notifies, so nothing else has to call this.
    pub(super) fn init_language_server(&mut self, cx: &mut Context<Self>) {
        // A remote project's language servers run on the other machine, which would
        // have to be sent the document first.
        if !self.project.read(cx).is_local() {
            return;
        }
        let project = self.project.downgrade();
        let notebook = cx.weak_entity();
        self.cells_document = Some(cx.new(|_| CellsDocument {
            project,
            notebook,
            notebook_path: None,
            cells: Vec::new(),
            cells_changed: false,
            document: None,
            kernel_python: None,
            chosen_environment: None,
            environment_task: None,
        }));
        cx.observe_self(|this, cx| this.update_cells_document(cx))
            .detach();
        self.update_cells_document(cx);
    }

    fn update_cells_document(&mut self, cx: &mut Context<Self>) {
        let Some(document) = self.cells_document.clone() else {
            return;
        };
        let cells = self
            .cell_order
            .iter()
            .filter_map(|id| match self.cell_map.get(id)? {
                Cell::Code(cell) => Some((id.clone(), cell.read(cx).editor().clone())),
                Cell::Markdown(_) | Cell::Raw(_) => None,
            })
            .collect::<Vec<_>>();
        let path = self.notebook_item.read(cx).project_path.clone();
        let kernel_python = self.kernel_python();
        document.update(cx, |document, cx| {
            document.set_cells(path, cells, cx);
            document.set_kernel_python(kernel_python, cx);
        });
    }

    /// The interpreter of the notebook's kernel, when it is a local Python one.
    pub(super) fn kernel_python(&self) -> Option<PathBuf> {
        match &self.kernel_specification {
            Some(KernelSpecification::PythonEnv(environment)) => Some(environment.path.clone()),
            Some(KernelSpecification::Jupyter(kernel)) => {
                kernel.kernelspec.argv.first().map(PathBuf::from)
            }
            _ => None,
        }
    }

    /// Goes to where a definition is: a cell of this notebook, or another file.
    fn open_definition(&mut self, target: Location, window: &mut Window, cx: &mut Context<Self>) {
        let cell = self.cell_order.iter().enumerate().find_map(|(index, id)| {
            let editor = self.cell_map.get(id)?.editor(cx)?;
            let buffer = editor.read(cx).buffer().read(cx).as_singleton()?;
            (buffer == target.buffer).then(|| (index, editor.clone()))
        });
        let editor = if let Some((index, editor)) = cell {
            let was_hidden = self.is_cell_hidden(index) || self.is_cell_folded(index);
            self.selected_cell_index = index;
            self.notebook_mode = NotebookMode::Edit;
            window.focus(&editor.focus_handle(cx), cx);
            // Opens the cell if it was hidden, now that it is the one being edited.
            self.sync_sections(cx);
            let row = target.range.start.to_point(target.buffer.read(cx)).row;
            self.reveal_row_in_cell(index, row, was_hidden, &editor, window, cx);
            editor
        } else {
            let Some(workspace) = workspace::Workspace::for_window(window, cx) else {
                return;
            };
            workspace.update(cx, |workspace, cx| {
                workspace.open_project_item::<Editor>(
                    None,
                    target.buffer.clone(),
                    true,
                    true,
                    false,
                    true,
                    window,
                    cx,
                )
            })
        };
        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            if let Some(start) = snapshot.anchor_in_buffer(target.range.start) {
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()),
                    window,
                    cx,
                    |selections| selections.select_anchor_ranges([start..start]),
                );
            }
        });
        cx.notify();
    }

    /// A cell's editor is as tall as its text, so scrolling to one of its rows is up to
    /// the list of cells. The list does not know the height of a cell that `was_hidden`
    /// yet, so whether its row is in view cannot be told.
    fn reveal_row_in_cell(
        &mut self,
        index: usize,
        row: u32,
        was_hidden: bool,
        editor: &Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let line_height = editor.update(cx, |editor, cx| {
            editor
                .style(cx)
                .text
                .line_height_in_pixels(window.rem_size())
        });
        let row_offset = line_height * row as f32;
        let viewport = self.cell_list.viewport_bounds();
        let is_visible = self.cell_list.bounds_for_item(index).is_some_and(|bounds| {
            let top = bounds.top() + row_offset;
            top >= viewport.top() && top + line_height * 3. <= viewport.bottom()
        });
        if was_hidden || !is_visible {
            self.cell_list.scroll_to(gpui::ListOffset {
                item_ix: index,
                offset_in_item: (row_offset - viewport.size.height / 3.).max(px(0.)),
            });
        }
    }
}

impl CellsDocument {
    fn set_cells(
        &mut self,
        notebook_path: ProjectPath,
        cells: Vec<(CellId, Entity<Editor>)>,
        cx: &mut Context<Self>,
    ) {
        if self.notebook_path.as_ref() != Some(&notebook_path) {
            // The language server resolves imports relative to the document.
            self.notebook_path = Some(notebook_path);
            self.document = None;
        }

        let mut buffers = Vec::with_capacity(cells.len());
        for (id, editor) in cells {
            if let Some(buffer) = editor.read(cx).buffer().read(cx).as_singleton() {
                buffers.push((id, editor, buffer));
            }
        }
        let unchanged = self.document.is_some()
            && self.cells.len() == buffers.len()
            && self
                .cells
                .iter()
                .zip(&buffers)
                .all(|(cell, (_, _, buffer))| cell.buffer == *buffer);
        if unchanged {
            return;
        }

        let mut previous = std::mem::take(&mut self.cells)
            .into_iter()
            .map(|cell| (cell.buffer.entity_id(), cell))
            .collect::<HashMap<_, _>>();
        for (id, editor, buffer) in buffers {
            let cell = match previous.remove(&buffer.entity_id()) {
                Some(cell) => DocumentCell { id, ..cell },
                None => {
                    self.attach_to_editor(&editor, cx);
                    DocumentCell {
                        id,
                        _subscription: cx.subscribe(&buffer, Self::handle_cell_event),
                        buffer,
                        start_row: 0,
                        row_count: 0,
                        text: String::new(),
                        text_version: None,
                        is_python: false,
                    }
                }
            };
            self.cells.push(cell);
        }
        self.cells_changed = true;
        self.update_text(cx);
    }

    fn set_kernel_python(&mut self, kernel_python: Option<PathBuf>, cx: &mut Context<Self>) {
        if self.kernel_python != kernel_python {
            self.kernel_python = kernel_python;
            self.environment_task = None;
        }
        self.update_environment(cx);
    }

    /// Points the language servers at the environment the notebook runs in, which is where
    /// the packages it imports are.
    ///
    /// The project has one environment for all its Python files. Zed picks it when a
    /// Python file is first shown, and never does for a notebook. So a notebook picks it
    /// when nothing else has, and changes only a choice of its own.
    fn update_environment(&mut self, cx: &mut Context<Self>) {
        if self.document.is_none() || self.environment_task.is_some() {
            return;
        }
        let kernel_python = self.kernel_python.clone();
        self.environment_task = Some(cx.spawn(async move |this, cx| {
            Self::choose_environment(this, kernel_python, cx).await;
        }));
    }

    async fn choose_environment(
        this: WeakEntity<Self>,
        kernel_python: Option<PathBuf>,
        cx: &mut gpui::AsyncApp,
    ) -> Option<()> {
        let language = language::LanguageName::new_static("Python");
        let (project, mut path) = this
            .read_with(cx, |this, _| {
                Some((this.project.upgrade()?, this.notebook_path.clone()?))
            })
            .ok()??;
        path.path = path.path.parent()?.into();

        let active = project.read_with(cx, |project, cx| {
            project.active_toolchain(path.clone(), language.clone(), cx)
        });
        if let Some(active) = active.await {
            let is_own_choice = this
                .read_with(cx, |this, _| {
                    this.chosen_environment.as_ref() == Some(&active.path)
                })
                .ok()?;
            let is_wanted = kernel_python
                .as_ref()
                .is_none_or(|python| python == Path::new(active.path.as_ref()));
            if !is_own_choice || is_wanted {
                return None;
            }
        }

        let available = project.read_with(cx, |project, cx| {
            project.available_toolchains(path.clone(), language, cx)
        });
        let available = available.await?;
        let environments = available.toolchains.toolchains;
        let environment = match kernel_python {
            Some(python) => environments
                .into_iter()
                .find(|environment| python == Path::new(environment.path.as_ref()))?,
            None => environments.into_iter().next()?,
        };
        this.update(cx, |this, _| {
            this.chosen_environment = Some(environment.path.clone());
        })
        .ok()?;
        let path = ProjectPath {
            path: available.root_path,
            ..path
        };
        project
            .update(cx, |project, cx| {
                project.activate_toolchain(path, environment, cx)
            })
            .await
    }

    fn attach_to_editor(&self, editor: &Entity<Editor>, cx: &mut Context<Self>) {
        let provider = Rc::new(CellLanguageProvider {
            document: cx.weak_entity(),
            project: self.project.clone(),
        });
        let addon = CellDefinitions {
            notebook: self.notebook.clone(),
        };
        editor.update(cx, |editor, _| {
            editor.set_completion_provider(Some(provider.clone()));
            editor.set_semantics_provider(Some(provider));
            editor.register_addon(addon);
        });
    }

    fn handle_cell_event(
        &mut self,
        _: Entity<Buffer>,
        event: &BufferEvent,
        cx: &mut Context<Self>,
    ) {
        if matches!(
            event,
            BufferEvent::Edited { .. } | BufferEvent::LanguageChanged(_)
        ) {
            self.update_text(cx);
        }
    }

    /// Makes the document hold what the cells hold now.
    ///
    /// Every request calls this, and highlights are requested whenever the cursor moves,
    /// so it reads only the cells whose text changed and stops there if there are none.
    fn update_text(&mut self, cx: &mut Context<Self>) {
        let python = self.cells.iter().find_map(|cell| {
            let language = cell.buffer.read(cx).language()?;
            (language.name().as_ref() == "Python").then(|| language.clone())
        });
        let Some(python) = python else {
            self.document = None;
            return;
        };

        let mut is_current = self.document.is_some() && !self.cells_changed;
        for cell in &mut self.cells {
            let buffer = cell.buffer.read(cx);
            let version = buffer.version();
            if cell.text_version.as_ref() == Some(&version) {
                continue;
            }
            let CellText { text, is_python } = python_text(&buffer.text());
            cell.row_count = text.matches('\n').count() as u32 + 1;
            cell.text = text;
            cell.is_python = is_python;
            cell.text_version = Some(version);
            is_current = false;
        }
        if is_current {
            return;
        }
        self.cells_changed = false;

        let mut text = String::new();
        let mut row = 0;
        for cell in &mut self.cells {
            cell.start_row = row;
            row += cell.row_count;
            text.push_str(&cell.text);
            text.push('\n');
        }

        match &self.document {
            Some(document) => document
                .buffer
                .update(cx, |buffer, cx| replace_changed_text(buffer, &text, cx)),
            None => {
                self.document = self.open_document(&text, python, cx);
                self.update_environment(cx);
            }
        }
    }

    fn open_document(
        &self,
        text: &str,
        language: Arc<Language>,
        cx: &mut Context<Self>,
    ) -> Option<OpenDocument> {
        let project = self.project.upgrade()?;
        let notebook_path = self.notebook_path.as_ref()?;
        let worktree = project
            .read(cx)
            .worktree_for_id(notebook_path.worktree_id, cx)?;

        // Two panes can show the same notebook, each with cells of its own, and a
        // language server takes one document per path.
        let unique_id = cx.entity_id().as_u64();
        let file_name = format!(
            "{}.{unique_id}.py",
            notebook_path.path.file_name().unwrap_or("notebook.ipynb"),
        );
        let file_name = util::rel_path::RelPath::from_unix_str(&file_name).log_err()?;
        let path: Arc<util::rel_path::RelPath> = match notebook_path.path.parent() {
            Some(parent) => parent.join(file_name).into(),
            None => file_name.into_arc(),
        };

        let buffer = project.update(cx, |project, cx| {
            project.create_local_buffer(text, Some(language), false, cx)
        });
        let file = project::File {
            worktree: worktree.clone(),
            path: path.clone(),
            disk_state: DiskState::New,
            // The project finds an open buffer by its path, as it does to follow a
            // definition into this one, only when the buffer's file has an entry.
            // This id is not in the worktree, whose own ids count up from zero.
            entry_id: Some(ProjectEntryId::from_usize(usize::MAX - unique_id as usize)),
            is_local: true,
            is_private: false,
        };
        buffer.update(cx, |buffer, cx| {
            // Keeps it from being reported as a file with unsaved changes.
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer.file_updated(Arc::new(file), cx);
        });

        let uri = lsp::Uri::from_file_path(worktree.read(cx).absolutize(&path)).ok()?;
        let project_path = ProjectPath {
            worktree_id: notebook_path.worktree_id,
            path,
        };
        let lsp_store = project.read(cx).lsp_store();
        // The project would list problems under a file that does not exist.
        let diagnostics = cx.subscribe(&lsp_store, move |_, lsp_store, event, cx| {
            if let LspStoreEvent::DiagnosticsUpdated { server_id, paths } = event
                && paths.contains(&project_path)
            {
                lsp_store.update(cx, |lsp_store, cx| {
                    lsp_store
                        .merge_lsp_diagnostics(
                            DiagnosticSourceKind::Pushed,
                            vec![DocumentDiagnosticsUpdate {
                                diagnostics: lsp::PublishDiagnosticsParams::new(
                                    uri.clone(),
                                    Vec::new(),
                                    None,
                                ),
                                result_id: None,
                                registration_id: None,
                                server_id: *server_id,
                                disk_based_sources: Cow::Borrowed(&[]),
                            }],
                            |_, _, _| false,
                            cx,
                        )
                        .log_err();
                });
            }
        });
        let language_servers = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        Some(OpenDocument {
            buffer,
            _language_servers: language_servers,
            _diagnostics: diagnostics,
        })
    }

    fn document_position(
        &self,
        buffer: &Entity<Buffer>,
        position: TextAnchor,
        cx: &App,
    ) -> Option<(Entity<Buffer>, TextAnchor)> {
        let cell = self.cells.iter().find(|cell| cell.buffer == *buffer)?;
        if !cell.is_python {
            return None;
        }
        let point = position.to_point(buffer.read(cx));
        let document = self.document.as_ref()?.buffer.clone();
        let snapshot = document.read(cx);
        let point = snapshot.clip_point(
            TextPoint::new(cell.start_row + point.row, point.column),
            Bias::Left,
        );
        let anchor = snapshot.anchor_after(point);
        Some((document, anchor))
    }

    /// The cell holding a range of the document, with the range in that cell. A range
    /// that runs past the end of its cell is cut off there.
    fn cell_range(
        &self,
        range: Range<TextPoint>,
        cx: &App,
    ) -> Option<(&DocumentCell, Range<TextAnchor>)> {
        let index = self
            .cells
            .partition_point(|cell| cell.start_row <= range.start.row)
            .checked_sub(1)?;
        let cell = self.cells.get(index)?;
        if range.start.row >= cell.start_row + cell.row_count {
            return None;
        }
        let buffer = cell.buffer.read(cx);
        let to_cell = |point: TextPoint| {
            let point = if point.row >= cell.start_row + cell.row_count {
                buffer.max_point()
            } else {
                TextPoint::new(point.row - cell.start_row, point.column)
            };
            buffer.clip_point(point, Bias::Left)
        };
        let start = buffer.anchor_before(to_cell(range.start));
        let end = buffer.anchor_after(to_cell(range.end));
        Some((cell, start..end))
    }

    fn range_in_cell(
        &self,
        range: &Range<TextAnchor>,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Option<Range<TextAnchor>> {
        let document = self.document.as_ref()?.buffer.read(cx);
        let range = range.start.to_point(document)..range.end.to_point(document);
        let (cell, range) = self.cell_range(range, cx)?;
        (cell.buffer == *buffer).then_some(range)
    }

    fn location_in_cell(&self, location: Location, cx: &App) -> Option<Location> {
        let Some(document) = &self.document else {
            return Some(location);
        };
        if location.buffer != document.buffer {
            return Some(location);
        }
        let document = document.buffer.read(cx);
        let range = location.range.start.to_point(document)..location.range.end.to_point(document);
        let (cell, range) = self.cell_range(range, cx)?;
        Some(Location {
            buffer: cell.buffer.clone(),
            range,
        })
    }

    /// Translates the definitions a language server found. A notebook often assigns the
    /// same name in several cells. Of those, this keeps the last one above the cursor,
    /// which is the one in effect when the cells are run in order.
    fn definitions_in_cells(
        &self,
        links: Vec<LocationLink>,
        position: TextAnchor,
        cx: &App,
    ) -> Vec<LocationLink> {
        let Some(document) = &self.document else {
            return Vec::new();
        };
        let snapshot = document.buffer.read(cx);
        let position = position.to_offset(snapshot);
        let (mut in_cells, mut links): (Vec<_>, Vec<_>) = links
            .into_iter()
            .partition(|link| link.target.buffer == document.buffer);
        in_cells.sort_by_key(|link| link.target.range.start.to_offset(snapshot));
        let above = in_cells
            .iter()
            .rposition(|link| link.target.range.end.to_offset(snapshot) < position);
        if !in_cells.is_empty() {
            links.insert(0, in_cells.swap_remove(above.unwrap_or(0)));
        }
        links
            .into_iter()
            .filter_map(|link| {
                Some(LocationLink {
                    origin: link
                        .origin
                        .and_then(|origin| self.location_in_cell(origin, cx)),
                    target: self.location_in_cell(link.target, cx)?,
                })
            })
            .collect()
    }

    fn completion_in_cell(
        &self,
        mut completion: Completion,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Option<Completion> {
        completion.replace_range = self.range_in_cell(&completion.replace_range, buffer, cx)?;
        completion.match_start = completion.match_start.and_then(|start| {
            let range = self.range_in_cell(&(start..start), buffer, cx)?;
            Some(range.start)
        });
        if let CompletionSource::Lsp { insert_range, .. } = &mut completion.source {
            *insert_range = insert_range
                .take()
                .and_then(|range| self.range_in_cell(&range, buffer, cx));
        }
        Some(completion)
    }

    /// Makes the edits that come with a completion, such as adding an import, which can
    /// be in a cell above. Returns the transaction in the completion's own cell.
    fn apply_edits(
        &self,
        mut edits: Vec<(Range<TextPoint>, String)>,
        completion_buffer: &Entity<Buffer>,
        push_to_history: bool,
        cx: &mut Context<Self>,
    ) -> Option<Transaction> {
        edits.sort_by_key(|(range, _)| (range.start, range.end));
        let mut edits_by_cell: Vec<(Entity<Buffer>, Vec<_>)> = Vec::new();
        for (mut range, text) in edits {
            // An import goes to the top of the document, which can be a `%%bash` cell
            // that the server sees as blank lines. Move it to the first Python below.
            let cell_below = self
                .cells
                .iter()
                .find(|cell| range.start.row < cell.start_row + cell.row_count && cell.is_python);
            if let Some(cell) = cell_below
                && range.start.row < cell.start_row
            {
                let start = TextPoint::new(cell.start_row, 0);
                range = start..start;
            }
            let Some((cell, range)) = self.cell_range(range, cx) else {
                continue;
            };
            let buffer = cell.buffer.clone();
            match edits_by_cell.last_mut() {
                Some((last_buffer, edits)) if *last_buffer == buffer => edits.push((range, text)),
                _ => edits_by_cell.push((buffer, vec![(range, text)])),
            }
        }

        let mut completion_transaction = None;
        for (buffer, edits) in edits_by_cell {
            let is_completion_buffer = buffer == *completion_buffer;
            let transaction = buffer.update(cx, |buffer, cx| {
                buffer.finalize_last_transaction();
                buffer.start_transaction();
                buffer.edit(edits, None, cx);
                buffer.end_transaction(cx)?;
                let transaction = buffer.finalize_last_transaction()?.clone();
                if is_completion_buffer && !push_to_history {
                    buffer.forget_transaction(transaction.id);
                }
                Some(transaction)
            });
            if is_completion_buffer {
                completion_transaction = transaction;
            }
        }
        completion_transaction
    }
}

/// Edits only the text between the first and last difference, so that anchors in the
/// rest stay where they are and the language server is sent little.
fn replace_changed_text(buffer: &mut Buffer, new_text: &str, cx: &mut Context<Buffer>) {
    let old_text = buffer.text();
    if old_text == new_text {
        return;
    }
    let mut start = old_text
        .bytes()
        .zip(new_text.bytes())
        .take_while(|(old, new)| old == new)
        .count();
    while !old_text.is_char_boundary(start) || !new_text.is_char_boundary(start) {
        start -= 1;
    }
    let mut suffix = old_text[start..]
        .bytes()
        .rev()
        .zip(new_text[start..].bytes().rev())
        .take_while(|(old, new)| old == new)
        .count();
    while !old_text.is_char_boundary(old_text.len() - suffix)
        || !new_text.is_char_boundary(new_text.len() - suffix)
    {
        suffix -= 1;
    }
    let old_range = start..old_text.len() - suffix;
    let replacement = new_text[start..new_text.len() - suffix].to_string();
    buffer.edit([(old_range, replacement)], None, cx);
}

/// Opens the definitions found from a cell. The editor would open another cell's buffer
/// in a tab of its own.
struct CellDefinitions {
    notebook: WeakEntity<NotebookEditor>,
}

impl Addon for CellDefinitions {
    fn open_definition(
        &self,
        target: &Location,
        window: &mut Window,
        cx: &mut Context<Editor>,
    ) -> bool {
        let notebook = self.notebook.clone();
        let target = target.clone();
        window.defer(cx, move |window, cx| {
            notebook
                .update(cx, |notebook, cx| {
                    notebook.open_definition(target, window, cx)
                })
                .log_err();
        });
        true
    }

    fn to_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Answers a cell editor's language requests from the cells' document.
struct CellLanguageProvider {
    document: WeakEntity<CellsDocument>,
    project: WeakEntity<Project>,
}

impl CellLanguageProvider {
    fn document_position(
        &self,
        buffer: &Entity<Buffer>,
        position: TextAnchor,
        cx: &mut App,
    ) -> Option<(Entity<CellsDocument>, Entity<Buffer>, TextAnchor)> {
        let cells = self.document.upgrade()?;
        let (document, position) = cells.update(cx, |cells, cx| {
            // The request can come before the event for the edit that caused it.
            cells.update_text(cx);
            cells.document_position(buffer, position, cx)
        })?;
        Some((cells, document, position))
    }

    fn lsp_store(&self, cx: &App) -> Option<Entity<LspStore>> {
        Some(self.project.upgrade()?.read(cx).lsp_store())
    }

    fn document_buffer(&self, cx: &App) -> Option<Entity<Buffer>> {
        let cells = self.document.upgrade()?;
        Some(cells.read(cx).document.as_ref()?.buffer.clone())
    }
}

impl CompletionProvider for CellLanguageProvider {
    fn completions(
        &self,
        buffer: &Entity<Buffer>,
        buffer_position: TextAnchor,
        trigger: CompletionContext,
        _: &mut Window,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Vec<CompletionResponse>>> {
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Ok(Vec::new()));
        };
        let Some((cells, document, position)) = self.document_position(buffer, buffer_position, cx)
        else {
            return Task::ready(Ok(Vec::new()));
        };
        let responses = project.update(cx, |project, cx| {
            project.completions(&document, position, trigger, cx)
        });
        let buffer = buffer.clone();
        cx.spawn(async move |_, cx| {
            let mut responses = responses.await?;
            cells.read_with(cx, |cells, cx| {
                for response in &mut responses {
                    response.completions = std::mem::take(&mut response.completions)
                        .into_iter()
                        .filter_map(|completion| cells.completion_in_cell(completion, &buffer, cx))
                        .collect();
                }
            });
            Ok(responses)
        })
    }

    fn resolve_completions(
        &self,
        buffer: Entity<Buffer>,
        completion_indices: Vec<usize>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        cx: &mut Context<Editor>,
    ) -> Task<Result<bool>> {
        let (Some(lsp_store), Some(document)) = (self.lsp_store(cx), self.document_buffer(cx))
        else {
            return Task::ready(Ok(false));
        };
        // Words from the cell itself are resolved with anchors into its own buffer.
        let (from_server, from_cell) = completion_indices.into_iter().partition(|index| {
            completions
                .borrow()
                .get(*index)
                .is_some_and(|completion| completion.source.server_id().is_some())
        });
        let (from_server, from_cell) = lsp_store.update(cx, |lsp_store, cx| {
            (
                lsp_store.resolve_completions(document, from_server, completions.clone(), cx),
                lsp_store.resolve_completions(buffer, from_cell, completions, cx),
            )
        });
        cx.spawn(async move |_, _| {
            let from_cell = from_cell.await?;
            Ok(from_server.await? || from_cell)
        })
    }

    fn apply_additional_edits_for_completion(
        &self,
        buffer: Entity<Buffer>,
        completions: Rc<RefCell<Box<[Completion]>>>,
        completion_index: usize,
        push_to_history: bool,
        _: Vec<Range<TextAnchor>>,
        cx: &mut Context<Editor>,
    ) -> Task<Result<Option<Transaction>>> {
        let is_from_server = completions
            .borrow()
            .get(completion_index)
            .is_some_and(|completion| completion.source.server_id().is_some());
        let (true, Some(cells), Some(lsp_store), Some(document)) = (
            is_from_server,
            self.document.upgrade(),
            self.lsp_store(cx),
            self.document_buffer(cx),
        ) else {
            return Task::ready(Ok(None));
        };
        let resolved = lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.resolve_completions(
                document.clone(),
                vec![completion_index],
                completions.clone(),
                cx,
            )
        });
        cx.spawn(async move |_, cx| {
            resolved.await?;
            let edits = completions
                .borrow()
                .get(completion_index)
                .and_then(|completion| {
                    let CompletionSource::Lsp { lsp_completion, .. } = &completion.source else {
                        return None;
                    };
                    lsp_completion.additional_text_edits.clone()
                })
                .unwrap_or_default();
            if edits.is_empty() {
                return Ok(None);
            }
            Ok(cells.update(cx, |cells, cx| {
                let snapshot = document.read(cx).snapshot();
                let edits = edits
                    .into_iter()
                    .map(|edit| {
                        let range = range_from_lsp(edit.range);
                        let start = snapshot.clip_point_utf16(range.start, Bias::Left);
                        let end = snapshot.clip_point_utf16(range.end, Bias::Left);
                        let range = snapshot.point_utf16_to_point(start)
                            ..snapshot.point_utf16_to_point(end);
                        (range, edit.new_text)
                    })
                    .collect();
                cells.apply_edits(edits, &buffer, push_to_history, cx)
            }))
        })
    }

    fn is_completion_trigger(
        &self,
        buffer: &Entity<Buffer>,
        position: TextAnchor,
        text: &str,
        trigger_in_words: bool,
        cx: &mut Context<Editor>,
    ) -> bool {
        let Some(project) = self.project.upgrade() else {
            return false;
        };
        // The characters a server asks for are recorded on the document only.
        self.document_buffer(cx)
            .is_some_and(|document| document.read(cx).completion_triggers().contains(text))
            || project.is_completion_trigger(buffer, position, text, trigger_in_words, cx)
    }

    fn show_snippets(&self) -> bool {
        true
    }
}

impl SemanticsProvider for CellLanguageProvider {
    fn hover(
        &self,
        buffer: &Entity<Buffer>,
        position: TextAnchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<Hover>>>> {
        let project = self.project.upgrade()?;
        let (cells, document, position) = self.document_position(buffer, position, cx)?;
        let hovers = project.update(cx, |project, cx| project.hover(&document, position, cx));
        let buffer = buffer.clone();
        Some(cx.spawn(async move |cx| {
            let mut hovers = hovers.await?;
            cells.read_with(cx, |cells, cx| {
                for hover in &mut hovers {
                    hover.range = hover
                        .range
                        .take()
                        .and_then(|range| cells.range_in_cell(&range, &buffer, cx));
                }
            });
            Some(hovers)
        }))
    }

    fn signature_help(
        &self,
        buffer: &Entity<Buffer>,
        position: TextAnchor,
        cx: &mut App,
    ) -> Option<Task<Option<Vec<project::lsp_command::SignatureHelp>>>> {
        let lsp_store = self.lsp_store(cx)?;
        let (_, document, position) = self.document_position(buffer, position, cx)?;
        // The answer holds no positions, so there is nothing to translate back.
        Some(lsp_store.update(cx, |lsp_store, cx| {
            lsp_store.signature_help(&document, position, cx)
        }))
    }

    fn document_highlights(
        &self,
        buffer: &Entity<Buffer>,
        position: TextAnchor,
        cx: &mut App,
    ) -> Option<Task<Result<Vec<DocumentHighlight>>>> {
        let project = self.project.upgrade()?;
        let (cells, document, position) = self.document_position(buffer, position, cx)?;
        let highlights = project.update(cx, |project, cx| {
            project.document_highlights(&document, position, cx)
        });
        let buffer = buffer.clone();
        Some(cx.spawn(async move |cx| {
            let highlights = highlights.await?;
            Ok(cells.read_with(cx, |cells, cx| {
                highlights
                    .into_iter()
                    .filter_map(|highlight| {
                        Some(DocumentHighlight {
                            range: cells.range_in_cell(&highlight.range, &buffer, cx)?,
                            kind: highlight.kind,
                        })
                    })
                    .collect()
            }))
        }))
    }

    fn definitions(
        &self,
        buffer: &Entity<Buffer>,
        position: TextAnchor,
        kind: GotoDefinitionKind,
        cx: &mut App,
    ) -> Option<Task<Result<Option<Vec<LocationLink>>>>> {
        let (cells, document, position) = self.document_position(buffer, position, cx)?;
        let links = SemanticsProvider::definitions(&self.project, &document, position, kind, cx)?;
        Some(cx.spawn(async move |cx| {
            let Some(links) = links.await? else {
                return Ok(None);
            };
            Ok(Some(cells.read_with(cx, |cells, cx| {
                cells.definitions_in_cells(links, position, cx)
            })))
        }))
    }

    // Not offered in cells.

    fn inline_values(
        &self,
        _: Entity<Buffer>,
        _: Range<TextAnchor>,
        _: &mut App,
    ) -> Option<Task<Result<Vec<InlayHint>>>> {
        None
    }

    fn applicable_inlay_chunks(
        &self,
        _: &Entity<Buffer>,
        _: &[Range<TextAnchor>],
        _: &mut App,
    ) -> Vec<Range<BufferRow>> {
        Vec::new()
    }

    fn invalidate_inlay_hints(&self, _: &HashSet<BufferId>, _: &mut App) {}

    fn inlay_hints(
        &self,
        _: InvalidationStrategy,
        _: Entity<Buffer>,
        _: Vec<Range<TextAnchor>>,
        _: Option<(clock::Global, HashSet<Range<BufferRow>>)>,
        _: &mut App,
    ) -> Option<HashMap<Range<BufferRow>, Task<Result<CacheInlayHints>>>> {
        None
    }

    fn semantic_tokens(
        &self,
        _: Entity<Buffer>,
        _: &mut App,
    ) -> Option<Shared<Task<std::result::Result<BufferSemanticTokens, Arc<anyhow::Error>>>>> {
        None
    }

    fn supports_inlay_hints(&self, _: &Entity<Buffer>, _: &mut App) -> bool {
        false
    }

    fn supports_semantic_tokens(&self, _: &Entity<Buffer>, _: &mut App) -> bool {
        false
    }

    fn range_for_rename(
        &self,
        _: &Entity<Buffer>,
        _: TextAnchor,
        _: &mut App,
    ) -> Task<Result<Option<RenameTarget>>> {
        Task::ready(Ok(None))
    }

    fn perform_rename(
        &self,
        _: &Entity<Buffer>,
        _: TextAnchor,
        _: String,
        _: Option<LanguageServerId>,
        _: &mut App,
    ) -> Option<Task<Result<ProjectTransaction>>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::disk_sync::tests::{cell_editor, edit_cell, notebook_json, open_notebook};
    use super::*;
    use futures::StreamExt as _;
    use gpui::{TestAppContext, VisualTestContext};
    use language::FakeLspAdapter;
    use std::time::Duration;

    #[test]
    fn suzuri_ipython_syntax_is_hidden_from_the_language_server() {
        for (source, expected) in [
            ("import os\nos.path", "import os\nos.path"),
            ("%matplotlib inline\nx = 1", "#matplotlib inline\nx = 1"),
            ("if a:\n    !ls -l", "if a:\n    #ls -l"),
            ("?print\nprint??", "#print\nprint  "),
            ("# why?", "# why?"),
            // Python that only looks like a magic.
            ("x = (a\n  % b\n  != c)", "x = (a\n  % b\n  != c)"),
            ("%%time\nx = 1", "#%time\nx = 1"),
        ] {
            let result = python_text(source);
            assert_eq!(result.text, expected);
            assert_eq!(result.text.len(), source.len());
            assert!(result.is_python);
        }
        let shell = python_text("%%bash\necho hi");
        assert_eq!(shell.text, "\n");
        assert!(!shell.is_python);
    }

    /// Opens a notebook whose language server records the document it was sent.
    async fn open_python_notebook<'a>(
        sources: &[&str],
        cx: &'a mut TestAppContext,
    ) -> (
        Entity<Project>,
        Entity<NotebookEditor>,
        lsp::FakeLanguageServer,
        &'a mut VisualTestContext,
    ) {
        let mut json: serde_json::Value =
            serde_json::from_str(&notebook_json(sources, true)).unwrap();
        json["metadata"]["language_info"] = serde_json::json!({ "name": "python" });
        let (_, project, notebook, cx) = open_notebook(json.to_string(), cx).await;
        let languages = project.read_with(cx, |project, _| project.languages().clone());
        let mut servers = languages.register_fake_lsp(
            "Python",
            FakeLspAdapter {
                capabilities: lsp::ServerCapabilities {
                    completion_provider: Some(lsp::CompletionOptions {
                        trigger_characters: Some(vec![".".to_string()]),
                        resolve_provider: Some(true),
                        ..Default::default()
                    }),
                    definition_provider: Some(lsp::OneOf::Left(true)),
                    signature_help_provider: Some(Default::default()),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        languages.add(languages::language(
            "python",
            tree_sitter_python::LANGUAGE.into(),
        ));
        notebook.update(cx, |notebook, cx| notebook.refresh_language(cx));
        cx.run_until_parked();
        let server = servers.next().await.unwrap();
        cx.run_until_parked();
        (project, notebook, server, cx)
    }

    fn document(notebook: &Entity<NotebookEditor>, cx: &VisualTestContext) -> Entity<Buffer> {
        notebook.read_with(cx, |notebook, cx| {
            let cells = notebook.cells_document.as_ref().unwrap().read(cx);
            cells.document.as_ref().unwrap().buffer.clone()
        })
    }

    fn document_text(notebook: &Entity<NotebookEditor>, cx: &VisualTestContext) -> String {
        document(notebook, cx).read_with(cx, |document, _| document.text())
    }

    fn lsp_range(row: u32, start: u32, end: u32) -> lsp::Range {
        lsp::Range::new(lsp::Position::new(row, start), lsp::Position::new(row, end))
    }

    #[gpui::test]
    async fn suzuri_language_server_sees_the_cells_as_one_document(cx: &mut TestAppContext) {
        let (project, notebook, mut server, cx) =
            open_python_notebook(&["def f():\n    pass", "f()"], cx).await;
        let opened = server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document;
        assert_eq!(opened.text, "def f():\n    pass\nf()\n");
        assert_eq!(opened.language_id, "python");
        assert!(opened.uri.as_str().ends_with(".py"));

        edit_cell(&notebook, 0, "def g():\n    pass\n", cx);
        cx.run_until_parked();
        assert_eq!(document_text(&notebook, cx), "def g():\n    pass\n\nf()\n");

        notebook.update_in(cx, |notebook, window, cx| {
            notebook.selected_cell_index = 0;
            notebook.move_cell_down(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(document_text(&notebook, cx), "f()\ndef g():\n    pass\n\n");

        notebook.update_in(cx, |notebook, window, cx| notebook.delete_cell(window, cx));
        cx.run_until_parked();
        assert_eq!(document_text(&notebook, cx), "f()\n");

        // The document must not look like a file with unsaved changes.
        project.read_with(cx, |project, cx| {
            assert_eq!(project.dirty_buffers(cx).count(), 0);
        });
    }

    #[gpui::test]
    async fn suzuri_changing_a_cells_type_updates_the_document(cx: &mut TestAppContext) {
        let (_, notebook, _server, cx) = open_python_notebook(&["x = 1", "y = 2"], cx).await;
        notebook.update_in(cx, |notebook, window, cx| {
            notebook.selected_cell_index = 0;
            notebook.change_cell_type(cell_commands::markdown_cell, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(document_text(&notebook, cx), "y = 2\n");

        notebook.update_in(cx, |notebook, window, cx| {
            notebook.change_cell_type(cell_commands::code_cell, window, cx);
        });
        cx.run_until_parked();
        assert_eq!(document_text(&notebook, cx), "x = 1\ny = 2\n");
        // The cell has a new editor, which must answer requests as the others do.
        cell_editor(&notebook, 0, cx).read_with(cx, |editor, _| {
            assert!(editor.addon::<CellDefinitions>().is_some());
        });
    }

    #[gpui::test]
    async fn suzuri_problems_in_the_hidden_document_are_not_listed(cx: &mut TestAppContext) {
        let (project, _notebook, mut server, cx) = open_python_notebook(&["x"], cx).await;
        let uri = server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document
            .uri;
        server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams::new(
            uri,
            vec![lsp::Diagnostic {
                range: lsp_range(0, 0, 1),
                severity: Some(lsp::DiagnosticSeverity::ERROR),
                message: lsp::DiagnosticMessage::String("undefined".to_string()),
                ..Default::default()
            }],
            None,
        ));
        cx.run_until_parked();
        project.read_with(cx, |project, cx| {
            assert_eq!(project.diagnostic_summary(false, cx).error_count, 0);
        });
    }

    #[gpui::test]
    async fn suzuri_definition_in_another_cell_selects_that_cell(cx: &mut TestAppContext) {
        // `f` is defined twice above its use, and once below it.
        let (_, notebook, server, cx) = open_python_notebook(
            &["def f(): pass", "\ndef f(): pass", "f()", "def f(): pass"],
            cx,
        )
        .await;
        server.set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
            let params = params.text_document_position_params;
            assert_eq!(params.position, lsp::Position::new(3, 0));
            let uri = params.text_document.uri;
            Ok(Some(lsp::GotoDefinitionResponse::Array(
                [4, 0, 2]
                    .map(|row| lsp::Location::new(uri.clone(), lsp_range(row, 4, 5)))
                    .to_vec(),
            )))
        });

        let editor = cell_editor(&notebook, 2, cx);
        let navigated = editor.update_in(cx, |editor, window, cx| {
            editor.go_to_definition(&Default::default(), window, cx)
        });
        navigated.await.unwrap();
        cx.run_until_parked();

        notebook.read_with(cx, |notebook, _| {
            assert_eq!(notebook.selected_cell_index, 1)
        });
        cell_editor(&notebook, 1, cx).update_in(cx, |editor, window, cx| {
            assert!(editor.focus_handle(cx).is_focused(window));
            let head = editor
                .selections
                .newest::<TextPoint>(&editor.display_snapshot(cx))
                .head();
            assert_eq!(head, TextPoint::new(1, 4));
        });
    }

    #[gpui::test]
    async fn suzuri_definition_in_a_hidden_cell_opens_that_cell(cx: &mut TestAppContext) {
        let (_, notebook, server, cx) =
            open_python_notebook(&["# A", "def f(): pass", "# B", "f()"], cx).await;
        server.set_request_handler::<lsp::request::GotoDefinition, _, _>(|params, _| async move {
            let uri = params.text_document_position_params.text_document.uri;
            Ok(Some(lsp::GotoDefinitionResponse::Scalar(
                // The headings are not part of the document.
                lsp::Location::new(uri, lsp_range(0, 4, 5)),
            )))
        });
        notebook.update_in(cx, |notebook, window, cx| {
            for index in [0, 2] {
                notebook.selected_cell_index = index;
                notebook.change_cell_type(cell_commands::markdown_cell, window, cx);
            }
        });
        cx.run_until_parked();

        for hide_section in [true, false] {
            notebook.update_in(cx, |notebook, window, cx| {
                if hide_section {
                    notebook.selected_cell_index = 0;
                    notebook.collapse_section(&sections::CollapseSection, window, cx);
                } else {
                    notebook.selected_cell_index = 1;
                    notebook.toggle_selected_cell_folded(&sections::ToggleCellHidden, window, cx);
                }
                notebook.selected_cell_index = 3;
                assert!(notebook.is_cell_hidden(1) || notebook.is_cell_folded(1));
            });
            let navigated = cell_editor(&notebook, 3, cx).update_in(cx, |editor, window, cx| {
                editor.go_to_definition(&Default::default(), window, cx)
            });
            navigated.await.unwrap();
            cx.run_until_parked();
            notebook.read_with(cx, |notebook, _| {
                assert_eq!(notebook.selected_cell_index, 1);
                assert!(!notebook.is_cell_hidden(1) && !notebook.is_cell_folded(1));
            });
        }
    }

    #[gpui::test]
    async fn suzuri_parameters_are_requested_while_typing_arguments(cx: &mut TestAppContext) {
        let (_, notebook, server, cx) = open_python_notebook(&["def f(a, b): pass", "f"], cx).await;
        let positions = Arc::new(std::sync::Mutex::new(Vec::new()));
        server.set_request_handler::<lsp::request::SignatureHelpRequest, _, _>({
            let positions = positions.clone();
            move |params, _| {
                positions
                    .lock()
                    .unwrap()
                    .push(params.text_document_position_params.position);
                async move {
                    Ok(Some(lsp::SignatureHelp {
                        signatures: vec![lsp::SignatureInformation {
                            label: "(a, b) -> None".to_string(),
                            documentation: None,
                            parameters: None,
                            active_parameter: None,
                        }],
                        active_signature: Some(0),
                        active_parameter: Some(0),
                    }))
                }
            }
        });

        let editor = cell_editor(&notebook, 1, cx);
        editor.update_in(cx, |editor, window, cx| {
            editor.move_to_end(&Default::default(), window, cx)
        });
        for text in ["(", "1", ",", " "] {
            editor.update_in(cx, |editor, window, cx| {
                editor.handle_input(text, window, cx)
            });
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
        }
        // Uses the default settings, which must keep asking after every argument.
        assert_eq!(
            positions.lock().unwrap().last(),
            Some(&lsp::Position::new(1, "f(1, ".len() as u32))
        );
        assert!(
            positions
                .lock()
                .unwrap()
                .contains(&lsp::Position::new(1, 2))
        );
    }

    #[gpui::test]
    async fn suzuri_completion_applies_to_its_cell_and_imports_above(cx: &mut TestAppContext) {
        let (_, notebook, server, cx) =
            open_python_notebook(&["%%bash\nls", "x = 1", "pri"], cx).await;
        server.set_request_handler::<lsp::request::Completion, _, _>(|params, _| async move {
            let position = params.text_document_position.position;
            assert_eq!(position, lsp::Position::new(3, 3));
            Ok(Some(lsp::CompletionResponse::Array(vec![
                lsp::CompletionItem {
                    label: "print_all".to_string(),
                    text_edit: Some(lsp::CompletionTextEdit::Edit(lsp::TextEdit::new(
                        lsp_range(3, 0, 3),
                        "print_all".to_string(),
                    ))),
                    ..Default::default()
                },
            ])))
        });
        server.set_request_handler::<lsp::request::ResolveCompletionItem, _, _>(
            |mut item, _| async move {
                item.additional_text_edits = Some(vec![lsp::TextEdit::new(
                    lsp_range(0, 0, 0),
                    "from m import print_all\n".to_string(),
                )]);
                Ok(item)
            },
        );

        let editor = cell_editor(&notebook, 2, cx);
        editor.update_in(cx, |editor, window, cx| {
            window.focus(&editor.focus_handle(cx), cx);
            editor.move_to_end(&Default::default(), window, cx);
            editor.show_completions(&Default::default(), window, cx);
        });
        cx.run_until_parked();
        let confirmed = editor.update_in(cx, |editor, window, cx| {
            assert!(editor.has_visible_completions_menu());
            editor
                .confirm_completion(&Default::default(), window, cx)
                .unwrap()
        });
        confirmed.await.unwrap();
        cx.run_until_parked();
        assert_eq!(
            super::disk_sync::tests::sources(&notebook, cx),
            ["%%bash\nls", "from m import print_all\nx = 1", "print_all"]
        );
    }
}
