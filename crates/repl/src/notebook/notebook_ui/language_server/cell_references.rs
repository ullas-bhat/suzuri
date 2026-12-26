//! Find all references from a cell.
//!
//! The editor lists references in a tab with an excerpt of every file. The cells are not
//! files, so a notebook shows a searchable list instead, and goes to the one chosen.

use super::*;
use fuzzy::StringMatchCandidate;
use gpui::{DismissEvent, EventEmitter};
use picker::PickerDelegate;
use settings::Settings as _;
use theme_settings::ThemeSettings;
use ui::{HighlightedLabel, ListItem, ListItemSpacing};
use workspace::{ModalView, Workspace};

#[derive(Clone)]
pub(super) struct Reference {
    location: Location,
    /// Such as `Cell 3, line 2` or `helpers.py, line 10`.
    pub(super) place: String,
    /// The line of code, without its indentation.
    pub(super) line: String,
    /// Where the name is in `line`.
    pub(super) name: Range<usize>,
}

impl NotebookEditor {
    /// The notebook captures the action before the cell's editor, which would do nothing
    /// without a workspace to show the results in.
    pub(in super::super) fn find_all_references(
        &mut self,
        action: &FindAllReferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(references) = self.references_at_cursor(action, window, cx) else {
            return;
        };
        cx.stop_propagation();
        let always_list = action.always_open_multibuffer;
        cx.spawn_in(window, async move |this, cx| {
            let references = references.await?;
            this.update_in(cx, |this, window, cx| {
                this.show_references(references, always_list, window, cx)
            })
        })
        .detach_and_log_err(cx);
    }

    pub(super) fn references_at_cursor(
        &mut self,
        action: &FindAllReferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<Vec<Reference>>>> {
        let cells = self.cells_document.clone()?;
        let id = self.cell_order.get(self.selected_cell_index)?;
        let editor = self.cell_map.get(id)?.editor(cx)?.clone();
        if !editor.focus_handle(cx).is_focused(window) {
            return None;
        }
        let editor = editor.read(cx);
        let cursor = editor.selections.newest_anchor().head();
        let (buffer, position) = editor
            .buffer()
            .read(cx)
            .text_anchor_for_position(cursor, cx)?;
        let cursor = position.to_offset(buffer.read(cx));
        let (document, position) = cells.update(cx, |cells, cx| {
            cells.update_text(cx);
            cells.document_position(&buffer, position, cx)
        })?;
        let locations = self.project.update(cx, |project, cx| {
            project.references(&document, position, cx)
        });
        // As in a file, the one under the cursor is left out unless all are asked for.
        let include_cursor = action.always_open_multibuffer;
        Some(cx.spawn(async move |this, cx| {
            let locations = locations.await?.unwrap_or_default();
            this.update(cx, |this, cx| {
                let cells = cells.read(cx);
                let locations = locations
                    .into_iter()
                    .filter_map(|location| cells.location_in_cell(location, cx))
                    .filter(|location| {
                        let found_in = location.buffer.read(cx);
                        let start = location.range.start.to_offset(found_in);
                        let end = location.range.end.to_offset(found_in);
                        include_cursor
                            || location.buffer != buffer
                            || !(start..=end).contains(&cursor)
                    })
                    .collect();
                this.describe_references(locations, cx)
            })
        }))
    }

    /// Sorts references with the notebook's own first, in the order of its cells.
    fn describe_references(&self, locations: Vec<Location>, cx: &App) -> Vec<Reference> {
        let mut references = locations
            .into_iter()
            .map(|location| {
                let buffer = location.buffer.read(cx);
                let range =
                    location.range.start.to_point(buffer)..location.range.end.to_point(buffer);
                let row = range.start.row;
                let line = buffer
                    .text_for_range(
                        TextPoint::new(row, 0)..TextPoint::new(row, buffer.line_len(row)),
                    )
                    .collect::<String>();
                let indentation = line.len() - line.trim_start().len();
                let name_end = if range.end.row == row {
                    range.end.column as usize
                } else {
                    line.len()
                };
                let name = (range.start.column as usize).saturating_sub(indentation)
                    ..name_end.saturating_sub(indentation);

                let cell_index = self.cell_order.iter().position(|id| {
                    self.cell_map
                        .get(id)
                        .and_then(|cell| cell.editor(cx))
                        .is_some_and(|editor| {
                            editor.read(cx).buffer().read(cx).as_singleton().as_ref()
                                == Some(&location.buffer)
                        })
                });
                let file = match (cell_index, buffer.file()) {
                    (Some(index), _) => format!("Cell {}", index + 1),
                    (None, Some(file)) => file.full_path(cx).to_string_lossy().into_owned(),
                    (None, None) => "untitled".to_string(),
                };
                let order = (
                    cell_index.unwrap_or(usize::MAX),
                    file.clone(),
                    range.start,
                    range.end,
                );
                let reference = Reference {
                    place: format!("{file}, line {}", row + 1),
                    line: line.trim_start().to_string(),
                    name,
                    location,
                };
                (order, reference)
            })
            .collect::<Vec<_>>();
        references.sort_by(|(first, _), (second, _)| first.cmp(second));
        // Two servers can report the same one.
        references.dedup_by(|(first, _), (second, _)| first == second);
        references
            .into_iter()
            .map(|(_, reference)| reference)
            .collect()
    }

    fn show_references(
        &mut self,
        mut references: Vec<Reference>,
        always_list: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if references.len() == 1 && !always_list {
            if let Some(reference) = references.pop() {
                self.open_definition(reference.location, window, cx);
            }
            return;
        }
        let Some(workspace) = Workspace::for_window(window, cx).filter(|_| !references.is_empty())
        else {
            return;
        };
        let notebook = cx.weak_entity();
        // Deferred because opening a modal can read the active item, which is this
        // notebook and is being updated right now.
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    ReferencePicker::new(notebook, references, window, cx)
                });
            });
        });
    }
}

struct ReferencePicker {
    picker: Entity<Picker<ReferencePickerDelegate>>,
}

impl ReferencePicker {
    fn new(
        notebook: WeakEntity<NotebookEditor>,
        references: Vec<Reference>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let candidates = references
            .iter()
            .enumerate()
            .map(|(index, reference)| {
                StringMatchCandidate::new(index, &format!("{} {}", reference.line, reference.place))
            })
            .collect::<Vec<_>>();
        let delegate = ReferencePickerDelegate {
            modal: cx.weak_entity(),
            notebook,
            matches: (0..references.len()).collect(),
            references,
            candidates: Arc::new(candidates),
            selected_index: 0,
        };
        Self {
            picker: cx.new(|cx| {
                Picker::uniform_list(delegate, window, cx)
                    .initial_width(rems(40.))
                    .show_scrollbar(true)
            }),
        }
    }
}

impl EventEmitter<DismissEvent> for ReferencePicker {}
impl ModalView for ReferencePicker {}

impl Focusable for ReferencePicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for ReferencePicker {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        v_flex().child(self.picker.clone())
    }
}

struct ReferencePickerDelegate {
    modal: WeakEntity<ReferencePicker>,
    notebook: WeakEntity<NotebookEditor>,
    references: Vec<Reference>,
    candidates: Arc<Vec<StringMatchCandidate>>,
    /// The references that match the query, in the order of the notebook.
    matches: Vec<usize>,
    selected_index: usize,
}

impl PickerDelegate for ReferencePickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "notebook references"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        format!("Search {} references...", self.references.len()).into()
    }

    fn match_count(&self) -> usize {
        self.matches.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_index
    }

    fn set_selected_index(&mut self, index: usize, _: &mut Window, _: &mut Context<Picker<Self>>) {
        self.selected_index = index;
    }

    fn update_matches(
        &mut self,
        query: String,
        window: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Task<()> {
        let candidates = self.candidates.clone();
        cx.spawn_in(window, async move |this, cx| {
            let query = query.trim();
            let mut matches = if query.is_empty() {
                (0..candidates.len()).collect::<Vec<_>>()
            } else {
                let max_results = candidates.len();
                fuzzy::match_strings(
                    candidates,
                    query,
                    false,
                    true,
                    max_results,
                    Default::default(),
                    cx.background_executor().clone(),
                )
                .await
                .into_iter()
                .map(|found| found.candidate_id)
                .collect()
            };
            matches.sort_unstable();
            this.update(cx, |this, cx| {
                this.delegate.matches = matches;
                this.delegate.selected_index = 0;
                cx.notify();
            })
            // The list was closed while searching.
            .ok();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let location = self
            .matches
            .get(self.selected_index)
            .and_then(|index| self.references.get(*index))
            .map(|reference| reference.location.clone());
        // Dismissed first: closing the list gives the focus back to where it was, and the
        // jump then moves it.
        self.dismissed(window, cx);
        if let Some(location) = location {
            let notebook = self.notebook.clone();
            window.defer(cx, move |window, cx| {
                notebook
                    .update(cx, |notebook, cx| {
                        notebook.open_definition(location, window, cx)
                    })
                    .log_err();
            });
        }
    }

    fn dismissed(&mut self, _: &mut Window, cx: &mut Context<Picker<Self>>) {
        self.modal
            .update(cx, |_, cx| cx.emit(DismissEvent))
            // Already closed.
            .ok();
    }

    fn render_match(
        &self,
        index: usize,
        selected: bool,
        _: &mut Window,
        cx: &mut Context<Picker<Self>>,
    ) -> Option<ListItem> {
        let reference = self.references.get(*self.matches.get(index)?)?;
        let name = reference
            .line
            .char_indices()
            .map(|(index, _)| index)
            .filter(|index| reference.name.contains(index))
            .collect::<Vec<_>>();
        let code_font = ThemeSettings::get_global(cx).buffer_font.clone();
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    div()
                        .min_w_0()
                        .font(code_font)
                        .child(HighlightedLabel::new(reference.line.clone(), name).truncate()),
                )
                .end_slot(
                    Label::new(reference.place.clone())
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                ),
        )
    }
}
