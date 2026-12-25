//! The notebook's outline: its Markdown headings, in the outline panel and in the popup
//! that `outline::Toggle` opens. Both read the structure kept in `sections`.
//!
//! The outline panel and the usual popup are built around a single editor, which a
//! notebook is not. The panel instead shows the view the notebook hands it as an
//! `outline::ItemOutline`; the popup is a picker of its own.

use super::sections::Heading;
use super::*;
use gpui::{DismissEvent, ScrollStrategy, UniformListScrollHandle, WeakEntity, uniform_list};
use language::{Outline, OutlineItem, OutlineSearchEntry};
use picker::PickerDelegate;
use ui::{ListItem, ListItemSpacing};
use workspace::{ModalView, Workspace};

/// What the outline panel shows while a notebook is the active tab.
pub(super) struct NotebookOutline {
    // Weak, because the panel holds this view: a strong handle would keep a closed
    // notebook, and its kernel, alive.
    notebook: WeakEntity<NotebookEditor>,
    focus_handle: FocusHandle,
    scroll_handle: UniformListScrollHandle,
    /// The row chosen with the arrow keys. `None` follows the notebook's selection.
    keyboard_row: Option<usize>,
    /// The row last scrolled to, so that scrolling the panel by hand is not undone on
    /// every render.
    revealed_row: Option<usize>,
}

impl NotebookOutline {
    pub(super) fn new(notebook: WeakEntity<NotebookEditor>, cx: &mut Context<Self>) -> Self {
        Self {
            notebook,
            focus_handle: cx.focus_handle(),
            scroll_handle: UniformListScrollHandle::new(),
            keyboard_row: None,
            revealed_row: None,
        }
    }

    fn headings(&self, cx: &App) -> Vec<Heading> {
        self.notebook
            .upgrade()
            .map(|notebook| notebook.read(cx).sections.headings().to_vec())
            .unwrap_or_default()
    }

    /// The heading the notebook's selected cell is under.
    fn current_row(&self, headings: &[Heading], cx: &App) -> Option<usize> {
        let selected = self.notebook.upgrade()?.read(cx).selected_cell_index;
        headings
            .iter()
            .rposition(|heading| heading.section.contains(&selected))
    }

    fn selected_row(&self, headings: &[Heading], cx: &App) -> Option<usize> {
        self.keyboard_row
            .filter(|row| *row < headings.len())
            .or_else(|| self.current_row(headings, cx))
    }

    fn select_next(&mut self, _: &menu::SelectNext, _: &mut Window, cx: &mut Context<Self>) {
        let headings = self.headings(cx);
        let row = self.selected_row(&headings, cx).map_or(0, |row| row + 1);
        self.select_row(row.min(headings.len().saturating_sub(1)), cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let headings = self.headings(cx);
        let row = self.selected_row(&headings, cx).unwrap_or(0);
        self.select_row(row.saturating_sub(1), cx);
    }

    fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        self.keyboard_row = Some(row);
        cx.notify();
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let headings = self.headings(cx);
        if let Some(heading) = self
            .selected_row(&headings, cx)
            .and_then(|row| headings.get(row))
        {
            self.jump_to(&heading.cell_id, window, cx);
        }
    }

    fn cancel(&mut self, _: &menu::Cancel, window: &mut Window, cx: &mut Context<Self>) {
        self.keyboard_row = None;
        if let Some(notebook) = self.notebook.upgrade() {
            window.focus(&notebook.focus_handle(cx), cx);
        }
        cx.notify();
    }

    fn jump_to(&mut self, cell_id: &CellId, window: &mut Window, cx: &mut Context<Self>) {
        self.keyboard_row = None;
        self.notebook
            .update(cx, |notebook, cx| {
                notebook.jump_to_heading(cell_id, window, cx)
            })
            .log_err();
        cx.notify();
    }

    fn render_row(
        &self,
        row: usize,
        heading: &Heading,
        is_selected: bool,
        cx: &mut Context<Self>,
    ) -> ListItem {
        let cell_id = heading.cell_id.clone();
        let section = heading.section.clone();
        let has_code = self.notebook.upgrade().is_some_and(|notebook| {
            !notebook
                .read(cx)
                .section_code_cells(section.clone())
                .is_empty()
        });
        ListItem::new(row)
            .indent_level(heading.depth)
            .indent_step_size(px(12.))
            .spacing(ListItemSpacing::Dense)
            .toggle_state(is_selected)
            .child(Label::new(heading.text.clone()).single_line().truncate())
            .when(has_code, |item| {
                item.end_slot(
                    IconButton::new(("run-heading", row), IconName::PlayFilled)
                        .icon_size(IconSize::XSmall)
                        .icon_color(Color::Muted)
                        .tooltip(Tooltip::text("Run section"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            // Otherwise the click also reaches the row and jumps.
                            cx.stop_propagation();
                            this.notebook
                                .update(cx, |notebook, cx| {
                                    notebook.run_section(section.clone(), window, cx)
                                })
                                .log_err();
                        })),
                )
                .show_end_slot_on_hover()
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.jump_to(&cell_id, window, cx);
            }))
    }
}

impl Focusable for NotebookOutline {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for NotebookOutline {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let headings = self.headings(cx);
        let selected_row = self.selected_row(&headings, cx);
        if selected_row != self.revealed_row {
            self.revealed_row = selected_row;
            if let Some(row) = selected_row {
                self.scroll_handle
                    .scroll_to_item(row, ScrollStrategy::Nearest);
            }
        }

        v_flex()
            .id("notebook-outline")
            .key_context("NotebookOutline menu")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::confirm))
            .on_action(cx.listener(Self::cancel))
            .size_full()
            .py_1()
            .map(|this| {
                if headings.is_empty() {
                    return this.items_center().justify_center().child(
                        Label::new("No headings in this notebook's Markdown cells")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    );
                }
                this.child(
                    uniform_list(
                        "notebook-outline-rows",
                        headings.len(),
                        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                            range
                                .filter_map(|row| {
                                    let heading = headings.get(row)?;
                                    Some(this.render_row(
                                        row,
                                        heading,
                                        selected_row == Some(row),
                                        cx,
                                    ))
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .size_full()
                    .track_scroll(&self.scroll_handle),
                )
            })
    }
}

impl NotebookEditor {
    /// Opens the searchable list of headings. The notebook captures `outline::Toggle`
    /// before the focused cell's editor does, because that editor would look for symbols
    /// in the one cell and find no workspace to show them in.
    pub(super) fn toggle_heading_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_sections(cx);
        if self.sections.headings().is_empty() {
            return;
        }
        let Some(workspace) = Workspace::for_window(window, cx) else {
            return;
        };
        let headings = self.sections.headings().to_vec();
        let current = headings
            .iter()
            .rposition(|heading| heading.section.contains(&self.selected_cell_index))
            .unwrap_or(0);
        let notebook = cx.weak_entity();
        // Deferred because opening a modal can read the active item, which is this
        // notebook and is being updated right now.
        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.toggle_modal(window, cx, |window, cx| {
                    HeadingPicker::new(notebook, headings, current, window, cx)
                });
            });
        });
    }
}

pub(super) struct HeadingPicker {
    picker: Entity<Picker<HeadingPickerDelegate>>,
}

impl HeadingPicker {
    fn new(
        notebook: WeakEntity<NotebookEditor>,
        headings: Vec<Heading>,
        current: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // `Outline` brings the fuzzy search other files' symbols use, which also lists the
        // parents of a match. Its ranges are positions in a buffer, which headings from
        // several cells do not have, so they hold the cell's index and are never read.
        let outline = Outline::new(
            headings
                .iter()
                .map(|heading| {
                    let range = heading.cell_index..heading.cell_index;
                    OutlineItem {
                        depth: heading.depth,
                        range: range.clone(),
                        selection_range: range.clone(),
                        source_range_for_text: range,
                        text: heading.text.clone(),
                        highlight_ranges: Vec::new(),
                        name_ranges: vec![0..heading.text.len()],
                        body_range: None,
                        annotation_range: None,
                    }
                })
                .collect(),
        );
        let delegate = HeadingPickerDelegate {
            modal: cx.weak_entity(),
            notebook,
            outline: Arc::new(outline),
            headings,
            current,
            matches: Vec::new(),
            selected_index: 0,
        };
        Self {
            picker: cx.new(|cx| Picker::uniform_list(delegate, window, cx).show_scrollbar(true)),
        }
    }
}

impl EventEmitter<DismissEvent> for HeadingPicker {}
impl ModalView for HeadingPicker {}

impl Focusable for HeadingPicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.picker.focus_handle(cx)
    }
}

impl Render for HeadingPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            // The same shortcut closes the popup.
            .on_action(
                cx.listener(|_, _: &zed_actions::outline::ToggleOutline, _, cx| {
                    cx.emit(DismissEvent)
                }),
            )
            .child(self.picker.clone())
    }
}

pub(super) struct HeadingPickerDelegate {
    modal: WeakEntity<HeadingPicker>,
    notebook: WeakEntity<NotebookEditor>,
    outline: Arc<Outline<usize>>,
    headings: Vec<Heading>,
    /// The heading the notebook's selection is under, selected until a query is typed.
    current: usize,
    matches: Vec<OutlineSearchEntry>,
    selected_index: usize,
}

impl PickerDelegate for HeadingPickerDelegate {
    type ListItem = ListItem;

    fn name() -> &'static str {
        "notebook headings"
    }

    fn placeholder_text(&self, _: &mut Window, _: &mut App) -> Arc<str> {
        "Search notebook headings...".into()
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
        let outline = self.outline.clone();
        cx.spawn_in(window, async move |this, cx| {
            // `Outline::search` returns nothing for an empty query.
            let is_query_empty = query.trim().is_empty();
            let matches = if is_query_empty {
                (0..outline.items.len())
                    .map(|candidate_id| OutlineSearchEntry::Ancestor { candidate_id })
                    .collect()
            } else {
                outline
                    .search(&query, cx.background_executor().clone())
                    .await
            };
            this.update(cx, |this, cx| {
                let delegate = &mut this.delegate;
                delegate.selected_index = if is_query_empty {
                    delegate.current
                } else {
                    // The best match, never one of the parents listed for context.
                    matches
                        .iter()
                        .enumerate()
                        .filter_map(|(index, entry)| Some((index, entry.as_match()?.score)))
                        .max_by(|(first_index, first), (second_index, second)| {
                            first.total_cmp(second).then(second_index.cmp(first_index))
                        })
                        .map_or(0, |(index, _)| index)
                };
                delegate.matches = matches;
                cx.notify();
            })
            // The popup was closed while searching.
            .ok();
        })
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<Picker<Self>>) {
        let cell_id = self
            .matches
            .get(self.selected_index)
            .and_then(|entry| self.headings.get(entry.candidate_id()))
            .map(|heading| heading.cell_id.clone());
        // Dismissed first: closing the popup gives the focus back to where it was, and the
        // jump then moves it to the notebook.
        self.dismissed(window, cx);
        if let Some(cell_id) = cell_id {
            let notebook = self.notebook.clone();
            window.defer(cx, move |window, cx| {
                notebook
                    .update(cx, |notebook, cx| {
                        notebook.jump_to_heading(&cell_id, window, cx)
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
        let entry = self.matches.get(index)?;
        let item = self.outline.items.get(entry.candidate_id())?;
        let ranges = entry.as_match().into_iter().flat_map(|m| m.ranges());
        Some(
            ListItem::new(index)
                .inset(true)
                .spacing(ListItemSpacing::Sparse)
                .toggle_state(selected)
                .child(
                    div()
                        .text_ui(cx)
                        .pl(rems(item.depth as f32))
                        .child(outline::render_item(item, ranges, cx)),
                ),
        )
    }
}
