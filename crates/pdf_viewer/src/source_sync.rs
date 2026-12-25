//! The viewer's half of jumping between a PDF and the source it was compiled
//! from: showing a place it is told about, and reporting a Cmd-click (Ctrl-click
//! on Linux and Windows).
//!
//! The viewer knows nothing about LaTeX. `typeset_preview` turns source lines
//! into page areas and clicks into source lines, using the SyncTeX file TeX
//! writes beside the PDF.

use std::path::Path;
use std::time::Duration;

use gpui::{AnyElement, App, Context, MouseUpEvent, Pixels, Point, Task, Window, div, px};
use ui::prelude::*;

use super::{PdfViewEvent, PdfViewer};

/// How long the place jumped to stays highlighted.
const HIGHLIGHT_DURATION: Duration = Duration::from_millis(1500);
/// How far the pointer may slip during a Cmd-click before it counts as a drag.
const CLICK_TOLERANCE_PX: f32 = 4.0;

/// Part of a page, in PDF points from the page's top-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageArea {
    /// Counted from 0.
    pub page_index: usize,
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

#[derive(Default)]
pub(crate) struct SourceSync {
    /// Asked for but not scrolled to yet, because its page is not laid out.
    pending: Option<PageArea>,
    highlight: Option<PageArea>,
    highlight_task: Option<Task<()>>,
    /// Where a Cmd-click went down, until the button comes back up.
    pressed_at: Option<Point<Pixels>>,
}

impl PdfViewer {
    /// Where the document lives. On a remote project, a path on the host.
    pub fn pdf_path<'a>(&self, cx: &'a App) -> &'a Path {
        self.pdf_item.read(cx).abs_path()
    }

    /// Scrolls to `area` and highlights it briefly. Safe to call on a viewer
    /// that was only just opened: it waits for the document to load.
    pub fn show_area(&mut self, area: PageArea, cx: &mut Context<Self>) {
        self.source_sync.pending = Some(area);
        cx.notify();
    }

    /// Called at the start of every frame. Scrolling is limited to the height
    /// of the last frame's layout, so a page that has never been laid out has
    /// to be drawn once before it can be scrolled to.
    pub(crate) fn scroll_to_pending_area(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(area) = self.source_sync.pending else {
            return;
        };
        // Either still loading, or a page only the next compile will add.
        // Loading a document draws a new frame, which looks again.
        if area.page_index >= self.page_count() {
            return;
        }
        if !self.page_bounds.borrow().contains_key(&area.page_index) {
            window.request_animation_frame();
            return;
        }
        // Deferred because this runs while the frame is being drawn.
        cx.defer_in(window, |this, _, cx| {
            let Some(area) = this.source_sync.pending.take() else {
                return;
            };
            this.reveal_page_area(area, cx);
            this.source_sync.highlight = Some(area);
            this.source_sync.highlight_task = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(HIGHLIGHT_DURATION).await;
                this.update(cx, |this, cx| {
                    this.source_sync.highlight = None;
                    cx.notify();
                })
                .ok();
            }));
        });
    }

    /// The highlight points into the document being replaced.
    pub(crate) fn clear_source_highlight(&mut self) {
        self.source_sync.highlight = None;
        self.source_sync.highlight_task = None;
    }

    pub(crate) fn source_highlight_for_page(
        &self,
        page_index: usize,
        scale: f32,
        cx: &App,
    ) -> Option<AnyElement> {
        let area = self
            .source_sync
            .highlight
            .filter(|area| area.page_index == page_index)?;
        Some(
            div()
                .debug_selector(|| "pdf-source-highlight".into())
                .absolute()
                .left(px(area.left * scale))
                .top(px(area.top * scale))
                .w(px((area.right - area.left) * scale))
                .h(px((area.bottom - area.top) * scale))
                .bg(cx.theme().colors().search_active_match_background)
                .into_any_element(),
        )
    }

    pub(crate) fn press_for_source(&mut self, position: Point<Pixels>, secondary: bool) {
        // Links keep working under Cmd-click, so they win.
        self.source_sync.pressed_at =
            (secondary && self.link_at(position).is_none()).then_some(position);
    }

    pub(crate) fn release_for_source(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        let Some(pressed_at) = self.source_sync.pressed_at.take() else {
            return;
        };
        let moved = event.position - pressed_at;
        if f32::from(moved.x).hypot(f32::from(moved.y)) > CLICK_TOLERANCE_PX {
            return;
        }
        if let Some((page_index, x, y)) = self.point_to_page_point(pressed_at) {
            cx.emit(PdfViewEvent::SourceRequested { page_index, x, y });
        }
    }
}
