//! The parts of the main window: what each draws and the key it compares on a store change.

mod header;
mod hosts;
mod rail;
mod status;

use gpui::{AnyElement, App, Context};

use crate::layout::LayoutRects;
use crate::session::DesktopSession;

pub(crate) use header::Header;
pub(crate) use hosts::{Chat, Overlays, Panel};
pub(crate) use rail::Rail;
pub(crate) use status::Status;

/// One part of the main window. A key must cover every store input of `render`; UI inputs notify.
pub(crate) trait RegionBody: 'static {
    type Key: PartialEq + 'static;

    fn key(&self, session: &DesktopSession, cx: &App) -> Self::Key;

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement;
}
