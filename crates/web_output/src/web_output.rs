//! Interactive notebook outputs: Plotly figures, and HTML or JavaScript that needs a
//! browser to run.
//!
//! Each output is a page in a web view of its own, which GPUI composites into the
//! notebook as a [`gpui::NativeView`], so it scrolls, clips and is covered by menus
//! like any other element. That works on macOS only, see [`is_supported`].

#[cfg_attr(target_os = "macos", path = "live_view_macos.rs")]
#[cfg_attr(not(target_os = "macos"), path = "live_view_unsupported.rs")]
mod live_view;
mod page;

pub use page::needs_web_view;

use anyhow::Context as _;
use base64::Engine as _;
use futures::{StreamExt as _, channel::mpsc};
use gpui::{
    AnyWindowHandle, App, Bounds, Context, Entity, Global, Pixels, PlatformInput, Point,
    ScrollDelta, ScrollEvent, SharedString, Task, WeakEntity, Window, canvas, point, px,
};
use live_view::LiveView;
use page::{Colors, Page};
use serde::Deserialize;
use std::{path::PathBuf, time::Instant};
use ui::prelude::*;
use util::ResultExt as _;

/// The height of an output until its page reports one.
const INITIAL_HEIGHT: Pixels = px(400.);
/// A taller page scrolls within its output.
const MAX_HEIGHT: Pixels = px(8000.);
/// Every web view is a process. Past this many, the one that has been out of sight
/// longest is closed, and loads its page again when it is scrolled back to.
const MAX_LIVE_VIEWS: usize = 12;
/// How often a page whose process ended is loaded again.
const MAX_RELOADS: usize = 2;

/// Whether this platform can show web views inside a window.
pub fn is_supported() -> bool {
    cfg!(target_os = "macos")
}

pub enum Source {
    Html(String),
    Javascript(String),
    /// A figure as Plotly's JSON, with `data`, `layout`, `config` and `frames`.
    Plotly(serde_json::Value),
}

/// What an output can use from the notebook it is in.
#[derive(Clone, Debug, PartialEq)]
pub struct OutputContext {
    /// The directory that relative addresses in the output refer to.
    pub directory: Option<PathBuf>,
    /// The Python interpreter the notebook runs on.
    pub python: Option<PathBuf>,
    /// Whether scripts run without asking. A notebook's saved outputs run code as
    /// soon as they are shown, whoever wrote it.
    pub trusted: bool,
}

impl Default for OutputContext {
    fn default() -> Self {
        Self {
            directory: None,
            python: None,
            trusted: true,
        }
    }
}

/// What a page tells its output.
#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PageEvent {
    Height {
        height: f32,
    },
    /// A scroll the page had no use for, in the directions of a DOM wheel event.
    Scroll {
        x: f32,
        y: f32,
    },
    /// A file to save, in base64.
    Save {
        name: String,
        data: String,
    },
    #[serde(skip)]
    OpenUrl(String),
    #[serde(skip)]
    ProcessEnded,
}

pub struct WebOutput {
    source: Source,
    context: OutputContext,
    /// The user asked to run this output in a notebook that isn't trusted.
    allowed: bool,
    height: Pixels,
    /// The part of the output that was last on screen, in the window's coordinates.
    visible_bounds: Bounds<Pixels>,
    last_visible: Instant,
    live: Option<Live>,
    reloads: usize,
    error: Option<SharedString>,
}

struct Live {
    view: LiveView,
    window: AnyWindowHandle,
    colors: Colors,
    _events: Task<()>,
}

#[derive(Default)]
struct LiveOutputs(Vec<WeakEntity<WebOutput>>);

impl Global for LiveOutputs {}

impl WebOutput {
    pub fn new(source: Source) -> Self {
        Self {
            source,
            context: OutputContext::default(),
            allowed: false,
            height: INITIAL_HEIGHT,
            visible_bounds: Bounds::default(),
            last_visible: Instant::now(),
            live: None,
            reloads: 0,
            error: None,
        }
    }

    pub fn set_context(&mut self, context: OutputContext, cx: &mut Context<Self>) {
        if self.context != context {
            self.context = context;
            cx.notify();
        }
    }

    fn may_run(&self) -> bool {
        self.context.trusted || self.allowed
    }

    fn became_visible(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.last_visible = Instant::now();
        if self.is_live_in(window) || self.error.is_some() || !live_view::can_create() {
            return;
        }
        // The web view is made outside of the frame being drawn, which it changes.
        cx.defer_in(window, |this, window, cx| {
            if !this.is_live_in(window) && this.may_run() {
                this.start(window, cx);
            }
        });
    }

    fn is_live_in(&self, window: &Window) -> bool {
        self.live
            .as_ref()
            .is_some_and(|live| live.window == window.window_handle())
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.live = None;
        let colors = colors(cx);
        let page = Page::new(&self.source, &self.context, colors);
        let (sender, events) = mpsc::unbounded();
        let view = match LiveView::new(page, sender, window, cx) {
            Ok(view) => view,
            Err(error) => {
                log::error!("failed to show a notebook output: {error:#}");
                self.error = Some("This output could not be shown.".into());
                cx.notify();
                return;
            }
        };
        view.set_background(colors.background, cx);
        self.live = Some(Live {
            view,
            window: window.window_handle(),
            colors,
            _events: Self::handle_events(events, window, cx),
        });
        close_least_recently_visible(cx.weak_entity(), cx);
        cx.notify();
    }

    fn handle_events(
        mut events: mpsc::UnboundedReceiver<PageEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events.next().await {
                let handled = match event {
                    PageEvent::Height { height } => this.update(cx, |this, cx| {
                        let height = px(height).clamp(px(0.), MAX_HEIGHT);
                        if this.height != height {
                            this.height = height;
                            cx.notify();
                        }
                    }),
                    // Whatever scrolls in response may be an entity that is above
                    // this one, so it can't be updated from within an update.
                    PageEvent::Scroll { x, y } => cx.update(|window, cx| {
                        if let Some(this) = this.upgrade() {
                            let visible_bounds = this.read(cx).visible_bounds;
                            scroll(visible_bounds, point(px(-x), px(-y)), window, cx);
                        }
                    }),
                    PageEvent::Save { name, data } => {
                        this.update(cx, |this, cx| this.save(name, data, cx))
                    }
                    PageEvent::OpenUrl(url) => cx.update(|_, cx| cx.open_url(&url)),
                    PageEvent::ProcessEnded => {
                        // Ends this task along with the rest of the live view.
                        this.update(cx, |this, cx| {
                            this.reloads += 1;
                            if this.reloads > MAX_RELOADS {
                                this.error = Some("This output stopped working.".into());
                            }
                            this.live = None;
                            cx.notify();
                        })
                    }
                };
                if handled.is_err() {
                    break;
                }
            }
        })
    }

    fn save(&self, name: String, data: String, cx: &mut Context<Self>) {
        let directory = self
            .context
            .directory
            .clone()
            .unwrap_or_else(|| util::paths::home_dir().clone());
        // The name is the page's, and only suggests a file in that directory.
        let name = name.replace(['/', '\\', ':'], "-");
        let name = if name.is_empty() { "output" } else { &name };
        let path = cx.prompt_for_new_path(&directory, Some(name));
        cx.background_spawn(async move {
            let Some(path) = path.await?? else {
                return anyhow::Ok(());
            };
            let contents = base64::engine::general_purpose::STANDARD.decode(data)?;
            std::fs::write(&path, contents).with_context(|| format!("saving {path:?}"))
        })
        .detach_and_log_err(cx);
    }
}

/// Scrolls whatever the output is in, such as the notebook.
fn scroll(visible_bounds: Bounds<Pixels>, delta: Point<Pixels>, window: &mut Window, cx: &mut App) {
    let position = scroll_position(visible_bounds, window.mouse_position());
    window.dispatch_event(
        PlatformInput::Scroll(ScrollEvent {
            position,
            delta: ScrollDelta::Pixels(delta),
            ..Default::default()
        }),
        cx,
    );
}

/// Where to send a scroll that the page handed back.
///
/// GPUI lets nothing behind a [`gpui::NativeView`] receive a scroll over it, not even
/// one sent by us, so this is just outside the output's left edge. That is the cell's
/// gutter in a notebook, and the editor's gutter below code run with the REPL.
fn scroll_position(visible_bounds: Bounds<Pixels>, pointer: Point<Pixels>) -> Point<Pixels> {
    let last_row = (visible_bounds.bottom() - px(1.)).max(visible_bounds.top());
    point(
        visible_bounds.left() - px(1.),
        pointer.y.clamp(visible_bounds.top(), last_row),
    )
}

fn colors(cx: &App) -> Colors {
    let theme = cx.theme();
    Colors {
        background: theme.colors().editor_background.alpha(1.),
        text: theme.colors().text,
        is_light: theme.appearance.is_light(),
    }
}

fn close_least_recently_visible(started: WeakEntity<WebOutput>, cx: &mut Context<WebOutput>) {
    // Other outputs can't be updated while this one is.
    cx.defer(move |cx| {
        let mut outputs = std::mem::take(&mut cx.default_global::<LiveOutputs>().0);
        outputs.retain(|output| {
            *output != started
                && output
                    .upgrade()
                    .is_some_and(|output| output.read(cx).live.is_some())
        });
        outputs.push(started);
        while outputs.len() > MAX_LIVE_VIEWS {
            let oldest = outputs
                .iter()
                .enumerate()
                .filter_map(|(index, output)| {
                    Some((output.upgrade()?.read(cx).last_visible, index))
                })
                .min();
            let Some((_, index)) = oldest else {
                break;
            };
            outputs
                .remove(index)
                .update(cx, |output, _| output.live = None)
                .log_err();
        }
        cx.default_global::<LiveOutputs>().0 = outputs;
    });
}

impl Render for WebOutput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.may_run() {
            return h_flex()
                .gap_2()
                .child(
                    Label::new("This output runs code, and this project is not trusted.")
                        .color(Color::Muted),
                )
                .child(
                    Button::new("run-output", "Show Output").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.allowed = true;
                            cx.notify();
                        },
                    )),
                )
                .into_any_element();
        }
        if let Some(error) = &self.error {
            return Label::new(error.clone())
                .color(Color::Muted)
                .into_any_element();
        }

        let colors = colors(cx);
        if let Some(live) = &mut self.live
            && live.colors != colors
        {
            live.colors = colors;
            live.view.set_colors(colors);
            live.view.set_background(colors.background, cx);
        }

        let this: Entity<Self> = cx.entity();
        let native_view = self
            .live
            .as_ref()
            .filter(|_| self.is_live_in(window))
            .map(|live| live.view.element());
        div()
            .relative()
            .w_full()
            .h(self.height)
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let visible = bounds.intersect(&window.content_mask().bounds);
                        this.update(cx, |this, cx| {
                            if !visible.is_empty() {
                                this.visible_bounds = visible;
                                this.became_visible(window, cx);
                            }
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .children(native_view)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::size;

    #[test]
    fn a_scroll_is_handed_back_outside_the_output() {
        let visible = Bounds::new(point(px(50.), px(100.)), size(px(400.), px(300.)));
        for (pointer_y, y) in [(20., 100.), (250., 250.), (900., 399.)] {
            let position = scroll_position(visible, point(px(200.), px(pointer_y)));
            assert_eq!(position, point(px(49.), px(y)));
            assert!(!visible.contains(&position));
        }
    }

    #[test]
    fn page_messages_parse() -> anyhow::Result<()> {
        assert_eq!(
            serde_json::from_str::<PageEvent>(r#"{"type":"height","height":12.5}"#)?,
            PageEvent::Height { height: 12.5 }
        );
        assert_eq!(
            serde_json::from_str::<PageEvent>(r#"{"type":"scroll","x":0,"y":-3}"#)?,
            PageEvent::Scroll { x: 0., y: -3. }
        );
        Ok(())
    }
}
