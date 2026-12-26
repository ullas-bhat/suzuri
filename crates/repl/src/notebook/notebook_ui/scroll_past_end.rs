//! Lets a notebook scroll on past its last cell, as a code file does past its last line.
//!
//! The cell list has one more item than there are cells: an empty one at the end, almost as
//! tall as the notebook's view. The list's own bottom padding is no use for this, because
//! the scrollbar leaves it out and revealing a cell would scroll the padding into view too.

use super::*;
use editor::{EditorSettings, ScrollBeyondLastLine};
use gpui::canvas;
use std::{cell::Cell as StdCell, rc::Rc};

/// How many lines of text stay in view at the furthest scroll position. It is enough for
/// the end of the last cell: its last line and the padding below that.
const LINES_KEPT_IN_VIEW: f32 = 3.;

/// The height of the empty item, shared with the closure that draws the list's items.
pub(super) type TailHeight = Rc<StdCell<Pixels>>;

/// How many items the list has for this many cells.
pub(super) fn list_item_count(cell_count: usize) -> usize {
    cell_count + 1
}

impl NotebookEditor {
    /// Makes the list forget its items, after the cells were replaced.
    pub(super) fn reset_cell_list(&self) {
        self.cell_list.reset(list_item_count(self.cell_order.len()));
    }

    /// An invisible element that sets the empty item's height from the space the list gets.
    /// It has to come before the list among its siblings, so that the list is laid out with
    /// the new height in the same frame.
    pub(super) fn measure_tail(&self) -> impl IntoElement + use<> {
        let cell_list = self.cell_list.clone();
        let tail_height = self.tail_height.clone();
        canvas(
            move |bounds, window, cx| {
                let height = tail_height_in(bounds.size.height, window.line_height(), cx);
                if tail_height.replace(height) != height {
                    // The list remembers the height of an item that is out of view.
                    let item_count = cell_list.item_count();
                    cell_list.remeasure_items(item_count.saturating_sub(1)..item_count);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    }
}

/// Follows the setting that code files use.
fn tail_height_in(view_height: Pixels, line_height: Pixels, cx: &App) -> Pixels {
    let settings = EditorSettings::get_global(cx);
    match settings.scroll_beyond_last_line {
        ScrollBeyondLastLine::OnePage => {
            (view_height - line_height * LINES_KEPT_IN_VIEW).max(px(0.))
        }
        ScrollBeyondLastLine::VerticalScrollMargin => {
            line_height * settings.vertical_scroll_margin as f32
        }
        ScrollBeyondLastLine::Off => px(0.),
    }
}

#[cfg(test)]
mod tests {
    use super::super::disk_sync::tests::{notebook_json, open_notebook};
    use super::*;
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext, point, size};
    use settings::SettingsStore;

    fn draw(notebook: &Entity<NotebookEditor>, height: f32, cx: &mut VisualTestContext) {
        cx.draw(point(px(0.), px(0.)), size(px(800.), px(height)), |_, _| {
            notebook.clone().into_any_element()
        });
    }

    /// Scrolls down as far as it goes, and returns where the last cell ends below the top of
    /// the view, and the view's height.
    fn scroll_to_end(
        notebook: &Entity<NotebookEditor>,
        height: f32,
        cx: &mut VisualTestContext,
    ) -> (Pixels, Pixels) {
        let cell_list = notebook.read_with(cx, |notebook, _| notebook.cell_list.clone());
        // The position a scrollbar dragged to its end asks for.
        cell_list.set_offset_from_scrollbar(point(px(0.), -cell_list.max_offset_for_scrollbar().y));
        draw(notebook, height, cx);
        let last_cell = notebook.read_with(cx, |notebook, _| notebook.cell_order.len() - 1);
        let view = cell_list.viewport_bounds();
        let cell = cell_list.bounds_for_item(last_cell).unwrap();
        (cell.bottom() - view.top(), view.size.height)
    }

    fn set_scroll_beyond_last_line(value: ScrollBeyondLastLine, cx: &mut VisualTestContext) {
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.scroll_beyond_last_line = Some(value);
                });
            });
        });
    }

    #[gpui::test]
    async fn test_the_last_cell_scrolls_to_the_top(cx: &mut TestAppContext) {
        let sources = ["one", "two", "three", "four", "five", "six"];
        let (_, _, notebook, cx) = open_notebook(notebook_json(&sources, true), cx).await;

        // Again after a resize, which changes how much empty space there has to be.
        for height in [500., 900., 400.] {
            draw(&notebook, height, cx);
            let (cell_bottom, view_height) = scroll_to_end(&notebook, height, cx);
            assert!(cell_bottom > px(0.), "a part of the cell stays in view");
            assert!(
                cell_bottom < px(100.) && cell_bottom < view_height / 2.,
                "{cell_bottom:?} of {view_height:?}"
            );
        }

        set_scroll_beyond_last_line(ScrollBeyondLastLine::Off, cx);
        draw(&notebook, 400., cx);
        let (cell_bottom, view_height) = scroll_to_end(&notebook, 400., cx);
        assert_eq!(cell_bottom, view_height);
    }

    /// Moving to the last cell must not scroll the empty space into view with it.
    #[gpui::test]
    async fn test_revealing_the_last_cell_keeps_it_at_the_bottom(cx: &mut TestAppContext) {
        let sources = ["one", "two", "three", "four", "five", "six"];
        let (_, _, notebook, cx) = open_notebook(notebook_json(&sources, true), cx).await;
        draw(&notebook, 400., cx);

        notebook.update_in(cx, |notebook, window, cx| {
            notebook.selected_cell_index = 5;
            notebook.cell_list.scroll_to_reveal_item(5);
            // Adds a cell after it, which is still before the empty item.
            notebook.add_code_block(window, cx);
        });
        draw(&notebook, 400., cx);
        notebook.read_with(cx, |notebook, _| {
            assert_eq!(notebook.cell_order.len(), 7);
            assert_eq!(notebook.cell_list.item_count(), 8);
            let view = notebook.cell_list.viewport_bounds();
            let cell = notebook.cell_list.bounds_for_item(6).unwrap();
            assert!((cell.bottom() - view.bottom()).abs() < px(1.), "{cell:?}");
        });
    }
}
