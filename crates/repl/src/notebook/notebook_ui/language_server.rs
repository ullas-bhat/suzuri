//! Python language support for code cells: completions, hovers, definitions, references,
//! inlay hints, underlined problems, quick fixes, renaming and formatting.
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

mod cell_formatting;
mod cell_references;

use super::*;
use cell_formatting::CellTidying;
use std::{borrow::Cow, cell::RefCell, ops::Range, time::Duration};

use collections::HashSet;
use editor::actions::{FindAllReferences, GoToDefinition, ToggleCodeActions};
use editor::display_map::{DisplayPoint, ToDisplayPoint as _};
use editor::{
    Addon, CodeActionProvider, CompletionContext, CompletionProvider, Editor, EditorSettings,
    GotoDefinitionKind, RenameTarget, SelectionEffects, SemanticsProvider, scroll::Autoscroll,
};
use futures::future::try_join_all;
use gpui::{Subscription, WeakEntity, Window};
use language::{
    Bias, Buffer, BufferEvent, BufferId, BufferRow, Capability, Diagnostic, DiagnosticEntry,
    DiagnosticSet, DiagnosticSourceKind, DiskState, LanguageServerId, Point as TextPoint,
    ToOffset as _, ToPoint as _, Transaction, TransactionId, range_from_lsp, text_diff,
};
use lsp::CodeActionKind;
use project::{
    CodeAction, Completion, CompletionResponse, CompletionSource, DocumentHighlight, Hover,
    InlayHint, InvalidationStrategy, Location, LocationLink, LspAction, ProjectTransaction,
    lsp_store::{
        BufferSemanticTokens, CacheInlayHints, DocumentDiagnosticsUpdate, LspStore, LspStoreEvent,
        OpenLspBufferHandle,
    },
    project_settings::ProjectSettings,
};

use ui::ContextMenu;

type TextAnchor = language::Anchor;

/// Cell magics whose cell is still Python after its first line.
const PYTHON_CELL_MAGICS: &[&str] = &["capture", "prun", "python", "python3", "time", "timeit"];

/// Names that IPython defines in every notebook, which a language server cannot know.
const IPYTHON_NAMES: &[&str] = &["In", "Out", "display", "exit", "get_ipython", "quit"];

/// Complaints that are right about a file and wrong about a notebook, where a cell shows
/// its last expression, imports are made where they are first needed, and a later cell
/// redefines what an earlier one tried. The first two are basedpyright's, the rest ruff's.
const FILE_ONLY_PROBLEMS: &[&str] = &[
    "reportRedeclaration",
    "reportUnusedExpression",
    "B018",
    "E402",
    "F704",
    "F811",
    "PLE1142",
];

/// How long typing has to pause before hints and problems are asked for again.
const REFRESH_DELAY: Duration = Duration::from_millis(300);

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
    /// The servers whose problems the cells show.
    problem_sources: HashSet<LanguageServerId>,
    refresh_task: Task<()>,
    /// The other hidden buffer, while cells are being formatted. See `cell_formatting`.
    formatted_cell: WeakEntity<Buffer>,
}

struct DocumentCell {
    id: CellId,
    editor: WeakEntity<Editor>,
    buffer: Entity<Buffer>,
    /// The first of the document's rows that this cell occupies.
    start_row: u32,
    row_count: u32,
    /// The cell's lines in the document, and the version of `buffer` they were made from.
    text: String,
    text_version: Option<clock::Global>,
    is_python: bool,
    _subscription: Subscription,
    /// Unset until its editor is told either way.
    shows_quick_fix_marker: Option<bool>,
}

struct OpenDocument {
    buffer: Entity<Buffer>,
    /// The version of `buffer` that holds what the cells hold. What changed since then was
    /// changed by a language server, and is not in the cells yet.
    version_in_cells: clock::Global,
    _language_servers: OpenLspBufferHandle,
    _subscriptions: [Subscription; 3],
}

/// The made-up files that the language servers know the cells by.
#[derive(Clone, Copy)]
enum HiddenBuffer {
    AllCells,
    OneCell,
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
        if let Some(start) = shell_assignment(line) {
            // `[]` keeps the name defined, as something to loop over.
            text.push_str(&line[..start]);
            text.push_str("[]#");
            text.push_str(&line[start + 3..]);
        } else if is_magic {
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

/// Where the command starts in a line such as `files = !ls` or `t = %timeit -o f()`.
fn shell_assignment(line: &str) -> Option<usize> {
    let (names, value) = line.split_once('=')?;
    let are_names = !names.trim().is_empty()
        && names
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | ',' | ' ' | '\t'));
    let command = value.trim_start();
    let first_characters = command.as_bytes().get(..3)?;
    let is_command = are_names
        && matches!(first_characters[0], b'!' | b'%')
        && first_characters[1] != b'='
        && first_characters.is_ascii();
    is_command.then(|| line.len() - command.len())
}

/// Whether a problem would be one in a file, but is not in a notebook.
fn is_file_only_problem(diagnostic: &Diagnostic, code: &str) -> bool {
    if let Some(lsp::NumberOrString::String(rule)) = &diagnostic.code
        && FILE_ONLY_PROBLEMS.contains(&rule.as_str())
    {
        return true;
    }
    let message = diagnostic.message.as_str();
    // Cells can use `await` outside of a function. Neither ty nor basedpyright gives this
    // a code of its own.
    let is_top_level_await = (message.contains("await") || message.contains("async"))
        && (message.contains("outside of") || message.contains("only within async"));
    let is_ipython_name = IPYTHON_NAMES.contains(&code)
        && (message.contains("not defined") || message.contains("ndefined name"));
    is_top_level_await || is_ipython_name
}

/// Whether a problem is only there because the cells are joined: it covers code of two
/// cells, or it is ruff asking for a blank line after imports that end their cell.
fn is_problem_between_cells(
    diagnostic: &Diagnostic,
    range: &Range<TextPoint>,
    cell: &DocumentCell,
) -> bool {
    let end_row = cell.start_row + cell.row_count;
    let is_about_import_order = matches!(
        &diagnostic.code,
        Some(lsp::NumberOrString::String(rule)) if rule == "I001"
    );
    range.end > TextPoint::new(end_row, 0) || is_about_import_order && range.end.row + 1 >= end_row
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
            problem_sources: HashSet::default(),
            refresh_task: Task::ready(()),
            formatted_cell: WeakEntity::new_invalid(),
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
        let edited_cell = match self.notebook_mode {
            NotebookMode::Edit => self.cell_order.get(self.selected_cell_index).cloned(),
            NotebookMode::Command => None,
        };
        document.update(cx, |document, cx| {
            document.set_cells(path, cells, cx);
            document.show_quick_fix_marker_in(edited_cell, cx);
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
                        editor: editor.downgrade(),
                        _subscription: cx.subscribe(&buffer, Self::handle_cell_event),
                        buffer,
                        start_row: 0,
                        row_count: 0,
                        text: String::new(),
                        text_version: None,
                        is_python: false,
                        shows_quick_fix_marker: None,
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
            editor.set_semantics_provider(Some(provider.clone()));
            editor.set_code_action_provider(provider);
            editor.set_custom_context_menu(cell_context_menu);
            editor.register_addon(addon);
        });
    }

    /// Every editor marks the line of its cursor when there are quick fixes for it, also
    /// when it is not focused. In a notebook that would be a mark in every cell.
    fn show_quick_fix_marker_in(&mut self, edited_cell: Option<CellId>, cx: &mut Context<Self>) {
        let is_enabled = EditorSettings::get_global(cx).inline_code_actions;
        for cell in &mut self.cells {
            let is_shown = is_enabled && edited_cell.as_ref() == Some(&cell.id);
            if cell.shows_quick_fix_marker == Some(is_shown) {
                continue;
            }
            cell.shows_quick_fix_marker = Some(is_shown);
            cell.editor
                .update(cx, |editor, cx| editor.set_show_code_actions(is_shown, cx))
                // The cell was deleted.
                .ok();
        }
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

        match &mut self.document {
            Some(document) => {
                document.version_in_cells = document.buffer.update(cx, |buffer, cx| {
                    replace_changed_text(buffer, &text, cx);
                    buffer.version()
                });
            }
            None => {
                self.document = self.open_document(&text, python, cx);
                self.update_environment(cx);
            }
        }
        self.refresh_when_idle(cx);
    }

    /// Asks again for what the cells show without being asked: hints and problems. All
    /// cells do, because an edit in one can change them in the others.
    fn refresh_when_idle(&mut self, cx: &mut Context<Self>) {
        self.refresh_task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFRESH_DELAY).await;
            let problems = this.update(cx, |this, cx| {
                for cell in &this.cells {
                    cell.editor
                        .update(cx, |editor, cx| editor.refresh_provided_inlay_hints(cx))
                        .ok();
                }
                let pull_problems = ProjectSettings::get_global(cx)
                    .diagnostics
                    .lsp_pull_diagnostics
                    .enabled;
                let document = this.document.as_ref().filter(|_| pull_problems)?;
                let buffer = document.buffer.clone();
                let lsp_store = this.project.upgrade()?.read(cx).lsp_store();
                // Servers that send problems unasked are not affected by this.
                Some(lsp_store.update(cx, |lsp_store, cx| {
                    lsp_store.pull_diagnostics_for_buffer(buffer, cx)
                }))
            });
            if let Ok(Some(problems)) = problems {
                problems.await.log_err();
            }
        });
    }

    /// Makes a buffer that the project and its language servers take for a file beside the
    /// notebook, although there is none on disk.
    fn create_hidden_buffer(
        &self,
        kind: HiddenBuffer,
        text: &str,
        language: Arc<Language>,
        cx: &mut Context<Self>,
    ) -> Option<(Entity<Buffer>, ProjectPath)> {
        let project = self.project.upgrade()?;
        let notebook_path = self.notebook_path.as_ref()?;
        let worktree = project
            .read(cx)
            .worktree_for_id(notebook_path.worktree_id, cx)?;

        // Two panes can show the same notebook, each with cells of its own, and a
        // language server takes one document per path.
        let unique_id = cx.entity_id().as_u64();
        let file_name = notebook_path.path.file_name().unwrap_or("notebook.ipynb");
        // The project finds an open buffer by its path, as it does to follow a definition
        // into this one, only when the buffer's file has an entry. These ids are not in the
        // worktree, whose own ids count up from zero.
        let (file_name, entry_id) = match kind {
            HiddenBuffer::AllCells => (
                format!("{file_name}.{unique_id}.py"),
                usize::MAX - unique_id as usize,
            ),
            HiddenBuffer::OneCell => (
                format!("{file_name}.{unique_id}.cell.py"),
                usize::MAX / 2 - unique_id as usize,
            ),
        };
        let file_name = util::rel_path::RelPath::from_unix_str(&file_name).log_err()?;
        let path: Arc<util::rel_path::RelPath> = match notebook_path.path.parent() {
            Some(parent) => parent.join(file_name).into(),
            None => file_name.into_arc(),
        };

        let buffer = project.update(cx, |project, cx| {
            project.create_local_buffer(text, Some(language), false, cx)
        });
        let file = project::File {
            worktree: worktree,
            path: path.clone(),
            disk_state: DiskState::New,
            entry_id: Some(ProjectEntryId::from_usize(entry_id)),
            is_local: true,
            is_private: false,
        };
        buffer.update(cx, |buffer, cx| {
            // Keeps it from being reported as a file with unsaved changes.
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer.file_updated(Arc::new(file), cx);
        });
        let project_path = ProjectPath {
            worktree_id: notebook_path.worktree_id,
            path,
        };
        Some((buffer, project_path))
    }

    fn open_document(
        &self,
        text: &str,
        language: Arc<Language>,
        cx: &mut Context<Self>,
    ) -> Option<OpenDocument> {
        let project = self.project.upgrade()?;
        let (buffer, project_path) =
            self.create_hidden_buffer(HiddenBuffer::AllCells, text, language, cx)?;
        let subscriptions = [
            cx.subscribe(&buffer, |this, _, event, cx| {
                if matches!(event, BufferEvent::DiagnosticsUpdated) {
                    this.show_problems(cx);
                }
            }),
            cx.subscribe(&project.read(cx).lsp_store(), {
                move |this, lsp_store, event, cx| match event {
                    LspStoreEvent::DiagnosticsUpdated { server_id, paths } => {
                        if paths.contains(&project_path) {
                            this.unlist_problems(*server_id, &project_path, &lsp_store, cx);
                        }
                        for path in paths {
                            if this.is_formatted_cell(path) {
                                this.clear_problems(*server_id, path, &lsp_store, cx);
                            }
                        }
                    }
                    LspStoreEvent::RefreshInlayHints { .. } => {
                        if let Some(document) = &this.document {
                            let id = document.buffer.read(cx).remote_id();
                            lsp_store
                                .update(cx, |lsp_store, _| lsp_store.invalidate_inlay_hints(&[id]));
                            this.refresh_when_idle(cx);
                        }
                    }
                    _ => {}
                }
            }),
            cx.subscribe(&project, |this, _, event, cx| {
                let is_affected = match event {
                    project::Event::LanguageServerBufferRegistered { buffer_id, .. } => this
                        .document
                        .as_ref()
                        .is_some_and(|document| document.buffer.read(cx).remote_id() == *buffer_id),
                    project::Event::LanguageServerRemoved(_) => true,
                    _ => false,
                };
                if is_affected {
                    this.refresh_when_idle(cx);
                }
            }),
        ];
        let language_servers = project.update(cx, |project, cx| {
            project.register_buffer_with_language_servers(&buffer, cx)
        });
        Some(OpenDocument {
            version_in_cells: buffer.read(cx).version(),
            buffer,
            _language_servers: language_servers,
            _subscriptions: subscriptions,
        })
    }

    /// Takes the document's problems off the project's list, which would show them under a
    /// file that does not exist. They stay on the document, from where the cells get them.
    fn unlist_problems(
        &self,
        server_id: LanguageServerId,
        path: &ProjectPath,
        lsp_store: &Entity<LspStore>,
        cx: &mut Context<Self>,
    ) {
        let Some(document) = &self.document else {
            return;
        };
        let summary = lsp_store.read(cx).diagnostic_summary_for_path(path, cx);
        // Taking them off the list reports a change to the list, which ends up here again.
        if summary.error_count == 0 && summary.warning_count == 0 {
            return;
        }
        let problems = document
            .buffer
            .read(cx)
            .buffer_diagnostics(Some(server_id))
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        // There is no way to change only the list, so this clears the document as well and
        // then puts its problems back.
        self.clear_problems(server_id, path, lsp_store, cx);
        document.buffer.update(cx, |buffer, cx| {
            let problems = DiagnosticSet::from_sorted_entries(problems, buffer);
            buffer.update_diagnostics(server_id, problems, cx);
        });
    }

    fn is_formatted_cell(&self, path: &ProjectPath) -> bool {
        // The buffer itself may be gone by the time a server reports on it.
        self.notebook_path.as_ref().is_some_and(|notebook_path| {
            path.worktree_id == notebook_path.worktree_id
                && path.path.parent() == notebook_path.path.parent()
                && path.path.file_name().is_some_and(|name| {
                    notebook_path
                        .path
                        .file_name()
                        .and_then(|notebook_name| name.strip_prefix(notebook_name))
                        .is_some_and(|rest| rest.ends_with(".cell.py"))
                })
        })
    }

    /// Tells the project that a server found nothing in a hidden buffer.
    fn clear_problems(
        &self,
        server_id: LanguageServerId,
        path: &ProjectPath,
        lsp_store: &Entity<LspStore>,
        cx: &mut Context<Self>,
    ) {
        let summary = lsp_store.read(cx).diagnostic_summary_for_path(path, cx);
        // Clearing reports a change to the list, which ends up here again.
        if summary.error_count == 0 && summary.warning_count == 0 {
            return;
        }
        let uri = self.project.upgrade().and_then(|project| {
            let path = project.read(cx).absolute_path(path, cx)?;
            lsp::Uri::from_file_path(path).ok()
        });
        let Some(uri) = uri else {
            return;
        };
        lsp_store.update(cx, |lsp_store, cx| {
            lsp_store
                .merge_lsp_diagnostics(
                    DiagnosticSourceKind::Pushed,
                    vec![DocumentDiagnosticsUpdate {
                        diagnostics: lsp::PublishDiagnosticsParams::new(uri, Vec::new(), None),
                        result_id: None,
                        registration_id: None,
                        server_id,
                        disk_based_sources: Cow::Borrowed(&[]),
                    }],
                    |_, _, _| false,
                    cx,
                )
                .log_err();
        });
    }

    /// Gives each cell the problems found in its part of the document.
    fn show_problems(&mut self, cx: &mut Context<Self>) {
        let Some(document) = &self.document else {
            return;
        };
        let document = document.buffer.read(cx).snapshot();
        let mut problems: HashMap<(LanguageServerId, usize), Vec<_>> = HashMap::default();
        for (server_id, group) in document.diagnostic_groups(None) {
            self.problem_sources.insert(server_id);
            let mut group_cell = None;
            let primary = group.entries.get(group.primary_ix);
            // The primary problem decides which cell the group is in. The editor cannot show
            // a group without one.
            for entry in primary.into_iter().chain(&group.entries) {
                let range =
                    entry.range.start.to_point(&document)..entry.range.end.to_point(&document);
                let Some(index) = self.cell_index_at(range.start) else {
                    continue;
                };
                if entry.diagnostic.is_primary && group_cell.is_none() {
                    group_cell = Some(index);
                } else if entry.diagnostic.is_primary || group_cell != Some(index) {
                    continue;
                }
                let Some(cell) = self.cells.get(index) else {
                    continue;
                };
                let code = document.text_for_range(range.clone()).collect::<String>();
                if !cell.is_python
                    || !self.is_cells_own_line(cell, range.start.row, cx)
                    || is_file_only_problem(entry.diagnostic, &code)
                    || is_problem_between_cells(entry.diagnostic, &range, cell)
                {
                    // Also leaves out the rest of the group.
                    break;
                }
                let Some((_, range)) = self.cell_range(range, cx) else {
                    break;
                };
                let buffer = cell.buffer.read(cx);
                let range = range.start.to_point(buffer)..range.end.to_point(buffer);
                let range = buffer.point_to_point_utf16(range.start)
                    ..buffer.point_to_point_utf16(range.end);
                problems
                    .entry((server_id, index))
                    .or_default()
                    .push(DiagnosticEntry::new(range, entry.diagnostic.clone()));
            }
        }

        for (index, cell) in self.cells.iter().enumerate() {
            for server_id in &self.problem_sources {
                let problems = problems.remove(&(*server_id, index)).unwrap_or_default();
                cell.buffer.update(cx, |buffer, cx| {
                    if problems.is_empty() && buffer.buffer_diagnostics(Some(*server_id)).is_empty()
                    {
                        return;
                    }
                    let problems = DiagnosticSet::new(problems, buffer);
                    buffer.update_diagnostics(*server_id, problems, cx);
                });
            }
        }
    }

    fn cell_index_at(&self, point: TextPoint) -> Option<usize> {
        let index = self
            .cells
            .partition_point(|cell| cell.start_row <= point.row)
            .checked_sub(1)?;
        let cell = self.cells.get(index)?;
        (point.row < cell.start_row + cell.row_count).then_some(index)
    }

    /// Whether the server saw a line as it is in the cell, not one of the stand-ins that
    /// `python_text` makes for what only IPython understands.
    fn is_cells_own_line(&self, cell: &DocumentCell, document_row: u32, cx: &App) -> bool {
        let Some(row) = document_row.checked_sub(cell.start_row) else {
            return false;
        };
        let buffer = cell.buffer.read(cx);
        if row > buffer.max_point().row {
            return false;
        }
        let line = TextPoint::new(row, 0)..TextPoint::new(row, buffer.line_len(row));
        let line = buffer.text_for_range(line).collect::<String>();
        cell.text.split('\n').nth(row as usize) == Some(line.as_str())
    }

    fn hint_in_cell(
        &self,
        mut hint: InlayHint,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Option<InlayHint> {
        let point = hint
            .position
            .to_point(self.document.as_ref()?.buffer.read(cx));
        let cell = self.cells.get(self.cell_index_at(point)?)?;
        if cell.buffer != *buffer || !self.is_cells_own_line(cell, point.row, cx) {
            return None;
        }
        let point = TextPoint::new(point.row - cell.start_row, point.column);
        let buffer = buffer.read(cx);
        hint.position = buffer.anchor_at(buffer.clip_point(point, Bias::Left), hint.position.bias);
        // Their positions are in the document.
        hint.text_edits = None;
        Some(hint)
    }

    /// Makes the changes in the cells that a language server made in the document, for a
    /// rename or a quick fix. They are undone together.
    fn carry_changes_to_cells(&mut self, cx: &mut Context<Self>) -> Result<()> {
        let Some(document) = &self.document else {
            return Ok(());
        };
        let buffer = document.buffer.read(cx);
        let edits = buffer
            .edits_since::<TextPoint>(&document.version_in_cells)
            .map(|edit| (edit.old, buffer.text_for_range(edit.new).collect()))
            .collect();
        let changes = self.edit_cells(edits, cx);
        // The document is made from the cells again, also when a change was refused.
        self.cells_changed = true;
        self.update_text(cx);
        self.record_change(changes?, cx);
        Ok(())
    }

    /// Lets the notebook undo a change to several cells at once.
    fn record_change(&self, changes: CellChanges, cx: &mut Context<Self>) {
        let transactions = changes
            .into_iter()
            .map(|(buffer, transaction)| (buffer.downgrade(), transaction.id))
            .collect();
        self.notebook
            .update(cx, |notebook, _| notebook.record_text_change(transactions))
            // The notebook was closed.
            .ok();
    }

    /// Makes edits that a server gave for the document in the cells: all of them, or none
    /// if one cannot be made.
    fn edit_cells(
        &self,
        mut edits: Vec<(Range<TextPoint>, String)>,
        cx: &mut Context<Self>,
    ) -> Result<CellChanges> {
        edits.sort_by_key(|(range, _)| (range.start, range.end));
        let mut edits_by_cell: Vec<(usize, Vec<(Range<usize>, Arc<str>)>)> = Vec::new();
        for (range, text) in edits {
            for (index, range, text) in self.edit_in_cells(range, text, cx)? {
                match edits_by_cell.last_mut() {
                    Some((last_index, edits)) if *last_index == index => edits.push((range, text)),
                    _ => edits_by_cell.push((index, vec![(range, text)])),
                }
            }
        }
        Ok(edits_by_cell
            .into_iter()
            .filter_map(|(index, edits)| {
                let buffer = self.cells.get(index)?.buffer.clone();
                let transaction =
                    buffer.update(cx, |buffer, cx| edit_as_one_transaction(buffer, edits, cx))?;
                Some((buffer, transaction))
            })
            .collect())
    }

    /// Translates one edit of the document to the cells it changes.
    fn edit_in_cells(
        &self,
        range: Range<TextPoint>,
        text: String,
        cx: &App,
    ) -> Result<Vec<(usize, Range<usize>, Arc<str>)>> {
        let is_new_lines = range.is_empty() && range.start.column == 0 && text.ends_with('\n');
        if is_new_lines {
            return self
                .new_lines_in_cell(range.start.row, &text, cx)
                .map(|edit| vec![edit]);
        }

        let mut edits = Vec::new();
        for (index, cell) in self.cells.iter().enumerate() {
            let end_row = cell.start_row + cell.row_count;
            // A cell with no part in the edit, unless it is where text is inserted.
            if range.start.row >= end_row
                || range.end <= TextPoint::new(cell.start_row, 0) && !range.is_empty()
                || range.is_empty() && range.start.row < cell.start_row
            {
                continue;
            }
            anyhow::ensure!(cell.is_python, "The change is in a cell that is not Python");
            let ends_below = range.end.row >= end_row;
            let has_more_cells =
                range.start.row < cell.start_row || range.end > TextPoint::new(end_row, 0);
            anyhow::ensure!(
                text.is_empty() || !has_more_cells,
                "The change would move code from one cell to another"
            );

            let buffer = cell.buffer.read(cx);
            let to_offset = |point: TextPoint| {
                let point = TextPoint::new(point.row - cell.start_row, point.column);
                buffer.clip_point(point, Bias::Left).to_offset(buffer)
            };
            let mut start = to_offset(range.start.max(TextPoint::new(cell.start_row, 0)));
            let mut text = text.as_str();
            let end = if ends_below {
                // The line break before the next cell is not a part of this one. When whole
                // lines go, the one above takes its place.
                text = text.strip_suffix('\n').unwrap_or(text);
                let starts_line = range.start.column == 0 || range.start.row < cell.start_row;
                if text.is_empty() && starts_line {
                    start = start.saturating_sub(1);
                }
                buffer.len()
            } else {
                to_offset(range.end)
            };
            // The two texts have the same line lengths, so the same offsets.
            let seen_by_server = cell.text.get(start..end);
            let in_cell = buffer.text_for_range(start..end).collect::<String>();
            anyhow::ensure!(
                seen_by_server == Some(in_cell.as_str()),
                "The change is in a line that only IPython understands"
            );
            edits.push((index, start..end, Arc::from(text)));
        }
        anyhow::ensure!(!edits.is_empty(), "The change is not in any cell");
        Ok(edits)
    }

    /// Where to insert whole lines, which are usually an import at the top of the document.
    fn new_lines_in_cell(
        &self,
        row: u32,
        text: &str,
        cx: &App,
    ) -> Result<(usize, Range<usize>, Arc<str>)> {
        // The top can be a `%%bash` cell, which the server sees as blank lines.
        let below = self
            .cells
            .iter()
            .enumerate()
            .find(|(_, cell)| row < cell.start_row + cell.row_count && cell.is_python);
        let last = || {
            let mut cells = self.cells.iter().enumerate();
            cells.rfind(|(_, cell)| cell.is_python)
        };
        let (index, cell) = below
            .or_else(last)
            .context("There is no Python cell to change")?;
        let buffer = cell.buffer.read(cx);
        let mut row = row.saturating_sub(cell.start_row);
        // A cell magic has to stay on the first line.
        if row == 0 && buffer.text_for_range(0..buffer.len().min(2)).eq(["%%"]) {
            row = 1;
        }
        if row > buffer.max_point().row {
            let text = format!("\n{}", text.trim_end_matches('\n'));
            return Ok((index, buffer.len()..buffer.len(), text.into()));
        }
        let offset = TextPoint::new(row, 0).to_offset(buffer);
        Ok((index, offset..offset, text.into()))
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
        let cell = self.cells.get(self.cell_index_at(range.start)?)?;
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
        edits: Vec<(Range<TextPoint>, String)>,
        completion_buffer: &Entity<Buffer>,
        push_to_history: bool,
        cx: &mut Context<Self>,
    ) -> Option<Transaction> {
        let changes = self.edit_cells(edits, cx).log_err()?;
        let (buffer, transaction) = changes
            .into_iter()
            .find(|(buffer, _)| buffer == completion_buffer)?;
        if !push_to_history {
            buffer.update(cx, |buffer, _| buffer.forget_transaction(transaction.id));
        }
        Some(transaction)
    }
}

/// What was done to each cell's buffer.
type CellChanges = Vec<(Entity<Buffer>, Transaction)>;

/// Keeps the edits apart from what was typed before and after them, for undo.
fn edit_as_one_transaction(
    buffer: &mut Buffer,
    edits: Vec<(Range<usize>, Arc<str>)>,
    cx: &mut Context<Buffer>,
) -> Option<Transaction> {
    if edits.is_empty() {
        return None;
    }
    buffer.finalize_last_transaction();
    buffer.start_transaction();
    buffer.edit(edits, None, cx);
    buffer.end_transaction(cx)?;
    buffer.finalize_last_transaction().cloned()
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

/// The menu for a right click. The editor has one only for files, and most of what that
/// offers besides these does nothing in a cell.
fn cell_context_menu(
    editor: &mut Editor,
    point: DisplayPoint,
    window: &mut Window,
    cx: &mut Context<Editor>,
) -> Option<Entity<ContextMenu>> {
    let snapshot = editor.display_snapshot(cx);
    let is_in_selection = editor
        .selections
        .disjoint_anchors()
        .iter()
        .chain(editor.selections.pending_anchor())
        .any(|selection| {
            let start = selection.start.to_display_point(&snapshot);
            let end = selection.end.to_display_point(&snapshot);
            (start..end).contains(&point)
        });
    if !is_in_selection {
        // The commands act on where the cursor is.
        editor.change_selections(SelectionEffects::no_scroll(), window, cx, |selections| {
            selections.select_display_ranges([point..point])
        });
    }
    let focus = editor.focus_handle(cx);
    Some(ContextMenu::build(window, cx, |menu, _, _| {
        menu.context(focus)
            .action("Go to Definition", Box::new(GoToDefinition::default()))
            .action(
                "Find All References",
                Box::new(FindAllReferences::default()),
            )
            .separator()
            .action("Rename Symbol", Box::new(editor::actions::Rename))
            .action("Format Cell", Box::new(editor::actions::Format))
            .action(
                "Organize Imports",
                Box::new(editor::actions::OrganizeImports),
            )
            .action(
                "Show Code Actions",
                Box::new(ToggleCodeActions {
                    deployed_from: None,
                    quick_launch: false,
                }),
            )
            .separator()
            .action("Cut", Box::new(editor::actions::Cut))
            .action("Copy", Box::new(editor::actions::Copy))
            .action("Paste", Box::new(editor::actions::Paste))
    }))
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
    fn project(&self) -> Option<Entity<Project>> {
        self.project.upgrade()
    }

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

    fn supports_inlay_hints(&self, _: &Entity<Buffer>, cx: &mut App) -> bool {
        let (Some(project), Some(document)) = (self.project.upgrade(), self.document_buffer(cx))
        else {
            return false;
        };
        SemanticsProvider::supports_inlay_hints(&project.downgrade(), &document, cx)
    }

    /// A cell's hints are always asked for together, as they are few.
    fn applicable_inlay_chunks(
        &self,
        buffer: &Entity<Buffer>,
        _: &[Range<TextAnchor>],
        cx: &mut App,
    ) -> Vec<Range<BufferRow>> {
        vec![all_rows(buffer, cx)]
    }

    /// The project drops the hints it has for the document when its text changes.
    fn invalidate_inlay_hints(&self, _: &HashSet<BufferId>, _: &mut App) {}

    fn inlay_hints(
        &self,
        _: InvalidationStrategy,
        buffer: Entity<Buffer>,
        _: Vec<Range<TextAnchor>>,
        known_chunks: Option<(clock::Global, HashSet<Range<BufferRow>>)>,
        cx: &mut App,
    ) -> Option<HashMap<Range<BufferRow>, Task<Result<CacheInlayHints>>>> {
        let rows = all_rows(&buffer, cx);
        if let Some((version, chunks)) = known_chunks
            && chunks.contains(&rows)
            && !buffer.read(cx).version().changed_since(&version)
        {
            return None;
        }

        let cells = self.document.upgrade()?;
        let lsp_store = self.lsp_store(cx)?;
        let range = cells.update(cx, |cells, cx| {
            cells.update_text(cx);
            let cell = cells.cells.iter().find(|cell| cell.buffer == buffer)?;
            let document = cells.document.as_ref()?.buffer.clone();
            let text = document.read(cx);
            let last_row = (cell.start_row + cell.row_count).checked_sub(1)?;
            let start = text.anchor_before(TextPoint::new(cell.start_row, 0));
            let end = text.anchor_after(TextPoint::new(last_row, text.line_len(last_row)));
            cell.is_python.then_some((document, start..end))
        });
        let requests = range.map(|(document, range)| {
            lsp_store.update(cx, |lsp_store, cx| {
                // The project remembers the answers, so cells that share a part of the
                // document cause one request.
                lsp_store.inlay_hints(InvalidationStrategy::None, document, vec![range], None, cx)
            })
        });
        // A cell without hints has to say so, or the editor keeps the ones it shows.
        let hints = cx.spawn(async move |cx| {
            let responses = try_join_all(requests.unwrap_or_default().into_values()).await?;
            Ok(cells.read_with(cx, |cells, cx| {
                let mut hints_in_cell = CacheInlayHints::default();
                for (server_id, hints) in responses.into_iter().flatten() {
                    hints_in_cell.entry(server_id).or_default().extend(
                        hints.into_iter().filter_map(|(id, hint)| {
                            Some((id, cells.hint_in_cell(hint, &buffer, cx)?))
                        }),
                    );
                }
                hints_in_cell
            }))
        });
        Some(HashMap::from_iter([(rows, hints)]))
    }

    fn range_for_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: TextAnchor,
        cx: &mut App,
    ) -> Task<Result<Option<RenameTarget>>> {
        let Some((cells, document, position)) = self.document_position(buffer, position, cx) else {
            return Task::ready(Ok(None));
        };
        let target = SemanticsProvider::range_for_rename(&self.project, &document, position, cx);
        let buffer = buffer.clone();
        cx.spawn(async move |cx| {
            let Some(mut target) = target.await? else {
                return Ok(None);
            };
            let range = cells.read_with(cx, |cells, cx| {
                cells.range_in_cell(&target.range, &buffer, cx)
            });
            Ok(range.map(|range| {
                target.range = range;
                target
            }))
        })
    }

    fn perform_rename(
        &self,
        buffer: &Entity<Buffer>,
        position: TextAnchor,
        new_name: String,
        language_server_id: Option<LanguageServerId>,
        cx: &mut App,
    ) -> Option<Task<Result<ProjectTransaction>>> {
        let (cells, document, position) = self.document_position(buffer, position, cx)?;
        let renamed = SemanticsProvider::perform_rename(
            &self.project,
            &document,
            position,
            new_name,
            language_server_id,
            cx,
        )?;
        Some(cx.spawn(async move |cx| {
            let mut transaction = renamed.await?;
            if transaction.0.remove(&document).is_some() {
                cells.update(cx, |cells, cx| cells.carry_changes_to_cells(cx))?;
            }
            // What is left are the project's files, which the editor opens for review. The
            // cells are in view already.
            Ok(transaction)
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

    fn semantic_tokens(
        &self,
        _: Entity<Buffer>,
        _: &mut App,
    ) -> Option<Shared<Task<std::result::Result<BufferSemanticTokens, Arc<anyhow::Error>>>>> {
        None
    }

    fn supports_semantic_tokens(&self, _: &Entity<Buffer>, _: &mut App) -> bool {
        false
    }
}

impl CodeActionProvider for CellLanguageProvider {
    fn id(&self) -> Arc<str> {
        "notebook".into()
    }

    fn code_actions(
        &self,
        buffer: &Entity<Buffer>,
        range: Range<TextAnchor>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<CodeAction>>> {
        let (Some(project), Some((_, document, start)), Some((_, _, end))) = (
            self.project.upgrade(),
            self.document_position(buffer, range.start, cx),
            self.document_position(buffer, range.end, cx),
        ) else {
            return Task::ready(Ok(Vec::new()));
        };
        CodeActionProvider::code_actions(&project, &document, start..end, window, cx)
    }

    fn apply_code_action(
        &self,
        buffer: Entity<Buffer>,
        action: CodeAction,
        push_to_history: bool,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<ProjectTransaction>> {
        let (Some(project), Some(cells), Some(document)) = (
            self.project.upgrade(),
            self.document.upgrade(),
            self.document_buffer(cx),
        ) else {
            return Task::ready(Ok(ProjectTransaction::default()));
        };
        // The server's own answer would sort the imports of the whole notebook together.
        if is_organize_imports(&action) {
            let tidied = cells.update(cx, |cells, cx| {
                cells.tidy_cells(vec![buffer], CellTidying::OrganizeImports, cx)
            });
            return cx.spawn(async move |_| {
                tidied.await?;
                Ok(ProjectTransaction::default())
            });
        }
        let applied = project.update(cx, |project, cx| {
            project.apply_code_action(document.clone(), action, push_to_history, cx)
        });
        cx.spawn(async move |cx| {
            let mut transaction = applied.await?;
            if transaction.0.remove(&document).is_some() {
                cells.update(cx, |cells, cx| cells.carry_changes_to_cells(cx))?;
            }
            Ok(transaction)
        })
    }
}

fn is_organize_imports(action: &CodeAction) -> bool {
    let LspAction::Action(action) = &action.lsp_action else {
        return false;
    };
    let organize_imports = CodeActionKind::SOURCE_ORGANIZE_IMPORTS;
    action.kind.as_ref().is_some_and(|kind| {
        // Servers add their name, as in `source.organizeImports.ruff`.
        kind.as_str()
            .strip_prefix(organize_imports.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

fn all_rows(buffer: &Entity<Buffer>, cx: &App) -> Range<BufferRow> {
    0..buffer.read(cx).max_point().row + 1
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
            ("files, n = !ls -l", "files, n = []# -l"),
            ("x = %timeit f()", "x = []#meit f()"),
            // Python that only looks like a command.
            ("x == y != z", "x == y != z"),
            ("x = !é", "x = !é"),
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
                    inlay_hint_provider: Some(lsp::OneOf::Left(true)),
                    rename_provider: Some(lsp::OneOf::Left(true)),
                    references_provider: Some(lsp::OneOf::Left(true)),
                    code_action_provider: Some(lsp::CodeActionProviderCapability::Simple(true)),
                    document_formatting_provider: Some(lsp::OneOf::Left(true)),
                    diagnostic_provider: Some(lsp::DiagnosticServerCapabilities::Options(
                        Default::default(),
                    )),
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
    async fn suzuri_problems_are_underlined_in_their_cell(cx: &mut TestAppContext) {
        let (project, notebook, mut server, cx) = open_python_notebook(
            &[
                "x: int = 'a'",
                "%%bash\nls",
                "f = !ls\nawait g()\ndisplay(y)\nx",
            ],
            cx,
        )
        .await;
        let uri = server
            .receive_notification::<lsp::notification::DidOpenTextDocument>()
            .await
            .text_document
            .uri;
        let problem = |range, message: &str, code: Option<&str>| lsp::Diagnostic {
            range,
            severity: Some(lsp::DiagnosticSeverity::ERROR),
            code: code.map(|code| lsp::NumberOrString::String(code.to_string())),
            message: lsp::DiagnosticMessage::String(message.to_string()),
            ..Default::default()
        };
        let problems = vec![
            problem(lsp_range(0, 9, 12), "not an int", None),
            // On a line that the server sees differently.
            problem(lsp_range(3, 0, 1), "unused", None),
            // About imports that end their cell, and about the code of two cells.
            problem(lsp_range(0, 0, 12), "un-sorted imports", Some("I001")),
            problem(
                lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(3, 4)),
                "split in two",
                None,
            ),
            problem(
                lsp_range(4, 0, 9),
                "`await` outside of an asynchronous function",
                Some("invalid-syntax"),
            ),
            problem(
                lsp_range(5, 0, 7),
                "Name `display` used when not defined",
                Some("unresolved-reference"),
            ),
            problem(
                lsp_range(5, 8, 9),
                "Name `y` used when not defined",
                Some("unresolved-reference"),
            ),
            problem(
                lsp_range(6, 0, 1),
                "Expression value is unused",
                Some("reportUnusedExpression"),
            ),
        ];
        let shown = |index: usize, cx: &mut VisualTestContext| {
            cell_editor(&notebook, index, cx).read_with(cx, |editor, cx| {
                let buffer = editor.buffer().read(cx).as_singleton().unwrap();
                let buffer = buffer.read(cx);
                buffer
                    .buffer_diagnostics(None)
                    .into_iter()
                    .map(|entry| {
                        let start = entry.range.start.to_point(buffer);
                        let end = entry.range.end.to_point(buffer);
                        (start.row, start.column..end.column)
                    })
                    .collect::<Vec<_>>()
            })
        };

        server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams::new(
            uri.clone(),
            problems,
            None,
        ));
        cx.run_until_parked();
        assert_eq!(shown(0, cx), [(0, 9..12)]);
        assert_eq!(shown(1, cx), []);
        assert_eq!(shown(2, cx), [(2, 8..9)]);
        project.read_with(cx, |project, cx| {
            assert_eq!(project.diagnostic_summary(false, cx).error_count, 0);
        });
        notebook.read_with(cx, |notebook, cx| {
            assert!(!notebook.is_dirty(cx), "problems are not edits");
        });

        server.notify::<lsp::notification::PublishDiagnostics>(lsp::PublishDiagnosticsParams::new(
            uri,
            Vec::new(),
            None,
        ));
        cx.run_until_parked();
        assert_eq!(shown(0, cx), []);
        assert_eq!(shown(2, cx), []);
    }

    #[gpui::test]
    async fn suzuri_problems_are_asked_for_after_an_edit(cx: &mut TestAppContext) {
        let (project, notebook, server, cx) = open_python_notebook(&["x = 1", "y"], cx).await;
        let document = document(&notebook, cx);
        let text = Arc::new(std::sync::Mutex::new(String::new()));
        // Finds a problem in every line that says `bad`, and answers a second question
        // about the same text with "unchanged", as ty does.
        server.set_request_handler::<lsp::request::DocumentDiagnosticRequest, _, _>({
            let text = text.clone();
            move |params, _| {
                let text = text.lock().unwrap().clone();
                let report = if params.previous_result_id.as_ref() == Some(&text) {
                    lsp::DocumentDiagnosticReport::Unchanged(
                        lsp::RelatedUnchangedDocumentDiagnosticReport {
                            related_documents: None,
                            unchanged_document_diagnostic_report:
                                lsp::UnchangedDocumentDiagnosticReport { result_id: text },
                        },
                    )
                } else {
                    let items = text
                        .lines()
                        .enumerate()
                        .filter(|(_, line)| *line == "bad")
                        .map(|(row, _)| lsp::Diagnostic {
                            range: lsp_range(row as u32, 0, 3),
                            severity: Some(lsp::DiagnosticSeverity::ERROR),
                            message: lsp::DiagnosticMessage::String("bad".to_string()),
                            ..Default::default()
                        })
                        .collect();
                    lsp::DocumentDiagnosticReport::Full(lsp::RelatedFullDocumentDiagnosticReport {
                        related_documents: None,
                        full_document_diagnostic_report: lsp::FullDocumentDiagnosticReport {
                            result_id: Some(text),
                            items,
                        },
                    })
                };
                async move { Ok(lsp::DocumentDiagnosticReportResult::Report(report)) }
            }
        });
        let mut problem_counts = |cx: &mut VisualTestContext| {
            *text.lock().unwrap() = document.read_with(cx, |document, _| document.text());
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            project.read_with(cx, |project, cx| {
                assert_eq!(project.diagnostic_summary(false, cx).error_count, 0);
            });
            [0, 1].map(|index| {
                cell_editor(&notebook, index, cx).read_with(cx, |editor, cx| {
                    let buffer = editor.buffer().read(cx).as_singleton().unwrap();
                    buffer.read(cx).buffer_diagnostics(None).len()
                })
            })
        };

        edit_cell(&notebook, 1, "bad", cx);
        assert_eq!(problem_counts(cx), [0, 1]);
        let cells = notebook.read_with(cx, |notebook, _| notebook.cells_document.clone().unwrap());
        cells.update(cx, |cells, cx| cells.refresh_when_idle(cx));
        assert_eq!(problem_counts(cx), [0, 1], "unchanged problems stay");
        edit_cell(&notebook, 0, "bad", cx);
        assert_eq!(problem_counts(cx), [1, 1]);
        edit_cell(&notebook, 1, "good", cx);
        assert_eq!(problem_counts(cx), [1, 0]);
    }

    #[gpui::test]
    async fn suzuri_inlay_hints_appear_in_their_cell(cx: &mut TestAppContext) {
        let (_, notebook, server, cx) =
            open_python_notebook(&["def f(a): pass", "x = f(1)"], cx).await;
        // Marks every assignment with the number of lines above it.
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let document = document(&notebook, cx);
        let text = Arc::new(std::sync::Mutex::new(String::new()));
        server.set_request_handler::<lsp::request::InlayHintRequest, _, _>({
            let (requests, text) = (requests.clone(), text.clone());
            move |_, _| {
                requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let hints = text
                    .lock()
                    .unwrap()
                    .lines()
                    .enumerate()
                    .filter(|(_, line)| line.starts_with("x ="))
                    .map(|(row, _)| lsp::InlayHint {
                        position: lsp::Position::new(row as u32, 1),
                        label: lsp::InlayHintLabel::String(format!(": T{row}")),
                        kind: Some(lsp::InlayHintKind::TYPE),
                        text_edits: None,
                        tooltip: None,
                        padding_left: None,
                        padding_right: None,
                        data: None,
                    })
                    .collect();
                async move { Ok(Some(hints)) }
            }
        });
        // Only an editor that has been drawn asks for hints.
        for index in [0, 1] {
            let editor = cell_editor(&notebook, index, cx);
            cx.draw(
                gpui::Point::default(),
                gpui::size(px(500.), px(300.)),
                |_, _| gpui::div().size_full().child(editor),
            );
        }
        let shown = |index: usize, cx: &mut VisualTestContext| {
            *text.lock().unwrap() = document.read_with(cx, |document, _| document.text());
            cx.executor().advance_clock(Duration::from_secs(2));
            cx.run_until_parked();
            cell_editor(&notebook, index, cx).update(cx, |editor, cx| editor.display_text(cx))
        };
        assert_eq!(shown(1, cx), "x = f(1)", "hints are off by default");

        cx.update(|_, cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .project
                        .all_languages
                        .languages
                        .0
                        .entry("Python".into())
                        .or_default()
                        .inlay_hints
                        .get_or_insert_default()
                        .enabled = Some(true);
                });
            })
        });
        assert_eq!(shown(1, cx), "x: T1 = f(1)");
        assert_eq!(shown(0, cx), "def f(a): pass");

        // The other cell's hints are asked for again, and replace the old ones.
        requests.store(0, std::sync::atomic::Ordering::SeqCst);
        edit_cell(&notebook, 0, "def f(a):\n    pass", cx);
        assert_eq!(shown(1, cx), "x: T2 = f(1)");
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);

        edit_cell(&notebook, 1, "%%bash\nx = 1", cx);
        assert_eq!(shown(1, cx), "%%bash\nx = 1");
    }

    #[gpui::test]
    async fn suzuri_rename_changes_every_cell(cx: &mut TestAppContext) {
        let (_, notebook, server, cx) = open_python_notebook(
            &[
                "%matplotlib inline\ndef old(a): pass",
                "# old",
                "é = old(old)",
            ],
            cx,
        )
        .await;
        server.set_request_handler::<lsp::request::Rename, _, _>(|params, _| async move {
            let position = params.text_document_position;
            assert_eq!(position.position, lsp::Position::new(3, 4));
            let edits = [(1, 4), (3, 4), (3, 8)].map(|(row, start)| {
                lsp::TextEdit::new(lsp_range(row, start, start + 3), params.new_name.clone())
            });
            Ok(Some(lsp::WorkspaceEdit {
                changes: Some([(position.text_document.uri, edits.to_vec())].into()),
                ..Default::default()
            }))
        });
        let provider = cx.update(|_, cx| {
            let document = notebook.read(cx).cells_document.as_ref().unwrap();
            CellLanguageProvider {
                document: document.downgrade(),
                project: document.read(cx).project.clone(),
            }
        });
        let buffer = cell_editor(&notebook, 2, cx).read_with(cx, |editor, cx| {
            editor.buffer().read(cx).as_singleton().unwrap()
        });
        let renamed = cx.update(|_, cx| {
            let position = buffer.read(cx).anchor_before(TextPoint::new(0, 5));
            provider
                .perform_rename(&buffer, position, "new_name".to_string(), None, cx)
                .unwrap()
        });
        // The editor would open a tab for whatever this holds.
        assert!(renamed.await.unwrap().0.is_empty());
        cx.run_until_parked();
        let renamed = [
            "%matplotlib inline\ndef new_name(a): pass",
            "# old",
            "é = new_name(new_name)",
        ];
        assert_eq!(super::disk_sync::tests::sources(&notebook, cx), renamed);
        assert_eq!(
            document_text(&notebook, cx),
            format!("{}\n", renamed.join("\n")).replace("%mat", "#mat")
        );

        edit_mode(&notebook, 2, cx);
        assert!(undo_or_redo(
            &notebook,
            super::cell_history::HistoryDirection::Undo,
            cx
        ));
        assert_eq!(
            super::disk_sync::tests::sources(&notebook, cx)[2],
            "é = old(old)"
        );
    }

    fn edit_mode(notebook: &Entity<NotebookEditor>, index: usize, cx: &mut VisualTestContext) {
        notebook.update_in(cx, |notebook, window, cx| {
            notebook.selected_cell_index = index;
            notebook.enter_edit_mode(&EnterEditMode, window, cx);
        });
    }

    fn undo_or_redo(
        notebook: &Entity<NotebookEditor>,
        direction: super::cell_history::HistoryDirection,
        cx: &mut VisualTestContext,
    ) -> bool {
        let applied = notebook.update_in(cx, |notebook, window, cx| {
            notebook.apply_text_history(direction, window, cx)
        });
        cx.run_until_parked();
        applied
    }

    /// Makes `edits` in the cells the way a quick fix does.
    async fn quick_fix(
        notebook: &Entity<NotebookEditor>,
        server: &lsp::FakeLanguageServer,
        cell: usize,
        edits: Vec<(lsp::Range, &'static str)>,
        cx: &mut VisualTestContext,
    ) -> Result<()> {
        server.set_request_handler::<lsp::request::CodeActionRequest, _, _>(move |params, _| {
            let edits = edits
                .iter()
                .map(|(range, text)| lsp::TextEdit::new(*range, text.to_string()))
                .collect();
            let action = lsp::CodeAction {
                title: "Fix".to_string(),
                edit: Some(lsp::WorkspaceEdit {
                    changes: Some([(params.text_document.uri, edits)].into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            async move { Ok(Some(vec![lsp::CodeActionOrCommand::CodeAction(action)])) }
        });
        let provider = cx.update(|_, cx| {
            let document = notebook.read(cx).cells_document.as_ref().unwrap();
            CellLanguageProvider {
                document: document.downgrade(),
                project: document.read(cx).project.clone(),
            }
        });
        let buffer = cell_editor(notebook, cell, cx).read_with(cx, |editor, cx| {
            editor.buffer().read(cx).as_singleton().unwrap()
        });
        let actions = cx.update(|window, cx| {
            let start = buffer.read(cx).anchor_before(0);
            provider.code_actions(&buffer, start..start, window, cx)
        });
        let action = actions.await?.remove(0);
        let transaction = cx
            .update(|window, cx| provider.apply_code_action(buffer, action, true, window, cx))
            .await?;
        assert!(transaction.0.is_empty(), "the hidden document would open");
        cx.run_until_parked();
        Ok(())
    }

    #[gpui::test]
    async fn suzuri_quick_fixes_change_their_cells(cx: &mut TestAppContext) {
        let original = [
            "%%bash\nls",
            "%%time\nos.path\nimport sys",
            "a = !ls\nb = 1",
        ];
        let (_, notebook, server, cx) = open_python_notebook(&original, cx).await;
        let sources = |cx: &mut VisualTestContext| super::disk_sync::tests::sources(&notebook, cx);
        let undo = |cx: &mut VisualTestContext| {
            notebook.update_in(cx, |notebook, window, cx| {
                notebook.enter_command_mode(window, cx)
            });
            undo_or_redo(&notebook, super::cell_history::HistoryDirection::Undo, cx)
        };

        // An import at the top passes the shell cell and stays below the cell magic.
        let top = lsp_range(0, 0, 0);
        quick_fix(&notebook, &server, 1, vec![(top, "import os\n")], cx)
            .await
            .unwrap();
        assert_eq!(sources(cx)[1], "%%time\nimport os\nos.path\nimport sys");
        assert_eq!(
            document_text(&notebook, cx),
            "\n\n#%time\nimport os\nos.path\nimport sys\na = []#\nb = 1\n"
        );
        assert!(undo(cx));
        assert_eq!(sources(cx), original);

        // Removing a cell's last line also removes the line break above it.
        let line = lsp::Range::new(lsp::Position::new(4, 0), lsp::Position::new(5, 0));
        quick_fix(&notebook, &server, 1, vec![(line, "")], cx)
            .await
            .unwrap();
        assert_eq!(sources(cx)[1], "%%time\nos.path");
        assert_eq!(sources(cx)[2], original[2]);
        assert!(undo(cx));

        // Changes to two cells are one step.
        let edits = vec![(lsp_range(3, 0, 2), "io"), (lsp_range(6, 0, 1), "c")];
        quick_fix(&notebook, &server, 1, edits, cx).await.unwrap();
        assert_eq!(sources(cx)[1], "%%time\nio.path\nimport sys");
        assert_eq!(sources(cx)[2], "a = !ls\nc = 1");
        assert!(undo(cx));
        assert_eq!(sources(cx), original);

        // The server saw something else in this line, so nothing is changed.
        let edits = vec![(lsp_range(3, 0, 2), "io"), (lsp_range(5, 4, 7), "None")];
        assert!(quick_fix(&notebook, &server, 1, edits, cx).await.is_err());
        assert_eq!(sources(cx), original);
        assert!(!document_text(&notebook, cx).contains("None"));
    }

    #[gpui::test]
    async fn suzuri_only_the_edited_cell_marks_quick_fixes(cx: &mut TestAppContext) {
        let (_, notebook, _server, cx) = open_python_notebook(&["a", "b"], cx).await;
        let marked = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            notebook.read_with(cx, |notebook, cx| {
                let cells = &notebook.cells_document.as_ref().unwrap().read(cx).cells;
                cells
                    .iter()
                    .map(|cell| cell.shows_quick_fix_marker)
                    .collect::<Vec<_>>()
            })
        };
        edit_mode(&notebook, 1, cx);
        assert_eq!(marked(cx), [Some(false), Some(true)]);
        notebook.update_in(cx, |notebook, window, cx| {
            notebook.enter_command_mode(window, cx)
        });
        assert_eq!(marked(cx), [Some(false), Some(false)]);
    }

    #[gpui::test]
    async fn suzuri_change_to_several_cells_is_undone_at_once(cx: &mut TestAppContext) {
        use super::cell_history::HistoryDirection::{Redo, Undo};
        let original = ["a = 1", "a", "b"];
        let (_, notebook, server, cx) = open_python_notebook(&original, cx).await;
        let sources = |cx: &mut VisualTestContext| super::disk_sync::tests::sources(&notebook, cx);
        let edits = vec![(lsp_range(0, 0, 1), "x"), (lsp_range(1, 0, 1), "x")];
        quick_fix(&notebook, &server, 0, edits, cx).await.unwrap();
        let changed = ["x = 1", "x", "b"];
        assert_eq!(sources(cx), changed);

        edit_mode(&notebook, 2, cx);
        assert!(!undo_or_redo(&notebook, Undo, cx), "not this cell's change");
        edit_mode(&notebook, 1, cx);
        assert!(undo_or_redo(&notebook, Undo, cx));
        assert_eq!(sources(cx), original);
        edit_mode(&notebook, 0, cx);
        assert!(undo_or_redo(&notebook, Redo, cx));
        assert_eq!(sources(cx), changed);

        // What was typed since stays.
        edit_mode(&notebook, 1, cx);
        cell_editor(&notebook, 1, cx).update_in(cx, |editor, window, cx| {
            editor.move_to_end(&Default::default(), window, cx);
            editor.insert(" + 1", window, cx);
        });
        assert!(!undo_or_redo(&notebook, Undo, cx), "the typing comes first");
        edit_mode(&notebook, 0, cx);
        assert!(undo_or_redo(&notebook, Undo, cx));
        assert_eq!(sources(cx), ["a = 1", "a + 1", "b"]);

        // In command mode, the latest change of either kind is undone.
        let edits = vec![(lsp_range(0, 0, 1), "y")];
        quick_fix(&notebook, &server, 0, edits, cx).await.unwrap();
        notebook.update_in(cx, |notebook, window, cx| {
            notebook.selected_cell_index = 2;
            notebook.enter_command_mode(window, cx);
            notebook.delete_cell(window, cx);
        });
        cx.run_until_parked();
        assert_eq!(sources(cx), ["y = 1", "a + 1"]);
        assert!(
            !undo_or_redo(&notebook, Undo, cx),
            "the deletion comes first"
        );
        notebook.update_in(cx, |notebook, window, cx| {
            assert!(notebook.apply_cell_history(Undo, window, cx));
        });
        assert!(undo_or_redo(&notebook, Undo, cx));
        assert_eq!(sources(cx), ["a = 1", "a + 1", "b"]);
        assert!(undo_or_redo(&notebook, Redo, cx));
        assert_eq!(sources(cx), ["y = 1", "a + 1", "b"]);
    }

    #[gpui::test]
    async fn suzuri_cells_are_formatted_one_by_one(cx: &mut TestAppContext) {
        let original = ["import b\n%pip install c\nx=1;", "%%bash\nls=1", "y=2"];
        let (project, notebook, server, cx) = open_python_notebook(&original, cx).await;
        cx.update(|_, cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.formatter = Some(
                        settings::FormatterList::Single(settings::Formatter::LanguageServer(
                            settings::LanguageServerFormatterSpecifier::Current,
                        )),
                    );
                });
            })
        });
        let opened = Arc::new(std::sync::Mutex::new(HashMap::default()));
        server.handle_notification::<lsp::notification::DidOpenTextDocument, _>({
            let opened = opened.clone();
            move |params, _| {
                let document = params.text_document;
                opened.lock().unwrap().insert(document.uri, document.text);
            }
        });
        server.handle_notification::<lsp::notification::DidChangeTextDocument, _>({
            let opened = opened.clone();
            move |params, _| {
                let mut opened = opened.lock().unwrap();
                // The document of all cells was opened before this.
                let Some(text) = opened.get_mut(&params.text_document.uri) else {
                    return;
                };
                for change in params.content_changes {
                    let Some(range) = change.range else {
                        *text = change.text;
                        continue;
                    };
                    let offset = |position: lsp::Position| {
                        text.split_inclusive('\n')
                            .take(position.line as usize)
                            .map(str::len)
                            .sum::<usize>()
                            + position.character as usize
                    };
                    let range = offset(range.start)..offset(range.end);
                    text.replace_range(range, &change.text);
                }
            }
        });
        // Puts spaces around `=`, and removes semicolons as ruff does.
        let formatted = Arc::new(std::sync::Mutex::new(Vec::new()));
        server.set_request_handler::<lsp::request::Formatting, _, _>({
            let formatted = formatted.clone();
            move |params, _| {
                let uri = params.text_document.uri;
                let text = opened
                    .lock()
                    .unwrap()
                    .get(&uri)
                    .cloned()
                    .unwrap_or_default();
                formatted.lock().unwrap().push(text.clone());
                let new_text = text.replace('=', " = ").replace(';', "") + "\n";
                let end = lsp::Position::new(text.lines().count() as u32, 0);
                let range = lsp::Range::new(lsp::Position::new(0, 0), end);
                async move { Ok(Some(vec![lsp::TextEdit::new(range, new_text)])) }
            }
        });
        let sources = |cx: &mut VisualTestContext| super::disk_sync::tests::sources(&notebook, cx);
        let format = |cx: &mut VisualTestContext| {
            notebook.update_in(cx, |notebook, window, cx| {
                notebook.format_cells(&Default::default(), window, cx)
            });
            cx.run_until_parked();
        };

        edit_mode(&notebook, 2, cx);
        format(cx);
        assert_eq!(sources(cx), [original[0], original[1], "y = 2"]);

        notebook.update_in(cx, |notebook, window, cx| {
            notebook.enter_command_mode(window, cx)
        });
        formatted.lock().unwrap().clear();
        format(cx);
        assert_eq!(
            sources(cx),
            ["import b\n%pip install c\nx = 1;", original[1], "y  =  2"]
        );
        assert_eq!(
            formatted.lock().unwrap()[0],
            "import b\nsuzuri_cell_command_0_\nx=1;\n"
        );
        assert!(undo_or_redo(
            &notebook,
            super::cell_history::HistoryDirection::Undo,
            cx
        ));
        assert_eq!(sources(cx), [original[0], original[1], "y = 2"]);
        project.read_with(cx, |project, cx| {
            let summary = project.diagnostic_summary(false, cx);
            assert_eq!(summary.error_count + summary.warning_count, 0);
        });
    }

    #[gpui::test]
    async fn suzuri_references_are_listed_by_cell(cx: &mut TestAppContext) {
        let (_, notebook, server, cx) =
            open_python_notebook(&["def f():\n    pass", "if 1:\n    f()", "f"], cx).await;
        server.set_request_handler::<lsp::request::References, _, _>(|params, _| async move {
            let uri = params.text_document_position.text_document.uri;
            assert_eq!(
                params.text_document_position.position,
                lsp::Position::new(0, 4)
            );
            let ranges = [lsp_range(4, 0, 1), lsp_range(0, 4, 5), lsp_range(3, 4, 5)];
            Ok(Some(
                ranges
                    .map(|range| lsp::Location::new(uri.clone(), range))
                    .to_vec(),
            ))
        });
        edit_mode(&notebook, 0, cx);
        cell_editor(&notebook, 0, cx).update_in(cx, |editor, window, cx| {
            editor.change_selections(Default::default(), window, cx, |selections| {
                selections.select_ranges([TextPoint::new(0, 4)..TextPoint::new(0, 4)])
            });
        });
        for (always_list, expected) in [
            (
                false,
                vec![("Cell 2, line 2", "f()"), ("Cell 3, line 1", "f")],
            ),
            (
                true,
                vec![
                    ("Cell 1, line 1", "def f():"),
                    ("Cell 2, line 2", "f()"),
                    ("Cell 3, line 1", "f"),
                ],
            ),
        ] {
            let action = FindAllReferences {
                always_open_multibuffer: always_list,
                ..Default::default()
            };
            let references = notebook
                .update_in(cx, |notebook, window, cx| {
                    notebook.references_at_cursor(&action, window, cx)
                })
                .unwrap()
                .await
                .unwrap();
            let listed = references
                .iter()
                .map(|reference| (reference.place.as_str(), reference.line.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(listed, expected);
            assert!(
                references
                    .iter()
                    .all(|reference| &reference.line[reference.name.clone()] == "f")
            );
        }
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
        notebook.update_in(cx, |notebook, window, cx| {
            notebook.selected_cell_index = 1;
            notebook.enter_edit_mode(&EnterEditMode, window, cx);
        });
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

        // Escape closes the parameters, and only the next one leaves the cell.
        for still_editing in [true, false] {
            notebook.update_in(cx, |notebook, window, cx| {
                notebook.handle_enter_command_mode(&EnterCommandMode, window, cx);
                assert_eq!(
                    matches!(notebook.notebook_mode, NotebookMode::Edit),
                    still_editing
                );
            });
        }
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
