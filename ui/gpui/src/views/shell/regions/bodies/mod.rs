//! The parts of the main window: what each draws and the key it compares on a store change.

mod center;
mod header;
mod hosts;
mod rail;
mod status;

use gpui::{AnyElement, App, Context};

use akort_ui_kit::layout::LayoutRects;
use akort_ui_session::session::DesktopSession;

pub(crate) use center::Center;
pub(crate) use header::Header;
pub(crate) use hosts::{Chat, Overlays, Panel};
pub(crate) use rail::Rail;
pub(crate) use status::Status;

/// One part of the main window. A key must cover every store input of `render`.
pub(crate) trait RegionBody: 'static {
    type Key: PartialEq + 'static;

    /// True promises that the key also covers every UI field and gpui global `render` draws, so an equal key skips a session notify.
    const KEY_COVERS_UI: bool = false;

    fn key(&self, session: &DesktopSession, cx: &App) -> Self::Key;

    /// Starts what the next `render` needs, such as an icon load, before the key records it.
    fn prepare(&self, _: &DesktopSession, _: &mut Context<DesktopSession>) {}

    fn render(
        &self,
        session: &DesktopSession,
        layout: &LayoutRects,
        cx: &mut Context<DesktopSession>,
    ) -> AnyElement;
}
