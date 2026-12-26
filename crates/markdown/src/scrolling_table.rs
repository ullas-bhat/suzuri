//! SUZURI: a box around a table that scrolls both ways, for dataframes in notebooks.

use std::{cell::Cell, rc::Rc, sync::Arc};

use gpui::{App, Div, Hsla, Pixels, ScrollHandle, Stateful, Window, div, prelude::*};
use theme::Theme;
use ui::{ScrollAxes, Scrollbars, WithScrollbar as _};

/// Gives the columns of a table the width of their content, rather than shrinking them to
/// fit, and scrolls a table that is larger than its box.
#[derive(Clone, Copy)]
pub struct TableViewport {
    /// Longer text wraps.
    pub max_column_width: Pixels,
    pub max_height: Pixels,
}

/// The lines between the cells. Some themes, such as Mac Dark Pro, have a border color that
/// can't be told from the background, so this comes from the text instead.
pub(crate) fn line_color(theme: &Theme) -> Hsla {
    theme.colors().text.opacity(0.25)
}

/// The same theme with scrollbars that can be seen over the rows, for the same reason.
fn with_visible_scrollbars(theme: &Theme) -> Arc<Theme> {
    let mut theme = theme.clone();
    let text = theme.colors().text;
    let colors = &mut theme.styles.colors;
    colors.scrollbar_thumb_background = text.opacity(0.35);
    colors.scrollbar_thumb_hover_background = text.opacity(0.5);
    colors.scrollbar_thumb_active_background = text.opacity(0.6);
    Arc::new(theme)
}

/// The box itself, which stays in place and holds the scrollbars. They would move away
/// with the table if they were in the part that scrolls.
pub(crate) fn frame(id: usize) -> Stateful<Div> {
    div()
        .id(("table-frame", id))
        .debug_selector(|| "markdown_table_viewport".into())
        .relative()
        .w_full()
        .mb_2()
}

/// Adds the scrollbars to the frame. This has to come after the table is in it, or the
/// shaded rows are drawn over them.
pub(crate) fn with_scrollbars(
    frame: Stateful<Div>,
    id: usize,
    scroll_handle: &ScrollHandle,
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) -> Stateful<Div> {
    frame.custom_scrollbars(
        Scrollbars::new(ScrollAxes::Both)
            .id(("markdown-table-scrollbar", id))
            .tracked_scroll_handle(scroll_handle)
            .theme(with_visible_scrollbars(theme))
            .notify_content(),
        window,
        cx,
    )
}

/// The part inside the frame that scrolls.
pub(crate) fn scroller(
    id: usize,
    scroll_handle: &ScrollHandle,
    viewport: TableViewport,
) -> Stateful<Div> {
    let previous_offset = Rc::new(Cell::new(scroll_handle.offset()));
    div()
        .id(("table", id))
        .flex()
        .items_start()
        .w_full()
        .max_h(viewport.max_height)
        // Room for the horizontal scrollbar below the last row.
        .pb_3()
        .overflow_scroll()
        .restrict_scroll_to_axis()
        .track_scroll(scroll_handle)
        .on_scroll({
            let scroll_handle = scroll_handle.clone();
            move |_, _, cx| {
                // GPUI has already moved the table, and would go on to scroll what it is in
                // too. That should only happen once the table is at an end, where the event
                // moves nothing here.
                let offset = scroll_handle.offset();
                if previous_offset.replace(offset) != offset {
                    cx.stop_propagation();
                }
            }
        })
}
