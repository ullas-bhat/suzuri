//! SUZURI: A git diff of a Jupyter notebook that is read cell by cell instead of as JSON.
//!
//! The cells come from `notebook_diff`. Each changed cell, and each changed set of
//! outputs, becomes a buffer of its own with its own diff, and all of them are shown in
//! one multibuffer. So the colors, side-by-side mode, search and jumping between changes
//! are Zed's. The buffers hold copies of the text, which is why the view is read-only.

use crate::{
    git_panel::GitStatusEntry,
    notebook_diff::{CellKind, CellPair, Notebook, metadata_changed, pair_cells},
    solo_diff_view::{SoloDiffView, diff_base_label},
};
use anyhow::{Context as _, Result};
use buffer_diff::BufferDiff;
use collections::{HashMap, HashSet};
use editor::{
    Addon, DiffHunkRenderer, DiffStyleControls, Direction, Editor, EditorEvent, EditorSettings,
    HiddenDiffHunkRenderer, HiddenUnstagedDiffHunkRenderer, SplittableEditor, ToggleSplitDiff,
    actions::{GoToHunk, GoToPreviousHunk},
    multibuffer_context_lines,
};
use git::{
    repository::RepoPath,
    status::{FileStatus, StageStatus, StatusCode, TrackedStatus},
};
use gpui::{
    Action, App, AppContext as _, AsyncWindowContext, Context, Empty, Entity, EventEmitter,
    FocusHandle, Focusable, IntoElement, Render, Subscription, Task, WeakEntity, Window,
};
use language::{
    Buffer, BufferId, Capability, DiskState, HighlightedText, Language, LanguageRegistry,
    LineEnding, OffsetRangeExt as _, Point,
};
use multi_buffer::{MultiBuffer, PathKey};
use project::{
    Project, ProjectPath, WorktreeId,
    git_store::{
        Repository,
        diff_buffer_list::{DiffBase, LoadedDiffBuffer},
    },
};
use settings::{Settings, SettingsStore};
use std::{
    any::{Any, TypeId},
    path::PathBuf,
    sync::Arc,
};
use ui::{Divider, Tooltip, prelude::*};
use util::{ResultExt as _, paths::PathStyle, rel_path::RelPath};
use workspace::{
    Item, ItemHandle, ItemNavHistory, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
    Workspace, item::ItemEvent, notifications::NotifyTaskExt as _,
    searchable::SearchableItemHandle,
};

pub struct NotebookDiffView {
    repository: Entity<Repository>,
    repo_path: RepoPath,
    diff_base: DiffBase,
    /// The notebook's JSON. Held on to so that the project keeps it up to date.
    json: LoadedDiffBuffer,
    comparison: Arc<Comparison>,
    /// Whether the current JSON can't be read, for example halfway through a merge. The
    /// comparison is then the last one that could be made.
    is_unreadable: bool,
    sections: Vec<Section>,
    editor: Entity<SplittableEditor>,
    languages: Arc<LanguageRegistry>,
    worktree_id: WorktreeId,
    workspace: WeakEntity<Workspace>,
    showing_all_cells: bool,
    /// Takes the focus while there is a message in place of the editor.
    message_focus_handle: FocusHandle,
    refresh_task: Task<()>,
    _subscriptions: [Subscription; 2],
}

/// Two versions of a notebook and how their cells correspond.
#[derive(PartialEq)]
struct Comparison {
    old: Notebook,
    new: Notebook,
    pairs: Vec<CellPair>,
    metadata_changed: bool,
}

impl Comparison {
    fn new(old_json: &str, new_json: &str) -> Result<Self> {
        let old = Notebook::parse(old_json)?;
        let new = Notebook::parse(new_json)?;
        let pairs = pair_cells(&old.cells, &new.cells);
        Ok(Self {
            metadata_changed: metadata_changed(&old, &new, &pairs),
            old,
            new,
            pairs,
        })
    }
}

/// What one section of the view shows: the text of a cell, or its outputs.
#[derive(Clone, PartialEq)]
struct SectionContents {
    title: String,
    status: StatusCode,
    /// `None` where the cell does not exist, as opposed to being empty.
    old_text: Option<String>,
    new_text: Option<String>,
    language: Option<String>,
    is_output: bool,
    /// Whether to show all of the text and not only the changed lines.
    show_all: bool,
}

struct Section {
    contents: SectionContents,
    path: PathKey,
    buffer: Entity<Buffer>,
    diff: Entity<BufferDiff>,
}

fn section_contents(comparison: &Comparison, showing_all_cells: bool) -> Vec<SectionContents> {
    let mut sections = Vec::new();
    for pair in &comparison.pairs {
        let (old, new, number, status, note) = match *pair {
            CellPair::Added(new) => (None, Some(new), new, StatusCode::Added, " (added)".into()),
            // Its number is from the old version, as it has none in the new one.
            CellPair::Removed(old) => (
                Some(old),
                None,
                old,
                StatusCode::Deleted,
                " (removed)".into(),
            ),
            CellPair::Kept { old, new, moved } => {
                let note = if moved {
                    format!(" (moved, was {})", old + 1)
                } else {
                    String::new()
                };
                (Some(old), Some(new), new, StatusCode::Modified, note)
            }
        };
        let old = old.map(|ix| &comparison.old.cells[ix]);
        let new = new.map(|ix| &comparison.new.cells[ix]);
        let Some(cell) = new.or(old) else {
            continue;
        };
        let number = number + 1;

        let is_edited =
            old.map(|cell| (cell.kind, &cell.source)) != new.map(|cell| (cell.kind, &cell.source));
        let is_moved = matches!(pair, CellPair::Kept { moved: true, .. });
        if is_edited || is_moved || showing_all_cells {
            let (kind, language) = match cell.kind {
                CellKind::Code => (
                    "Code",
                    comparison
                        .new
                        .language
                        .clone()
                        .or_else(|| comparison.old.language.clone())
                        // The language of nearly every notebook that does not name one.
                        .or_else(|| Some("Python".into())),
                ),
                CellKind::Markdown => ("Markdown", Some("Markdown".into())),
                CellKind::Raw => ("Raw", None),
            };
            sections.push(SectionContents {
                title: format!("{kind} cell {number}{note}"),
                status: if is_edited || is_moved {
                    status
                } else {
                    StatusCode::Unmodified
                },
                old_text: old.map(|cell| cell.source.clone()),
                new_text: new.map(|cell| cell.source.clone()),
                language,
                is_output: false,
                // A moved cell can be without changed lines.
                show_all: showing_all_cells || !is_edited,
            });
        }

        let outputs = |cell: Option<&crate::notebook_diff::NotebookCell>| {
            cell.map(|cell| cell.outputs.clone())
                .filter(|outputs| !outputs.is_empty())
        };
        let (old_outputs, new_outputs) = (outputs(old), outputs(new));
        if old_outputs != new_outputs {
            sections.push(SectionContents {
                title: format!("Output of cell {number}{note}"),
                status: match (&old_outputs, &new_outputs) {
                    (None, _) => StatusCode::Added,
                    (_, None) => StatusCode::Deleted,
                    _ => StatusCode::Modified,
                },
                old_text: old_outputs,
                new_text: new_outputs,
                language: None,
                is_output: true,
                show_all: false,
            });
        }
    }
    sections
}

/// Stands in for a file, because the title of a section is the name of its buffer's file.
struct SectionFile {
    title: Arc<RelPath>,
    was_deleted: bool,
    worktree_id: WorktreeId,
}

impl language::File for SectionFile {
    fn as_local(&self) -> Option<&dyn language::LocalFile> {
        None
    }

    fn disk_state(&self) -> DiskState {
        DiskState::Historic {
            was_deleted: self.was_deleted,
        }
    }

    fn path_style(&self, _: &App) -> PathStyle {
        PathStyle::Unix
    }

    fn path(&self) -> &Arc<RelPath> {
        &self.title
    }

    fn full_path(&self, _: &App) -> PathBuf {
        self.title.as_std_path().to_path_buf()
    }

    fn file_name<'a>(&'a self, _: &'a App) -> &'a str {
        self.title.file_name().unwrap_or_default()
    }

    fn worktree_id(&self, _: &App) -> WorktreeId {
        self.worktree_id
    }

    fn to_proto(&self, _: &App) -> language::proto::File {
        unimplemented!("a section of a notebook diff is not shared")
    }

    fn is_private(&self) -> bool {
        false
    }

    fn can_open(&self) -> bool {
        false
    }
}

/// Colors the titles of the sections like the names of added, changed and deleted files.
struct SectionStatusAddon(HashMap<BufferId, FileStatus>);

impl Addon for SectionStatusAddon {
    fn override_status_for_buffer_id(&self, buffer_id: BufferId, _: &App) -> Option<FileStatus> {
        self.0.get(&buffer_id).copied()
    }

    fn to_any(&self) -> &dyn Any {
        self
    }

    fn to_any_mut(&mut self) -> Option<&mut dyn Any> {
        Some(self)
    }
}

impl NotebookDiffView {
    /// Shows the changes to a notebook, in its open tab if it has one. A notebook that can't
    /// be read, such as one with merge conflicts, opens as JSON instead.
    pub fn open_or_focus(
        entry: GitStatusEntry,
        repository: Entity<Repository>,
        diff_base: DiffBase,
        focus: bool,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let Some(workspace) = workspace.upgrade() else {
            return Task::ready(Err(anyhow::anyhow!("workspace was dropped")));
        };
        if Self::activate_existing(
            &workspace,
            &repository,
            &entry.repo_path,
            &diff_base,
            focus,
            window,
            cx,
        ) {
            return Task::ready(Ok(()));
        }
        let Some(project_path) = repository
            .read(cx)
            .repo_path_to_project_path(&entry.repo_path, cx)
        else {
            return Task::ready(Err(anyhow::anyhow!(
                "could not resolve repository path {:?}",
                entry.repo_path
            )));
        };

        let project = workspace.read(cx).project().clone();
        window.spawn(cx, async move |cx| {
            let worktree_id = project_path.worktree_id;
            let buffer = project
                .update(cx, |project, cx| project.open_buffer(project_path, cx))
                .await?;
            let json =
                SoloDiffView::buffer_diff_for_diff_base(&project, buffer, &diff_base, cx).await?;
            let comparison = cx.update(|_, cx| Self::compare(&json, cx))?.await;
            let comparison = match comparison {
                Ok(comparison) => comparison,
                Err(error) => {
                    log::info!("showing the notebook's changes as JSON: {error:#}");
                    cx.update(|window, cx| {
                        SoloDiffView::open_or_focus(
                            entry,
                            repository,
                            diff_base,
                            workspace.downgrade(),
                            window,
                            cx,
                        )
                    })?
                    .await?;
                    return Ok(());
                }
            };

            cx.update(|window, cx| {
                // Clicking twice starts loading twice.
                if Self::activate_existing(
                    &workspace,
                    &repository,
                    &entry.repo_path,
                    &diff_base,
                    focus,
                    window,
                    cx,
                ) {
                    return;
                }
                let view = cx.new(|cx| {
                    Self::new(
                        project,
                        repository,
                        entry.repo_path,
                        diff_base,
                        json,
                        comparison,
                        worktree_id,
                        workspace.clone(),
                        window,
                        cx,
                    )
                });
                workspace.update(cx, |workspace, cx| {
                    workspace.add_item_to_active_pane(Box::new(view), None, focus, window, cx);
                });
            })
        })
    }

    fn activate_existing(
        workspace: &Entity<Workspace>,
        repository: &Entity<Repository>,
        repo_path: &RepoPath,
        diff_base: &DiffBase,
        focus: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let existing = workspace.read(cx).items_of_type::<Self>(cx).find(|view| {
            let view = view.read(cx);
            &view.repository == repository
                && &view.repo_path == repo_path
                && &view.diff_base == diff_base
        });
        let Some(existing) = existing else {
            return false;
        };
        workspace.update(cx, |workspace, cx| {
            workspace.activate_item(&existing, true, focus, window, cx)
        })
    }

    fn new(
        project: Entity<Project>,
        repository: Entity<Repository>,
        repo_path: RepoPath,
        diff_base: DiffBase,
        json: LoadedDiffBuffer,
        comparison: Comparison,
        worktree_id: WorktreeId,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::new(Capability::ReadOnly);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });
        let renderer: Arc<dyn DiffHunkRenderer> = match diff_base {
            DiffBase::Staged => Arc::new(HiddenDiffHunkRenderer),
            _ => Arc::new(HiddenUnstagedDiffHunkRenderer),
        };
        let languages = project.read(cx).languages().clone();
        let editor = cx.new(|cx| {
            let editor = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer,
                project,
                workspace.clone(),
                window,
                cx,
            );
            editor.set_diff_hunk_renderer(Some(renderer), cx);
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_read_only(true);
                editor.set_should_serialize(false, cx);
                editor.set_show_bookmarks(false, cx);
                editor.set_show_breakpoints(false, cx);
                editor.register_addon(SectionStatusAddon(HashMap::default()));
            });
            editor
        });

        // The diff of the JSON is recomputed after a save, a commit and staging alike.
        let json_subscription = cx.subscribe_in(&json.diff, window, |this, _, _, window, cx| {
            this.reload(window, cx);
        });
        let mut previous_diff_view_style = EditorSettings::get_global(cx).diff_view_style;
        let settings_subscription =
            cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
                let diff_view_style = EditorSettings::get_global(cx).diff_view_style;
                if diff_view_style != previous_diff_view_style {
                    this.editor.update(cx, |editor, cx| {
                        if editor.diff_view_style() != diff_view_style {
                            editor.toggle_split(&ToggleSplitDiff, window, cx);
                        }
                    });
                    previous_diff_view_style = diff_view_style;
                    cx.notify();
                }
            });

        let mut this = Self {
            repository,
            repo_path,
            diff_base,
            json,
            comparison: Arc::new(comparison),
            is_unreadable: false,
            sections: Vec::new(),
            editor,
            languages,
            worktree_id,
            workspace: workspace.downgrade(),
            showing_all_cells: false,
            message_focus_handle: cx.focus_handle(),
            refresh_task: Task::ready(()),
            _subscriptions: [json_subscription, settings_subscription],
        };
        this.refresh_task = cx.spawn_in(window, async move |this, cx| {
            Self::update_sections(&this, cx).await.log_err();
        });
        this
    }

    fn compare(json: &LoadedDiffBuffer, cx: &App) -> Task<Result<Comparison>> {
        let old = json.diff.read(cx).base_text_string(cx).unwrap_or_default();
        let new = json.display_buffer.read(cx).as_rope().clone();
        cx.background_spawn(async move { Comparison::new(&old, &new.to_string()) })
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let comparison = Self::compare(&self.json, cx);
        // Replacing the task stops a reload that is still under way.
        self.refresh_task = cx.spawn_in(window, async move |this, cx| {
            let comparison = comparison.await;
            this.update(cx, |this, cx| {
                match comparison {
                    Ok(comparison) => {
                        this.is_unreadable = false;
                        this.comparison = Arc::new(comparison);
                    }
                    Err(error) => {
                        log::info!("can't compare the notebook's cells: {error:#}");
                        this.is_unreadable = true;
                    }
                }
                cx.notify();
            })
            .log_err();
            Self::update_sections(&this, cx).await.log_err();
        });
    }

    fn set_showing_all_cells(
        &mut self,
        showing_all_cells: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.showing_all_cells = showing_all_cells;
        // Compares again too, in case this replaces a reload.
        self.reload(window, cx);
        cx.notify();
    }

    /// Makes the editor show the current comparison. Sections that stay the same keep their
    /// buffers, so that saving the notebook does not lose the place in the view.
    async fn update_sections(this: &WeakEntity<Self>, cx: &mut AsyncWindowContext) -> Result<()> {
        let (contents, languages, worktree_id) = this.read_with(cx, |this, _| {
            (
                section_contents(&this.comparison, this.showing_all_cells),
                this.languages.clone(),
                this.worktree_id,
            )
        })?;

        let mut loaded_languages: HashMap<String, Option<Arc<Language>>> = HashMap::default();
        let mut sections = Vec::with_capacity(contents.len());
        for (ix, contents) in contents.into_iter().enumerate() {
            let title: Arc<RelPath> = RelPath::from_unix_str(&contents.title)?.into();
            let path = PathKey::with_sort_prefix(ix as u64, title.clone());
            let existing = this.read_with(cx, |this, _| {
                this.sections
                    .iter()
                    .find(|section| section.path == path && section.contents == contents)
                    .map(|section| (section.buffer.clone(), section.diff.clone()))
            })?;
            let (buffer, diff) = match existing {
                Some(existing) => existing,
                None => {
                    let language = match &contents.language {
                        None => None,
                        Some(name) => match loaded_languages.get(name) {
                            Some(language) => language.clone(),
                            None => {
                                let language = languages
                                    .language_for_name_or_extension(name)
                                    .await
                                    .log_err();
                                loaded_languages.insert(name.clone(), language.clone());
                                language
                            }
                        },
                    };
                    let file = SectionFile {
                        title,
                        was_deleted: contents.new_text.is_none(),
                        worktree_id,
                    };
                    Self::build_section(&contents, file, language, &languages, cx).await
                }
            };
            sections.push(Section {
                contents,
                path,
                buffer,
                diff,
            });
        }

        this.update_in(cx, |this, window, cx| {
            this.show_sections(sections, window, cx)
        })
    }

    async fn build_section(
        contents: &SectionContents,
        file: SectionFile,
        language: Option<Arc<Language>>,
        languages: &Arc<LanguageRegistry>,
        cx: &mut AsyncWindowContext,
    ) -> (Entity<Buffer>, Entity<BufferDiff>) {
        // Cells end without a line break. A diff takes the last line of `a` and the same line
        // in `a\nb` for different ones, because only the second ends in a line break.
        let with_line_break = |text: &String| {
            let mut text = text.clone();
            LineEnding::normalize(&mut text);
            if !text.is_empty() {
                text.push('\n');
            }
            text
        };
        let old_text = contents.old_text.as_ref().map(with_line_break);
        let new_text = contents
            .new_text
            .as_ref()
            .map(with_line_break)
            .unwrap_or_default();
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(new_text, cx);
            buffer.file_updated(Arc::new(file), cx);
            buffer.set_language_registry(languages.clone());
            buffer.set_language_async(language.clone(), cx);
            // Left writable, since a buffer that is not gets a lock beside its title. The
            // editor itself is read-only.
            buffer
        });
        let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
        let diff = cx.new(|cx| BufferDiff::new(&snapshot, language, Some(languages.clone()), cx));
        diff.update(cx, |diff, cx| {
            diff.set_base_text(old_text.map(Arc::from), snapshot, cx)
        })
        .await;
        (buffer, diff)
    }

    fn show_sections(
        &mut self,
        sections: Vec<Section>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_first = self.sections.is_empty();
        let had_focus = self.focus_handle(cx).contains_focused(window, cx);
        let is_kept = |section: &Section, sections: &[Section]| {
            sections.iter().any(|other| other.buffer == section.buffer)
        };
        let context_lines = multibuffer_context_lines(cx);

        // Outputs are often long, and usually follow from the code, so they start collapsed.
        // One that was opened stays open when its section has to be made anew.
        let rhs_editor = self.editor.read(cx).rhs_editor().clone();
        let opened_outputs = self
            .sections
            .iter()
            .filter(|section| {
                let buffer_id = section.buffer.read(cx).remote_id();
                section.contents.is_output && !rhs_editor.read(cx).is_buffer_folded(buffer_id, cx)
            })
            .map(|section| section.contents.title.as_str())
            .collect::<HashSet<_>>();
        let outputs_to_collapse = sections
            .iter()
            .filter(|section| {
                section.contents.is_output
                    && !opened_outputs.contains(section.contents.title.as_str())
            })
            .map(|section| section.buffer.read(cx).remote_id())
            .collect::<Vec<_>>();

        self.editor.update(cx, |editor, cx| {
            for section in &self.sections {
                if !is_kept(section, &sections) {
                    editor.remove_excerpts_for_path(section.path.clone(), cx);
                }
            }
            for section in &sections {
                if is_kept(section, &self.sections) {
                    continue;
                }
                let snapshot = section.buffer.read(cx).snapshot();
                let whole_text = Point::zero()..snapshot.max_point();
                let ranges = if section.contents.show_all {
                    vec![whole_text]
                } else {
                    section
                        .diff
                        .read(cx)
                        .snapshot(cx)
                        .hunks(&snapshot)
                        .map(|hunk| hunk.buffer_range.to_point(&snapshot))
                        .collect()
                };
                editor.update_excerpts_for_path(
                    section.path.clone(),
                    section.buffer.clone(),
                    ranges,
                    context_lines,
                    section.diff.clone(),
                    cx,
                );
            }

            let statuses = sections
                .iter()
                .map(|section| {
                    let status = FileStatus::Tracked(TrackedStatus {
                        index_status: section.contents.status,
                        worktree_status: StatusCode::Unmodified,
                    });
                    (section.buffer.read(cx).remote_id(), status)
                })
                .collect();
            editor.rhs_editor().update(cx, |editor, cx| {
                if let Some(addon) = editor.addon_mut::<SectionStatusAddon>() {
                    addon.0 = statuses;
                }
            });
        });
        self.sections = sections;

        // The editor moves its cursor out of removed sections only after this update, and
        // must have done so before anything else touches the cursor.
        cx.defer_in(window, move |_, window, cx| {
            rhs_editor.update(cx, |editor, cx| {
                editor.fold_buffers(outputs_to_collapse, cx);
                if is_first {
                    let snapshot = editor.snapshot(window, cx);
                    editor.go_to_hunk_before_or_after_position(
                        &snapshot,
                        Point::zero(),
                        Direction::Next,
                        true,
                        window,
                        cx,
                    );
                }
            });
        });
        if had_focus {
            // The message and the editor may have changed places.
            self.focus_handle(cx).focus(window, cx);
        }
        cx.notify();
    }

    fn outputs_are_collapsed(&self, cx: &App) -> Option<bool> {
        let editor = self.editor.read(cx).rhs_editor().read(cx);
        let mut outputs = self
            .sections
            .iter()
            .filter(|section| section.contents.is_output)
            .peekable();
        outputs.peek()?;
        Some(
            outputs.any(|section| editor.is_buffer_folded(section.buffer.read(cx).remote_id(), cx)),
        )
    }

    fn toggle_outputs(&mut self, cx: &mut Context<Self>) {
        let expand = self.outputs_are_collapsed(cx).unwrap_or_default();
        let buffer_ids = self
            .sections
            .iter()
            .filter(|section| section.contents.is_output)
            .map(|section| section.buffer.read(cx).remote_id())
            .collect::<Vec<_>>();
        let editor = self.editor.read(cx).rhs_editor().clone();
        editor.update(cx, |editor, cx| {
            for buffer_id in buffer_ids {
                if expand {
                    editor.unfold_buffer(buffer_id, cx);
                } else {
                    editor.fold_buffer(buffer_id, cx);
                }
            }
        });
        cx.notify();
    }

    /// Why there are no cells to show, if there are none.
    fn message(&self) -> Option<&'static str> {
        if self.is_unreadable {
            Some("The notebook can't be read at the moment, so its cells can't be compared.")
        } else if !self.sections.is_empty() {
            None
        } else if !section_contents(&self.comparison, self.showing_all_cells).is_empty() {
            // Still loading. Usually too short to be worth a message.
            Some("")
        } else if self.comparison.metadata_changed {
            Some("The cells and outputs are the same. Only tags, run groups or the kernel changed.")
        } else {
            Some("The cells and outputs are the same, apart from traces of running them.")
        }
    }

    fn status_entry(&self, cx: &App) -> Option<GitStatusEntry> {
        let entry = self.repository.read(cx).status_for_path(&self.repo_path)?;
        Some(GitStatusEntry {
            repo_path: self.repo_path.clone(),
            status: entry.status,
            staging: entry.status.staging(),
            diff_stat: entry.diff_stat,
        })
    }

    fn open_json(&self, window: &mut Window, cx: &mut Context<Self>) {
        // A notebook that was committed meanwhile has no status left, and still a tab.
        let entry = self.status_entry(cx).unwrap_or_else(|| GitStatusEntry {
            repo_path: self.repo_path.clone(),
            status: FileStatus::Tracked(TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Unmodified,
            }),
            staging: StageStatus::Unstaged,
            diff_stat: None,
        });
        let repository = self.repository.clone();
        let diff_base = self.diff_base.clone();
        let workspace = self.workspace.clone();
        // Opening a tab updates this view, which is already being updated.
        window.defer(cx, move |window, cx| {
            SoloDiffView::open_or_focus(
                entry,
                repository,
                diff_base,
                workspace.clone(),
                window,
                cx,
            )
            .detach_and_notify_err(workspace, window, cx);
        });
    }

    fn change_stage(&self, stage: bool, window: &mut Window, cx: &mut Context<Self>) {
        let repo_paths = vec![self.repo_path.clone()];
        let task = self.repository.update(cx, |repository, cx| {
            if stage {
                repository.stage_entries(repo_paths, cx)
            } else {
                repository.unstage_entries(repo_paths, cx)
            }
        });
        cx.background_spawn(async move {
            task.await.with_context(|| {
                if stage {
                    "failed to stage the notebook"
                } else {
                    "failed to unstage the notebook"
                }
            })
        })
        .detach_and_notify_err(self.workspace.clone(), window, cx);
    }

    fn project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.repository
            .read(cx)
            .repo_path_to_project_path(&self.repo_path, cx)
    }
}

impl EventEmitter<EditorEvent> for NotebookDiffView {}

impl Focusable for NotebookDiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.message().is_some() {
            self.message_focus_handle.clone()
        } else {
            self.editor.focus_handle(cx)
        }
    }
}

impl Item for NotebookDiffView {
    type Event = EditorEvent;

    fn tab_icon(&self, _: &Window, _: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content_text(&self, _: usize, _: &App) -> SharedString {
        let file_name = self.repo_path.file_name().unwrap_or_default();
        match self.diff_base {
            DiffBase::Index | DiffBase::Staged => {
                format!("{file_name} ({})", diff_base_label(&self.diff_base)).into()
            }
            DiffBase::Head | DiffBase::Merge { .. } => file_name.to_string().into(),
        }
    }

    fn tab_tooltip_text(&self, _: &App) -> Option<SharedString> {
        Some(format!("Changes to {}", self.repo_path.display(PathStyle::local())).into())
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.deactivated(window, cx);
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<SplittableEditor>() {
            // As in `SoloDiffView`: the toolbar has its own controls for this editor.
            None
        } else {
            self.editor.act_as_type(type_id, cx)
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.project_path(cx)
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let editor = self.editor.read(cx).rhs_editor().clone();
        editor.update(cx, |editor, _| editor.set_nav_history(Some(nav_history)));
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let editor = self.editor.read(cx).rhs_editor().clone();
        editor.update(cx, |editor, cx| editor.navigate(data, window, cx))
    }

    fn breadcrumb_location(&self, _: &App) -> ToolbarItemLocation {
        ToolbarItemLocation::PrimaryLeft
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<gpui::Font>)> {
        let font = theme_settings::ThemeSettings::get_global(cx)
            .buffer_font
            .clone();
        let path = self.repo_path.display(PathStyle::local()).into_owned();
        Some((
            vec![HighlightedText {
                text: path.into(),
                highlights: Vec::new(),
            }],
            Some(font),
        ))
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }
}

impl Render for NotebookDiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(message) = self.message() else {
            return self.editor.clone().into_any_element();
        };
        v_flex()
            .track_focus(&self.message_focus_handle)
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .bg(cx.theme().colors().editor_background)
            .when(!message.is_empty(), |this| {
                this.child(Label::new(message).color(Color::Muted)).child(
                    Button::new("notebook-diff-json", "Show JSON")
                        .style(ButtonStyle::Filled)
                        .on_click(cx.listener(|this, _, window, cx| this.open_json(window, cx))),
                )
            })
            .into_any_element()
    }
}

pub struct NotebookDiffToolbar {
    view: Option<WeakEntity<NotebookDiffView>>,
    _subscription: Option<Subscription>,
}

impl NotebookDiffToolbar {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self {
            view: None,
            _subscription: None,
        }
    }

    fn update_view(
        &self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut NotebookDiffView, &mut Context<NotebookDiffView>),
    ) {
        if let Some(view) = self.view.as_ref().and_then(WeakEntity::upgrade) {
            view.update(cx, update);
        }
    }

    fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut Context<Self>) {
        self.update_view(cx, |view, cx| view.focus_handle(cx).focus(window, cx));
        let action = action.boxed_clone();
        cx.defer(move |cx| cx.dispatch_action(action.as_ref()));
    }
}

impl EventEmitter<ToolbarItemEvent> for NotebookDiffToolbar {}

impl ToolbarItemView for NotebookDiffToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        let view = active_pane_item.and_then(|item| item.act_as::<NotebookDiffView>(cx));
        self._subscription = view
            .as_ref()
            .map(|view| cx.observe(view, |_, _, cx| cx.notify()));
        self.view = view.map(|view| view.downgrade());
        if self.view.is_some() {
            ToolbarItemLocation::PrimaryRight
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Render for NotebookDiffToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(view_entity) = self.view.as_ref().and_then(WeakEntity::upgrade) else {
            return Empty.into_any_element();
        };
        let view = view_entity.read(cx);
        let focus_handle = view.focus_handle(cx);
        let has_sections = view.message().is_none();
        let showing_all_cells = view.showing_all_cells;
        let staging = view
            .status_entry(cx)
            .map_or(StageStatus::Unstaged, |entry| entry.staging);
        let has_status = view.status_entry(cx).is_some();
        // As in `SoloDiffView`, a view of staged changes unstages, and one of unstaged
        // changes stages.
        let (stage, can_change_stage) = match view.diff_base {
            DiffBase::Index => (true, staging.has_unstaged()),
            DiffBase::Staged => (false, staging.has_staged()),
            DiffBase::Head | DiffBase::Merge { .. } => (staging.has_unstaged(), true),
        };

        h_flex()
            .gap_1()
            .when(view.comparison.metadata_changed && has_sections, |this| {
                this.child(
                    div()
                        .id("notebook-diff-metadata")
                        .child(
                            Label::new("Metadata changed too")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                        .tooltip(Tooltip::text(
                            "Tags, run groups or the kernel changed. Show the JSON to see how.",
                        )),
                )
            })
            .child(
                IconButton::new(
                    "notebook-diff-all-cells",
                    if showing_all_cells {
                        IconName::ChevronDownUp
                    } else {
                        IconName::ChevronUpDown
                    },
                )
                .icon_size(IconSize::Small)
                .tooltip(Tooltip::text(if showing_all_cells {
                    "Show Changes Only"
                } else {
                    "Show All Cells"
                }))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.update_view(cx, |view, cx| {
                        view.set_showing_all_cells(!showing_all_cells, window, cx)
                    })
                })),
            )
            .child(DiffStyleControls::new(view.editor.clone()))
            .child(Divider::vertical())
            .child(
                IconButton::new("notebook-diff-previous", IconName::ArrowUp)
                    .icon_size(IconSize::Small)
                    .disabled(!has_sections)
                    .tooltip(Tooltip::for_action_title_in(
                        "Go to Previous Change",
                        &GoToPreviousHunk,
                        &focus_handle,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.dispatch_action(&GoToPreviousHunk, window, cx)
                    })),
            )
            .child(
                IconButton::new("notebook-diff-next", IconName::ArrowDown)
                    .icon_size(IconSize::Small)
                    .disabled(!has_sections)
                    .tooltip(Tooltip::for_action_title_in(
                        "Go to Next Change",
                        &GoToHunk,
                        &focus_handle,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.dispatch_action(&GoToHunk, window, cx)
                    })),
            )
            .child(Divider::vertical())
            .when_some(view.outputs_are_collapsed(cx), |this, collapsed| {
                this.child(
                    Button::new(
                        "notebook-diff-outputs",
                        if collapsed {
                            "Expand Outputs"
                        } else {
                            "Collapse Outputs"
                        },
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.update_view(cx, |view, cx| view.toggle_outputs(cx))
                    })),
                )
            })
            .child(
                Button::new("notebook-diff-show-json", "Show JSON")
                    .tooltip(Tooltip::text("Show the changes in the notebook's file"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.update_view(cx, |view, cx| view.open_json(window, cx))
                    })),
            )
            .child(Divider::vertical())
            .child(
                Button::new(
                    "notebook-diff-stage",
                    if stage { "Stage All" } else { "Unstage All" },
                )
                .disabled(!has_status || !can_change_stage)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.update_view(cx, |view, cx| view.change_stage(stage, window, cx))
                })),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use git::{repository::repo_path, status::StatusCode};
    use gpui::{TestAppContext, VisualTestContext};
    use project::{FakeFs, Fs as _};
    use serde_json::{Value, json};
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    fn code_cell(id: &str, count: usize, source: &str, output: &str) -> Value {
        json!({
            "cell_type": "code",
            "execution_count": count,
            "id": id,
            "metadata": {},
            "outputs": [{ "name": "stdout", "output_type": "stream", "text": [output] }],
            "source": [source],
        })
    }

    fn notebook(cells: &[Value]) -> String {
        let notebook = json!({
            "cells": cells,
            "metadata": { "language_info": { "name": "python" } },
            "nbformat": 4,
            "nbformat_minor": 5,
        });
        serde_json::to_string_pretty(&notebook).unwrap()
    }

    /// A project whose only file is a notebook that differs from its last commit.
    async fn open_project<'a>(
        old: &str,
        new: &str,
        cx: &'a mut TestAppContext,
    ) -> (
        Arc<FakeFs>,
        Entity<Workspace>,
        Entity<Repository>,
        &'a mut VisualTestContext,
    ) {
        zlog::init_test();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(path!("/project"), json!({ ".git": {}, "a.ipynb": new }))
            .await;
        fs.set_head_and_index_for_repo(
            path!("/project/.git").as_ref(),
            &[("a.ipynb", old.to_string())],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        cx.run_until_parked();
        let workspace = multi_workspace.read_with(cx, |this, _| this.workspace().clone());
        let repository =
            project.read_with(cx, |project, cx| project.active_repository(cx).unwrap());
        (fs, workspace, repository, cx)
    }

    async fn open_view(
        workspace: &Entity<Workspace>,
        repository: &Entity<Repository>,
        cx: &mut VisualTestContext,
    ) {
        let entry = GitStatusEntry {
            repo_path: repo_path("a.ipynb"),
            status: FileStatus::Tracked(TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Modified,
            }),
            staging: StageStatus::Unstaged,
            diff_stat: None,
        };
        cx.update(|window, cx| {
            NotebookDiffView::open_or_focus(
                entry,
                repository.clone(),
                DiffBase::Head,
                true,
                workspace.downgrade(),
                window,
                cx,
            )
        })
        .await
        .unwrap();
        cx.run_until_parked();
    }

    fn active_view(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<NotebookDiffView> {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<NotebookDiffView>(cx)
                .expect("the notebook's cells should be shown")
        })
    }

    fn titles(view: &Entity<NotebookDiffView>, cx: &mut VisualTestContext) -> Vec<String> {
        view.read_with(cx, |view, _| {
            view.sections
                .iter()
                .map(|section| section.contents.title.clone())
                .collect()
        })
    }

    #[gpui::test]
    async fn suzuri_notebook_diff_shows_changed_cells(cx: &mut TestAppContext) {
        let old = notebook(&[
            code_cell("a", 1, "import os", "same"),
            code_cell("b", 2, "x = 1", "1"),
            code_cell("c", 3, "gone", "same"),
        ]);
        let new = notebook(&[
            code_cell("a", 8, "import os", "same"),
            code_cell("b", 9, "x = 2", "2"),
            code_cell("d", 10, "print('new')", "new"),
        ]);
        let (fs, workspace, repository, cx) = open_project(&old, &new, cx).await;
        open_view(&workspace, &repository, cx).await;
        let view = active_view(&workspace, cx);

        // The first cell only has another run count.
        assert_eq!(
            titles(&view, cx),
            [
                "Code cell 2",
                "Output of cell 2",
                "Code cell 3 (removed)",
                "Output of cell 3 (removed)",
                "Code cell 3 (added)",
                "Output of cell 3 (added)",
            ]
        );
        view.update(cx, |view, cx| {
            let editor = view.editor.read(cx).rhs_editor().read(cx);
            for section in &view.sections {
                let buffer_id = section.buffer.read(cx).remote_id();
                assert_eq!(
                    editor.is_buffer_folded(buffer_id, cx),
                    section.contents.is_output
                );
                assert_ne!(
                    section.diff.read(cx).snapshot(cx).changed_row_counts(),
                    (0, 0),
                    "{}",
                    section.contents.title
                );
            }
            assert_eq!(view.outputs_are_collapsed(cx), Some(true));
            view.toggle_outputs(cx);
            assert_eq!(view.outputs_are_collapsed(cx), Some(false));
        });

        view.update_in(cx, |view, window, cx| {
            view.set_showing_all_cells(true, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(titles(&view, cx)[0], "Code cell 1");
        // Outputs that were opened stay open.
        view.read_with(cx, |view, cx| {
            assert_eq!(view.outputs_are_collapsed(cx), Some(false))
        });
        view.update_in(cx, |view, window, cx| {
            view.set_showing_all_cells(false, window, cx)
        });
        cx.run_until_parked();

        // Saving the notebook updates the view, and leaves what is the same in place.
        let buffer = view.read_with(cx, |view, _| view.sections[0].buffer.clone());
        let newer = notebook(&[
            code_cell("a", 11, "import os", "same"),
            code_cell("b", 12, "x = 2", "3"),
        ]);
        fs.save(
            path!("/project/a.ipynb").as_ref(),
            &newer.as_str().into(),
            LineEnding::Unix,
        )
        .await
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            titles(&view, cx),
            [
                "Code cell 2",
                "Output of cell 2",
                "Code cell 3 (removed)",
                "Output of cell 3 (removed)",
            ]
        );
        view.read_with(cx, |view, cx| {
            assert_eq!(view.sections[0].buffer, buffer);
            assert_eq!(view.sections[1].buffer.read(cx).text(), "3\n");
        });

        // After a commit nothing is left to show.
        fs.set_head_and_index_for_repo(path!("/project/.git").as_ref(), &[("a.ipynb", newer)]);
        cx.run_until_parked();
        assert_eq!(titles(&view, cx), Vec::<String>::new());
        view.read_with(cx, |view, _| assert!(view.message().is_some()));
    }

    #[gpui::test]
    async fn suzuri_notebook_diff_opens_the_json(cx: &mut TestAppContext) {
        let old = notebook(&[code_cell("a", 1, "x = 1", "1")]);
        let new = notebook(&[code_cell("a", 1, "x = 2", "1")]);
        let (_, workspace, repository, cx) = open_project(&old, &new, cx).await;
        open_view(&workspace, &repository, cx).await;
        let view = active_view(&workspace, cx);
        view.update_in(cx, |view, window, cx| view.open_json(window, cx));
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_item_as::<SoloDiffView>(cx).is_some());
        });
    }

    #[gpui::test]
    async fn suzuri_unreadable_notebook_opens_as_json(cx: &mut TestAppContext) {
        let old = notebook(&[code_cell("a", 1, "x = 1", "1")]);
        let new = format!("<<<<<<< HEAD\n{old}");
        let (_, workspace, repository, cx) = open_project(&old, &new, cx).await;
        open_view(&workspace, &repository, cx).await;
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_item_as::<SoloDiffView>(cx).is_some());
        });
    }
}
