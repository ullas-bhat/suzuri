use crate::{
    PageEvent,
    page::{Colors, Page},
};
use anyhow::{Result, bail};
use futures::channel::mpsc::UnboundedSender;
use gpui::{App, Empty, Hsla, IntoElement, Window};

pub struct LiveView;

pub fn can_create() -> bool {
    false
}

impl LiveView {
    pub fn new(
        _: Page,
        _: UnboundedSender<PageEvent>,
        _: &mut Window,
        _: &mut App,
    ) -> Result<Self> {
        bail!("this platform cannot show web views in a window")
    }

    pub fn element(&self) -> impl IntoElement {
        Empty
    }

    pub fn set_colors(&self, _: Colors) {}

    pub fn set_background(&self, _: Hsla, _: &mut App) {}
}
