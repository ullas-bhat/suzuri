//! SUZURI: gives a long output a maximum height, and scrolls it inside that height.

use std::{cell::Cell, rc::Rc};

use collections::HashMap;
use gpui::{
    AnyElement, App, ElementId, Entity, EntityId, Pixels, ScrollHandle, Window, canvas, px,
};
use settings::Settings as _;
use terminal::{Terminal, TerminalBounds, terminal_settings::TerminalSettings};
use terminal_view::terminal_element::TerminalElement;
use ui::{WithScrollbar as _, prelude::*};

use crate::{
    outputs::{Output, plain},
    repl_settings::ReplSettings,
};

/// How far an output is scrolled.
#[derive(Clone, Default)]
pub struct OutputScroll {
    handle: ScrollHandle,
    /// The position before the scroll event being handled, to tell whether it moved.
    previous_offset: Rc<Cell<Pixels>>,
}

impl OutputScroll {
    #[cfg(test)]
    pub fn offset(&self) -> gpui::Point<Pixels> {
        self.handle.offset()
    }

    /// Wraps an output so that it scrolls once it is taller than `repl.max_lines`, which
    /// is the most a text output showed before it could scroll. Shorter ones look the same.
    ///
    /// `follow_end` starts at the end, and stays there as output arrives until the user
    /// scrolls away.
    pub fn wrap(
        &self,
        id: impl Into<ElementId>,
        follow_end: bool,
        content: impl IntoElement,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let max_height = window.line_height() * ReplSettings::get_global(cx).max_lines as f32;
        let offset = self.handle.offset().y;
        if follow_end && offset <= px(1.) - self.handle.max_offset().y {
            self.handle.scroll_to_bottom();
        }
        self.previous_offset.set(offset);

        let scroller = div()
            .id(id)
            .debug_selector(|| "output_scroll".into())
            .w_full()
            .max_h(max_height)
            .overflow_y_scroll()
            // Otherwise a sideways scroll would move the output up or down.
            .restrict_scroll_to_axis()
            .track_scroll(&self.handle)
            .on_scroll({
                let scroll = self.clone();
                move |_, _, cx| {
                    // GPUI has already moved this output, and would go on to scroll the
                    // notebook too. That should only happen once the output is at an end,
                    // where the event moves nothing here.
                    let offset = scroll.handle.offset().y;
                    if scroll.previous_offset.replace(offset) != offset {
                        cx.stop_propagation();
                    }
                }
            })
            .child(content);
        // The scrollbar would move away with the output if it were in the part that scrolls.
        div()
            .relative()
            .w_full()
            .child(scroller)
            .vertical_scrollbar_for(&self.handle, window, cx)
            .into_any_element()
    }
}

/// The scroll positions of a cell's outputs. They are kept with the cell because the
/// notebook forgets the state of elements that are scrolled out of view.
#[derive(Default)]
pub struct OutputScrolls(HashMap<EntityId, OutputScroll>);

impl OutputScrolls {
    pub fn render_output(
        &mut self,
        output: &Output,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let id = match output {
            // Text scrolls by itself, which keeps an error's name in view above its
            // traceback.
            Output::Plain { content, .. } | Output::Stream { content } => {
                content.update(cx, |content, _| content.scroll_when_long());
                return output.content(window, cx);
            }
            Output::ErrorOutput(error) => {
                error
                    .traceback
                    .update(cx, |traceback, _| traceback.scroll_when_long());
                return output.content(window, cx);
            }
            Output::Table { content, .. } => content.entity_id(),
            Output::Markdown { .. } if output.is_dataframe(cx) => {
                return output.content(window, cx);
            }
            Output::Markdown { content, .. } => content.entity_id(),
            Output::Json { content, .. } => content.entity_id(),
            // Pictures are best seen whole, and a web page scrolls its own parts.
            Output::Image { .. }
            | Output::Web { .. }
            | Output::Message(_)
            | Output::ClearOutputWaitMarker => return output.content(window, cx),
        };
        let content = output.content(window, cx)?;
        let scroll = self.0.entry(id).or_default().clone();
        Some(scroll.wrap(("output-scroll-box", id), false, content, window, cx))
    }

    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Draws all the lines a terminal has kept. `TerminalOutput` itself draws the last
/// `repl.max_lines` of them, which is what the terminal has on its screen.
///
/// Only the lines in view are laid out, since there can be ten thousand.
pub fn all_lines(
    terminal: Entity<Terminal>,
    history_lines: usize,
    screen_lines: usize,
    cell_width: Pixels,
    line_height: Pixels,
    window: &mut Window,
    cx: &App,
) -> AnyElement {
    let text_style = plain::text_style(window, cx);
    let line_count = history_lines + screen_lines;

    canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| {
            let visible = window.content_mask().bounds.intersect(&bounds);
            if visible.size.height <= px(0.) {
                return;
            }
            let first = ((visible.top() - bounds.top()) / line_height).floor() as usize;
            let last = ((visible.bottom() - bounds.top()) / line_height).ceil() as usize;
            let last = last.min(line_count);

            // The terminal numbers its lines from the top of the screen, so the ones that
            // have scrolled off it are negative.
            let history_lines = history_lines as i32;
            let (first, last) = (first as i32, last as i32);
            let minimum_contrast = TerminalSettings::get_global(cx).minimum_contrast;
            let (rects, text_runs, block_elements) =
                terminal
                    .read(cx)
                    .with_cells_from_line(first - history_lines, |cells| {
                        TerminalElement::layout_grid(
                            cells.take_while(|cell| cell.point.line < last - history_lines),
                            first,
                            &text_style,
                            None,
                            minimum_contrast,
                            cx,
                        )
                    });

            let dimensions = TerminalBounds {
                cell_width,
                line_height,
                bounds,
            };
            for rect in rects {
                rect.paint(bounds.origin, &dimensions, window);
            }
            for text_run in text_runs {
                text_run.paint(bounds.origin, &dimensions, window, cx);
            }
            for block_element in block_elements {
                block_element.paint(bounds.origin, &dimensions, window);
            }
        },
    )
    .h(line_height * line_count as f32)
    .into_any_element()
}
