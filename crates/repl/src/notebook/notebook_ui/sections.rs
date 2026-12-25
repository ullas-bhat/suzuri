//! Sections of a notebook: the cells under each Markdown heading.
//!
//! A heading's section runs from its cell to the next cell with a heading of the same or
//! a higher level, so it includes the heading's subheadings. The outline (see
//! `heading_outline`), collapsing and "Run Section" all read the structure kept here.
//!
//! Collapsing only changes what is drawn. `cell_order` and `cell_map` never change, so
//! saving, running and undo treat a hidden cell like any other. Which sections are
//! collapsed is kept for as long as the notebook is open and is not written to the file.
//!
//! One rule keeps the rest simple: the selected cell is never hidden. When something
//! selects a hidden cell (undo, a new cell, a jump from the outline), the sections
//! around it expand.

use super::*;
use collections::HashSet;
use gpui::EntityId;
use pulldown_cmark::{Event, Parser, Tag, TagEnd};
use std::ops::Range;

/// Actions live here instead of in `zed_actions` to keep that shared file unchanged.
actions!(
    notebook,
    [
        /// Collapses the cells under the selected cell's Markdown heading.
        CollapseSection,
        /// Expands the cells under the selected Markdown heading.
        ExpandSection,
        /// Runs every code cell under the selected cell's Markdown heading, including
        /// its subheadings and cells that are collapsed.
        RunSection,
    ]
);

/// A heading in one of the notebook's Markdown cells.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Heading {
    pub(super) cell_id: CellId,
    pub(super) cell_index: usize,
    /// How many headings it is nested under, counted across cells.
    pub(super) depth: usize,
    pub(super) text: SharedString,
    /// The cells it covers, starting with its own. Only its own when another heading in
    /// the same cell ends it.
    pub(super) section: Range<usize>,
}

/// A heading as written in a cell, before it is placed among the other cells.
#[derive(Clone, Debug, PartialEq)]
struct ParsedHeading {
    level: usize,
    text: SharedString,
}

/// The headings of a cell, with what they were parsed from.
struct ParsedCell {
    // A cell reloaded from disk keeps its id but gets a new buffer, whose version can
    // equal the old one's, so the version alone does not identify the text.
    buffer_id: EntityId,
    version: clock::Global,
    headings: Vec<ParsedHeading>,
}

#[derive(Default)]
pub(super) struct Sections {
    parsed: HashMap<CellId, ParsedCell>,
    /// The order `headings` was built for.
    cell_order: Vec<CellId>,
    headings: Vec<Heading>,
    /// Each heading cell's section, by cell index. A cell with several headings has one
    /// section, that of its highest heading, as in VS Code.
    cell_sections: HashMap<usize, Range<usize>>,
    /// The heading cells whose sections are collapsed.
    collapsed: HashSet<CellId>,
    hidden: HashSet<CellId>,
    /// The selection the outline was last drawn for.
    selected_cell: Option<CellId>,
}

impl Sections {
    pub(super) fn headings(&self) -> &[Heading] {
        &self.headings
    }

    fn rebuild(&mut self, cell_order: &[CellId]) {
        let parsed = &self.parsed;
        let headings_in = |index: usize| {
            cell_order
                .get(index)
                .and_then(|id| parsed.get(id))
                .map_or(&[][..], |cell| cell.headings.as_slice())
        };
        // The first cell after `index` with a heading at `level` or above.
        let section_end = |index: usize, level: usize| {
            (index + 1..cell_order.len())
                .find(|later| headings_in(*later).iter().any(|h| h.level <= level))
                .unwrap_or(cell_order.len())
        };

        let mut headings = Vec::new();
        let mut cell_sections = HashMap::default();
        // The levels of the headings that enclose the current one.
        let mut enclosing_levels: Vec<usize> = Vec::new();
        for (cell_index, cell_id) in cell_order.iter().enumerate() {
            let in_cell = headings_in(cell_index);
            if let Some(level) = in_cell.iter().map(|heading| heading.level).min() {
                cell_sections.insert(cell_index, cell_index..section_end(cell_index, level));
            }
            for (position, heading) in in_cell.iter().enumerate() {
                while enclosing_levels.last().is_some_and(|l| *l >= heading.level) {
                    enclosing_levels.pop();
                }
                let ends_in_cell = in_cell
                    .iter()
                    .skip(position + 1)
                    .any(|later| later.level <= heading.level);
                let end = if ends_in_cell {
                    cell_index + 1
                } else {
                    section_end(cell_index, heading.level)
                };
                headings.push(Heading {
                    cell_id: cell_id.clone(),
                    cell_index,
                    depth: enclosing_levels.len(),
                    text: heading.text.clone(),
                    section: cell_index..end,
                });
                enclosing_levels.push(heading.level);
            }
        }
        self.headings = headings;
        self.cell_sections = cell_sections;
        self.cell_order = cell_order.to_vec();
    }

    fn is_collapsed(&self, index: usize) -> bool {
        self.cell_sections.contains_key(&index)
            && self
                .cell_order
                .get(index)
                .is_some_and(|id| self.collapsed.contains(id))
    }

    fn is_hidden(&self, index: usize) -> bool {
        self.cell_order
            .get(index)
            .is_some_and(|id| self.hidden.contains(id))
    }

    /// Expands every section that hides the cell.
    fn reveal(&mut self, index: usize) {
        for (heading_index, section) in &self.cell_sections {
            if *heading_index != index
                && section.contains(&index)
                && let Some(id) = self.cell_order.get(*heading_index)
            {
                self.collapsed.remove(id);
            }
        }
    }

    fn hidden_cells(&self) -> HashSet<CellId> {
        self.cell_sections
            .iter()
            .filter(|(index, _)| self.is_collapsed(**index))
            .flat_map(|(index, section)| index + 1..section.end)
            .filter_map(|index| self.cell_order.get(index).cloned())
            .collect()
    }

    /// The heading cell whose section most closely contains the cell: the cell itself if
    /// it has a heading.
    fn enclosing_heading(&self, index: usize) -> Option<usize> {
        self.cell_sections
            .iter()
            .filter(|(_, section)| section.contains(&index))
            .map(|(heading_index, _)| *heading_index)
            .max()
    }

    /// The end of what moves together with a visible cell: its whole section when that is
    /// collapsed, otherwise only the cell.
    fn block_end(&self, index: usize) -> usize {
        match self.cell_sections.get(&index) {
            Some(section) if self.is_collapsed(index) => section.end,
            _ => index + 1,
        }
    }
}

/// Finds the headings in a cell with a Markdown parser, so that a `#` line inside a
/// fenced code block does not count. Headings without text are left out: they appear for
/// a moment while a heading is being typed.
fn parse_headings(source: &str) -> Vec<ParsedHeading> {
    let mut headings = Vec::new();
    let mut current: Option<(usize, String)> = None;
    for event in Parser::new(source) {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                current = Some((level as usize, String::new()));
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((level, text)) = current.take()
                    && !text.trim().is_empty()
                {
                    headings.push(ParsedHeading {
                        level,
                        text: text.trim().to_string().into(),
                    });
                }
            }
            Event::Text(text) | Event::Code(text) => {
                if let Some((_, heading)) = &mut current {
                    heading.push_str(&text);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, heading)) = &mut current {
                    heading.push(' ');
                }
            }
            _ => {}
        }
    }
    headings
}

impl NotebookEditor {
    /// Brings the sections up to date with the cells and the selection.
    ///
    /// The notebook's cells change in many places, most of them upstream code, so instead
    /// of a call in each one this runs on every render and before any use of the
    /// sections. It is cheap when nothing changed: only cells whose text changed are
    /// parsed again.
    pub(super) fn sync_sections(&mut self, cx: &mut Context<Self>) {
        let mut parsed_any = false;
        for (id, cell) in &self.cell_map {
            let Cell::Markdown(cell) = cell else {
                continue;
            };
            let editor = cell.read(cx).editor().read(cx);
            let Some(buffer) = editor.buffer().read(cx).as_singleton() else {
                continue;
            };
            let buffer_id = buffer.entity_id();
            let buffer = buffer.read(cx);
            let version = buffer.version();
            let is_current =
                self.sections.parsed.get(id).is_some_and(|parsed| {
                    parsed.buffer_id == buffer_id && parsed.version == version
                });
            if is_current {
                continue;
            }
            let headings = parse_headings(&buffer.text());
            if headings.is_empty() {
                // Otherwise a heading typed here later would start out collapsed.
                self.sections.collapsed.remove(id);
            }
            self.sections.parsed.insert(
                id.clone(),
                ParsedCell {
                    buffer_id,
                    version,
                    headings,
                },
            );
            parsed_any = true;
        }

        let order_changed = self.sections.cell_order != self.cell_order;
        if parsed_any || order_changed {
            let cell_map = &self.cell_map;
            self.sections
                .parsed
                .retain(|id, _| cell_map.contains_key(id));
            self.sections.rebuild(&self.cell_order);
        }

        self.sections.reveal(self.selected_cell_index);
        let hidden = self.sections.hidden_cells();
        let hidden_changed = hidden != self.sections.hidden;
        // The list remembers heights by position, so it also has to measure again when
        // hidden cells move to other positions.
        if hidden_changed || (order_changed && !hidden.is_empty()) {
            self.sections.hidden = hidden;
            self.cell_list.remeasure();
        }

        let selected_cell = self.cell_order.get(self.selected_cell_index).cloned();
        let selection_changed = selected_cell != self.sections.selected_cell;
        self.sections.selected_cell = selected_cell;

        if parsed_any || order_changed || selection_changed {
            // The outline is drawn in another part of the window and may already have been
            // drawn in this frame. Notifying during a render has no effect, hence the
            // defer.
            let outline = self.heading_outline.clone();
            cx.defer(move |cx| outline.update(cx, |_, cx| cx.notify()));
        }
    }

    /// The nearest visible cell from `index` on, in the given direction.
    pub(super) fn visible_cell_from(
        &mut self,
        index: usize,
        direction: SectionDirection,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.sync_sections(cx);
        let is_visible = |index: &usize| !self.sections.is_hidden(*index);
        match direction {
            SectionDirection::Up => (0..=index).rev().find(is_visible),
            SectionDirection::Down => (index..self.cell_order.len()).find(is_visible),
        }
    }

    fn set_section_collapsed(
        &mut self,
        heading_index: usize,
        collapsed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_sections(cx);
        let Some(section) = self.sections.cell_sections.get(&heading_index).cloned() else {
            return;
        };
        let Some(id) = self.cell_order.get(heading_index).cloned() else {
            return;
        };
        if collapsed {
            // A heading with nothing under it has nothing to collapse.
            if section.len() < 2 {
                return;
            }
            self.sections.collapsed.insert(id);
            if section.contains(&self.selected_cell_index) {
                // The selection, and with it the focus, must not stay in a cell that is
                // about to disappear.
                self.selected_cell_index = heading_index;
                self.enter_command_mode(window, cx);
            }
        } else {
            self.sections.collapsed.remove(&id);
        }
        self.sync_sections(cx);
        self.cell_list.scroll_to_reveal_item(heading_index);
        cx.notify();
    }

    /// Collapses the section the selected cell is in. On a heading that is already
    /// collapsed, collapses the section around it, so repeating the key works outwards.
    pub(super) fn collapse_section(
        &mut self,
        _: &CollapseSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_sections(cx);
        let selected = self.selected_cell_index;
        let heading_index = self
            .sections
            .cell_sections
            .iter()
            .filter(|(index, section)| {
                section.len() > 1
                    && section.contains(&selected)
                    && !self.sections.is_collapsed(**index)
            })
            .map(|(index, _)| *index)
            .max();
        if let Some(heading_index) = heading_index {
            self.set_section_collapsed(heading_index, true, window, cx);
        }
    }

    pub(super) fn expand_section(
        &mut self,
        _: &ExpandSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_section_collapsed(self.selected_cell_index, false, window, cx);
    }

    pub(super) fn run_selected_section(
        &mut self,
        _: &RunSection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_sections(cx);
        let section = self
            .sections
            .enclosing_heading(self.selected_cell_index)
            .and_then(|heading| self.sections.cell_sections.get(&heading).cloned());
        if let Some(section) = section {
            self.run_section(section, window, cx);
        }
    }

    /// Runs the code cells in `section` in order, the way Run All runs the whole
    /// notebook. Hidden cells run too, and stay hidden.
    pub(super) fn run_section(
        &mut self,
        section: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        for cell_id in self.section_code_cells(section) {
            self.execute_cell(cell_id, window, cx);
        }
    }

    pub(super) fn section_code_cells(&self, section: Range<usize>) -> Vec<CellId> {
        self.cell_order
            .iter()
            .skip(section.start)
            .take(section.len())
            .filter(|id| matches!(self.cell_map.get(*id), Some(Cell::Code(_))))
            .cloned()
            .collect()
    }

    /// Moves the selected cell past its visible neighbour when either of them is a
    /// collapsed heading, whose hidden cells have to move with it. Returns false when
    /// neither is, leaving the move to upstream's swap of two cells.
    pub(super) fn move_with_collapsed_section(
        &mut self,
        direction: SectionDirection,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_sections(cx);
        let start = self.selected_cell_index;
        let end = self.sections.block_end(start);
        // The two neighbouring blocks to exchange, as `first..middle..last`.
        let (first, middle, last) = match direction {
            SectionDirection::Down => (start, end, self.sections.block_end(end)),
            SectionDirection::Up => {
                let Some(above) = start.checked_sub(1) else {
                    return false;
                };
                let above = (0..=above)
                    .rev()
                    .find(|index| !self.sections.is_hidden(*index))
                    .unwrap_or(above);
                (above, start, end)
            }
        };
        if last - first <= 2 && middle - first <= 1 {
            return false;
        }
        if last > self.cell_order.len() {
            // A collapsed section at the end of the notebook has nowhere further to go.
            return true;
        }

        let collapsed_before = self.collapsed_section_lengths();
        self.cell_order[first..last].rotate_left(middle - first);
        self.selected_cell_index = match direction {
            SectionDirection::Down => first + (last - middle),
            SectionDirection::Up => first,
        };
        // In its new place a collapsed heading can cover other cells than before. Expand
        // it then, because cells must not vanish as a side effect of a move.
        self.sections.rebuild(&self.cell_order);
        let collapsed_after = self.collapsed_section_lengths();
        for (id, length) in collapsed_before {
            if collapsed_after.get(&id) != Some(&length) {
                self.sections.collapsed.remove(&id);
            }
        }
        // `rebuild` recorded the new order, which would hide the move from
        // `sync_sections`.
        self.sections.cell_order.clear();
        self.sync_sections(cx);
        self.cell_list
            .scroll_to_reveal_item(self.selected_cell_index);
        cx.notify();
        true
    }

    fn collapsed_section_lengths(&self) -> HashMap<CellId, usize> {
        self.sections
            .cell_sections
            .iter()
            .filter(|(index, _)| self.sections.is_collapsed(**index))
            .filter_map(|(index, section)| {
                Some((self.cell_order.get(*index)?.clone(), section.len()))
            })
            .collect()
    }

    /// Selects a heading's cell and scrolls it to the top, expanding whatever hides it.
    pub(super) fn jump_to_heading(
        &mut self,
        cell_id: &CellId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.cell_order.iter().position(|id| id == cell_id) else {
            return;
        };
        self.selected_cell_index = index;
        self.enter_command_mode(window, cx);
        self.sync_sections(cx);
        self.cell_list.scroll_to(gpui::ListOffset {
            item_ix: index,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    /// Whether the list should draw nothing for this cell.
    pub(super) fn is_cell_hidden(&self, index: usize) -> bool {
        self.sections.is_hidden(index)
    }

    /// Adds the section controls to a drawn cell that has a heading: a chevron in the
    /// gutter, a run button that shows on hover and, while collapsed, a row that says how
    /// many cells are hidden and whether any of them is running or failed.
    pub(super) fn render_section_controls(
        &self,
        index: usize,
        cell: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(section) = self
            .sections
            .cell_sections
            .get(&index)
            .filter(|section| section.len() > 1)
            .cloned()
        else {
            return cell;
        };
        let collapsed = self.sections.is_collapsed(index);
        let has_code = !self.section_code_cells(section.clone()).is_empty();
        let group = SharedString::from(format!("notebook-section-{index}"));
        // Lines the controls up with a code cell's run button. The first cell has extra
        // space above it (`cell_position_spacer`).
        let top = px(CODE_BLOCK_INSET - 2.0)
            + if index == 0 {
                DynamicSpacing::Base12.px(cx)
            } else {
                px(0.)
            };

        let chevron = IconButton::new(
            ("toggle-section", index),
            if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            },
        )
        .icon_size(IconSize::Small)
        .icon_color(Color::Muted)
        .tooltip(move |_, cx| {
            if collapsed {
                Tooltip::for_action("Expand section", &ExpandSection, cx)
            } else {
                Tooltip::for_action("Collapse section", &CollapseSection, cx)
            }
        })
        .on_click(cx.listener(move |this, _, window, cx| {
            this.set_section_collapsed(index, !collapsed, window, cx);
        }));

        v_flex()
            .w_full()
            .group(group.clone())
            .child(
                div()
                    .relative()
                    .w_full()
                    .child(cell)
                    .child(
                        h_flex()
                            .absolute()
                            .top(top)
                            .left_0()
                            .w(px(GUTTER_WIDTH))
                            .justify_center()
                            // Hides the gutter's line behind the icon.
                            .bg(cx.theme().colors().editor_background)
                            .child(chevron),
                    )
                    .when(has_code && !collapsed, |this| {
                        this.child(
                            div()
                                .absolute()
                                .top(top)
                                .right_0()
                                .visible_on_hover(group)
                                .child(self.render_run_section_button(index, section.clone(), cx)),
                        )
                    }),
            )
            .when(collapsed, |this| {
                this.child(self.render_collapsed_row(index, section, has_code, cx))
            })
            .into_any_element()
    }

    fn render_run_section_button(
        &self,
        index: usize,
        section: Range<usize>,
        cx: &mut Context<Self>,
    ) -> IconButton {
        IconButton::new(("run-section", index), IconName::PlayFilled)
            .icon_size(IconSize::Small)
            .icon_color(Color::Muted)
            .tooltip(|_, cx| Tooltip::for_action("Run section", &RunSection, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.run_section(section.clone(), window, cx);
            }))
    }

    fn render_collapsed_row(
        &self,
        index: usize,
        section: Range<usize>,
        has_code: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let hidden_count = section.len() - 1;
        let label = if hidden_count == 1 {
            "1 cell hidden".to_string()
        } else {
            format!("{hidden_count} cells hidden")
        };
        // Without this, an error in a collapsed section would go unnoticed.
        let mut is_running = false;
        let mut has_error = false;
        for id in self.section_code_cells(section.clone()) {
            if let Some(Cell::Code(cell)) = self.cell_map.get(&id) {
                let cell = cell.read(cx);
                is_running |= cell.is_executing();
                has_error |= cell.has_error();
            }
        }

        h_flex()
            .w_full()
            .pl(px(GUTTER_WIDTH + MEDIUM_SPACING_SIZE))
            .pb_2()
            .gap_2()
            .child(
                Button::new(("expand-section", index), label)
                    .label_size(LabelSize::Small)
                    .color(Color::Muted)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_section_collapsed(index, false, window, cx);
                    })),
            )
            .when(has_code, |this| {
                this.child(self.render_run_section_button(index, section, cx))
            })
            .when(is_running, |this| {
                this.child(
                    Label::new("Running")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .when(has_error, |this| {
                this.child(
                    Label::new("A hidden cell has an error")
                        .size(LabelSize::Small)
                        .color(Color::Error),
                )
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum SectionDirection {
    Up,
    Down,
}

#[cfg(test)]
mod tests {
    use super::super::cell_history::HistoryDirection;
    use super::super::disk_sync::tests::{open_notebook, sources, state};
    use super::*;
    use gpui::{TestAppContext, VisualTestContext};
    use serde_json::json;

    /// A notebook in which each source starting with `#` is a Markdown cell and every
    /// other one a code cell.
    fn notebook_with(sources: &[&str]) -> String {
        let cells = sources
            .iter()
            .enumerate()
            .map(|(index, source)| {
                let id = format!("cell-{index}");
                if source.starts_with('#') {
                    json!({
                        "cell_type": "markdown", "id": id, "metadata": {}, "source": [source],
                    })
                } else {
                    json!({
                        "cell_type": "code", "id": id, "metadata": {}, "source": [source],
                        "execution_count": null, "outputs": [],
                    })
                }
            })
            .collect::<Vec<_>>();
        json!({ "cells": cells, "metadata": {}, "nbformat": 4, "nbformat_minor": 5 }).to_string()
    }

    const NESTED: &[&str] = &["intro", "# A", "a1", "## B", "b1", "b2", "# C", "c1"];

    fn update<R>(
        notebook: &Entity<NotebookEditor>,
        cx: &mut VisualTestContext,
        change: impl FnOnce(&mut NotebookEditor, &mut Window, &mut Context<NotebookEditor>) -> R,
    ) -> R {
        let result = notebook.update_in(cx, |notebook, window, cx| {
            let result = change(notebook, window, cx);
            // Stands in for the render that would follow.
            notebook.sync_sections(cx);
            result
        });
        cx.run_until_parked();
        result
    }

    /// The sources of the cells that are not hidden.
    fn visible(notebook: &Entity<NotebookEditor>, cx: &VisualTestContext) -> Vec<String> {
        notebook.read_with(cx, |notebook, cx| {
            notebook
                .cell_order
                .iter()
                .enumerate()
                .filter(|(index, _)| !notebook.is_cell_hidden(*index))
                .map(|(_, id)| notebook.cell_map[id].current_source(cx))
                .collect()
        })
    }

    fn set_collapsed(
        notebook: &Entity<NotebookEditor>,
        index: usize,
        collapsed: bool,
        cx: &mut VisualTestContext,
    ) {
        update(notebook, cx, |notebook, window, cx| {
            notebook.set_section_collapsed(index, collapsed, window, cx)
        });
    }

    fn select(notebook: &Entity<NotebookEditor>, index: usize, cx: &mut VisualTestContext) {
        update(notebook, cx, |notebook, window, cx| {
            notebook.selected_cell_index = index;
            notebook.enter_command_mode(window, cx);
        });
    }

    fn selected(notebook: &Entity<NotebookEditor>, cx: &VisualTestContext) -> usize {
        notebook.read_with(cx, |notebook, _| notebook.selected_cell_index)
    }

    #[test]
    fn test_parsing_headings() {
        let parsed = |source: &str| {
            parse_headings(source)
                .into_iter()
                .map(|heading| (heading.level, heading.text.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parsed("# Load `data` **now**\n\ntext\n\nSecond\n---\n\n### Third ###"),
            [
                (1, "Load data now".to_string()),
                (2, "Second".to_string()),
                (3, "Third".to_string()),
            ]
        );
        assert_eq!(parsed("```\n# a comment\n```\n#hashtag\n\n#"), []);
    }

    #[gpui::test]
    async fn test_headings_nest_across_cells(cx: &mut TestAppContext) {
        let contents = notebook_with(&["# A\n\n### Deep", "a1", "## B\n\n## B2", "b1", "# C"]);
        let (_, _, notebook, cx) = open_notebook(contents, cx).await;
        update(&notebook, cx, |notebook, _, cx| {
            notebook.sync_sections(cx);
            let headings = notebook
                .sections
                .headings()
                .iter()
                .map(|h| (h.text.as_ref(), h.depth, h.section.clone()))
                .collect::<Vec<_>>();
            assert_eq!(
                headings,
                [
                    ("A", 0, 0..4),
                    ("Deep", 1, 0..2),
                    // Ended by the next heading in the same cell.
                    ("B", 1, 2..3),
                    ("B2", 1, 2..4),
                    ("C", 0, 4..5),
                ]
            );
        });
    }

    #[gpui::test]
    async fn test_collapsing_hides_the_section_and_changes_nothing_else(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_with(NESTED), cx).await;
        set_collapsed(&notebook, 3, true, cx);
        assert_eq!(
            visible(&notebook, cx),
            ["intro", "# A", "a1", "## B", "# C", "c1"]
        );
        set_collapsed(&notebook, 1, true, cx);
        assert_eq!(visible(&notebook, cx), ["intro", "# A", "# C", "c1"]);
        assert_eq!(sources(&notebook, cx), NESTED);
        assert_eq!(
            state(&notebook, cx),
            (false, false),
            "collapsing leaves nothing to save"
        );
        // The inner section stays collapsed while the outer one is opened.
        set_collapsed(&notebook, 1, false, cx);
        assert_eq!(
            visible(&notebook, cx),
            ["intro", "# A", "a1", "## B", "# C", "c1"]
        );
    }

    #[gpui::test]
    async fn test_collapsing_from_inside_works_outwards(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_with(NESTED), cx).await;
        update(&notebook, cx, |notebook, window, cx| {
            notebook.selected_cell_index = 4;
            notebook.enter_edit_mode(&EnterEditMode, window, cx);
        });
        let collapse = |notebook: &mut NotebookEditor,
                        window: &mut Window,
                        cx: &mut Context<NotebookEditor>| {
            notebook.collapse_section(&CollapseSection, window, cx)
        };
        update(&notebook, cx, collapse);
        assert_eq!(selected(&notebook, cx), 3);
        notebook.update_in(cx, |notebook, window, _| {
            assert!(
                notebook.focus_handle.is_focused(window),
                "typing must not go on in the hidden cell"
            );
        });
        update(&notebook, cx, collapse);
        assert_eq!(selected(&notebook, cx), 1);
        assert_eq!(visible(&notebook, cx), ["intro", "# A", "# C", "c1"]);
        update(&notebook, cx, |notebook, window, cx| {
            notebook.expand_section(&ExpandSection, window, cx)
        });
        assert_eq!(
            visible(&notebook, cx),
            ["intro", "# A", "a1", "## B", "# C", "c1"]
        );
    }

    #[gpui::test]
    async fn test_selection_skips_hidden_cells(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_with(NESTED), cx).await;
        set_collapsed(&notebook, 1, true, cx);
        select(&notebook, 1, cx);
        update(&notebook, cx, |notebook, window, cx| {
            notebook.select_next(&menu::SelectNext, SelectionMode::SelectOnly, window, cx)
        });
        assert_eq!(selected(&notebook, cx), 6);
        update(&notebook, cx, |notebook, window, cx| {
            notebook.select_previous(&menu::SelectPrevious, SelectionMode::SelectOnly, window, cx)
        });
        assert_eq!(selected(&notebook, cx), 1);
        update(&notebook, cx, |notebook, window, cx| {
            notebook.run_and_advance(&RunAndAdvance, window, cx)
        });
        assert_eq!(selected(&notebook, cx), 6);
        // With the last section collapsed, its heading is the last cell to select.
        set_collapsed(&notebook, 6, true, cx);
        update(&notebook, cx, |notebook, window, cx| {
            notebook.select_next(&menu::SelectNext, SelectionMode::SelectOnly, window, cx);
            assert_eq!(notebook.selected_cell_index, 6);
            notebook.select_last(&menu::SelectLast, window, cx);
            assert_eq!(notebook.selected_cell_index, 6);
        });
        assert_eq!(visible(&notebook, cx), ["intro", "# A", "# C"]);
    }

    #[gpui::test]
    async fn test_selecting_a_hidden_cell_reveals_it(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_with(NESTED), cx).await;
        set_collapsed(&notebook, 3, true, cx);
        set_collapsed(&notebook, 1, true, cx);
        // As the outline does.
        update(&notebook, cx, |notebook, window, cx| {
            let id = notebook.cell_order[3].clone();
            notebook.jump_to_heading(&id, window, cx)
        });
        assert_eq!(selected(&notebook, cx), 3);
        assert_eq!(
            visible(&notebook, cx),
            ["intro", "# A", "a1", "## B", "# C", "c1"],
            "the heading's own section stays collapsed"
        );
        // A cell added below a collapsed heading would otherwise be invisible.
        update(&notebook, cx, |notebook, window, cx| {
            notebook.add_code_block(window, cx)
        });
        assert_eq!(selected(&notebook, cx), 4);
        assert_eq!(visible(&notebook, cx).len(), NESTED.len() + 1);
    }

    #[gpui::test]
    async fn test_editing_a_heading_updates_sections(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_with(NESTED), cx).await;
        set_collapsed(&notebook, 1, true, cx);
        select(&notebook, 6, cx);
        // Lowering "# C" puts it, still selected, under the collapsed "# A".
        update(&notebook, cx, |notebook, window, cx| {
            let editor = notebook.cell_map[&notebook.cell_order[6]]
                .editor(cx)
                .cloned()
                .unwrap();
            editor.update(cx, |editor, cx| editor.set_text("## C", window, cx));
        });
        assert_eq!(visible(&notebook, cx).len(), NESTED.len());
        notebook.read_with(cx, |notebook, _| {
            let depths = notebook
                .sections
                .headings()
                .iter()
                .map(|heading| heading.depth)
                .collect::<Vec<_>>();
            assert_eq!(depths, [0, 1, 1]);
        });
    }

    #[gpui::test]
    async fn test_a_collapsed_section_moves_as_one(cx: &mut TestAppContext) {
        let contents = notebook_with(&["# A", "a1", "a2", "# B", "b1", "# C"]);
        let (_, _, notebook, cx) = open_notebook(contents, cx).await;
        set_collapsed(&notebook, 0, true, cx);
        set_collapsed(&notebook, 3, true, cx);
        select(&notebook, 0, cx);
        let move_down =
            |notebook: &mut NotebookEditor,
             window: &mut Window,
             cx: &mut Context<NotebookEditor>| notebook.move_cell_down(window, cx);
        update(&notebook, cx, move_down);
        assert_eq!(
            sources(&notebook, cx),
            ["# B", "b1", "# A", "a1", "a2", "# C"]
        );
        assert_eq!(visible(&notebook, cx), ["# B", "# A", "# C"]);
        assert_eq!(selected(&notebook, cx), 2);
        update(&notebook, cx, move_down);
        update(&notebook, cx, move_down);
        assert_eq!(
            sources(&notebook, cx),
            ["# B", "b1", "# C", "# A", "a1", "a2"],
            "a section at the end stays there"
        );
        update(&notebook, cx, |notebook, window, cx| {
            notebook.move_cell_up(window, cx);
        });
        update(&notebook, cx, |notebook, window, cx| {
            notebook.move_cell_up(window, cx);
        });
        assert_eq!(
            sources(&notebook, cx),
            ["# A", "a1", "a2", "# B", "b1", "# C"]
        );
        assert_eq!(visible(&notebook, cx), ["# A", "# B", "# C"]);

        // Each move is one step to undo.
        update(&notebook, cx, |notebook, window, cx| {
            assert!(notebook.apply_cell_history(HistoryDirection::Undo, window, cx));
        });
        assert_eq!(
            sources(&notebook, cx),
            ["# B", "b1", "# A", "a1", "a2", "# C"]
        );
    }

    #[gpui::test]
    async fn test_a_move_does_not_hide_other_cells(cx: &mut TestAppContext) {
        let contents = notebook_with(&["one", "## B", "b1", "# C", "c1"]);
        let (_, _, notebook, cx) = open_notebook(contents, cx).await;
        set_collapsed(&notebook, 1, true, cx);
        select(&notebook, 1, cx);
        // "## B" now also covers "c1".
        update(&notebook, cx, |notebook, window, cx| {
            notebook.move_cell_down(window, cx)
        });
        assert_eq!(sources(&notebook, cx), ["one", "# C", "## B", "b1", "c1"]);
        assert_eq!(visible(&notebook, cx).len(), 5);
    }

    #[gpui::test]
    async fn test_running_a_section_includes_subheadings_and_hidden_cells(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_with(NESTED), cx).await;
        // Without a chosen kernel each cell that is run reports an error, which shows
        // which cells were run without starting Python.
        let ran = |notebook: &Entity<NotebookEditor>, cx: &mut VisualTestContext| {
            notebook.update(cx, |notebook, cx| {
                let mut ran = Vec::new();
                for id in &notebook.cell_order {
                    if let Some(Cell::Code(cell)) = notebook.cell_map.get(id) {
                        cell.update(cx, |cell, cx| {
                            if cell.has_error() {
                                ran.push(cell.current_source(cx));
                            }
                            cell.clear_outputs();
                        });
                    }
                }
                ran
            })
        };
        set_collapsed(&notebook, 1, true, cx);
        select(&notebook, 1, cx);
        update(&notebook, cx, |notebook, window, cx| {
            notebook.run_selected_section(&RunSection, window, cx)
        });
        assert_eq!(ran(&notebook, cx), ["a1", "b1", "b2"]);
        assert_eq!(
            visible(&notebook, cx),
            ["intro", "# A", "# C", "c1"],
            "running leaves the section collapsed"
        );

        set_collapsed(&notebook, 1, false, cx);
        // From a cell inside the section.
        select(&notebook, 5, cx);
        update(&notebook, cx, |notebook, window, cx| {
            notebook.run_selected_section(&RunSection, window, cx)
        });
        assert_eq!(ran(&notebook, cx), ["b1", "b2"]);

        // Above the first heading there is no section.
        select(&notebook, 0, cx);
        update(&notebook, cx, |notebook, window, cx| {
            notebook.run_selected_section(&RunSection, window, cx)
        });
        assert!(ran(&notebook, cx).is_empty());
    }

    /// Draws the notebook, unlike the tests above, to check that hidden cells take no
    /// space and that drawing alone picks up a changed notebook.
    #[gpui::test]
    async fn test_hidden_cells_take_no_space(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_with(NESTED), cx).await;
        let draw = |cx: &mut VisualTestContext| {
            cx.draw(
                gpui::point(px(0.), px(0.)),
                gpui::size(px(800.), px(2000.)),
                |_, _| notebook.clone().into_any_element(),
            );
        };
        let heights = |cx: &mut VisualTestContext| {
            notebook.read_with(cx, |notebook, _| {
                (0..notebook.cell_order.len())
                    .map(|index| {
                        let bounds = notebook.cell_list.bounds_for_item(index);
                        bounds.map_or(px(0.), |bounds| bounds.size.height)
                    })
                    .collect::<Vec<_>>()
            })
        };
        draw(cx);
        let expanded = heights(cx);
        assert!(expanded.iter().all(|height| *height > px(0.)));

        notebook.update_in(cx, |notebook, window, cx| {
            notebook.set_section_collapsed(1, true, window, cx)
        });
        draw(cx);
        let collapsed = heights(cx);
        assert!(collapsed[2..6].iter().all(|height| *height == px(0.)));
        assert!(
            collapsed[1] > expanded[1],
            "the heading gains the row that says how many cells are hidden"
        );
        assert_eq!(collapsed[7], expanded[7]);

        notebook.update_in(cx, |notebook, window, cx| {
            notebook.set_section_collapsed(1, false, window, cx)
        });
        draw(cx);
        assert_eq!(heights(cx), expanded);
    }

    /// The outline panel finds the headings through `act_as_type`.
    #[gpui::test]
    async fn test_notebook_offers_its_outline(cx: &mut TestAppContext) {
        let (_, _, notebook, cx) = open_notebook(notebook_with(NESTED), cx).await;
        cx.update(|_, cx| {
            let item: Box<dyn ItemHandle> = Box::new(notebook.clone());
            assert!(item.act_as::<outline::ItemOutline>(cx).is_some());
        });
    }
}
