//! The main window as cached views: a region draws again only when something it shows changed.

mod bodies;
mod frame;
mod keys;

use gpui::{
    AnyElement, AnyView, App, AppContext as _, Context, Entity, FocusHandle, IntoElement,
    ParentElement, Render, StyleRefinement, Styled, Subscription, Window, div,
};

use akort_ui_chat::coordinator::CoordinatorUiState;
use akort_ui_kit::repaint::Surfaces;
use akort_ui_session::session::{DesktopSession, SessionEvent};

use super::{ShellUiState, layout_for};
use crate::views::command_center::keys::CenterUi;
use crate::views::overlays::Covers;

pub(super) use bodies::{Center, Chat, Header, Overlays, Panel, Rail, RegionBody, Status};
pub(super) use frame::{Part, Reporters, Splitter, arrange};
use keys::OverlayKey;
pub(super) use keys::RootModel;

pub(super) type RailRegion = Region<Rail>;
pub(super) type HeaderRegion = Region<Header>;
pub(super) type ChatRegion = Region<Chat>;
pub(super) type PanelRegion = Region<Panel>;
pub(super) type StatusRegion = Region<Status>;
pub(super) type CenterRegion = Region<Center>;
pub(super) type OverlayRegion = Region<Overlays>;

/// Draws one part of the window; the window reuses its last frame until it notifies.
pub(super) struct Region<B: RegionBody> {
    session: Entity<DesktopSession>,
    body: B,
    key: B::Key,
    subscriptions: Vec<Subscription>,
}

impl<B: RegionBody> Region<B> {
    fn open(session: &Entity<DesktopSession>, body: B, cx: &mut App) -> Entity<Self> {
        cx.new(|cx| Self {
            key: body.key(session.read(cx), cx),
            body,
            subscriptions: vec![
                cx.observe(session, |region: &mut Self, _, cx| {
                    if region.renew_key(cx) || !B::KEY_COVERS_UI {
                        cx.notify();
                    }
                }),
                cx.subscribe(
                    session,
                    |region: &mut Self, _, SessionEvent::StoreChanged, cx| {
                        if region.renew_key(cx) {
                            cx.notify();
                        }
                    },
                ),
            ],
            session: session.clone(),
        })
    }

    /// Also repaints when `ui`, which `render` reads, notifies.
    fn reading<T: 'static>(entity: Entity<Self>, ui: &Entity<T>, cx: &mut App) -> Entity<Self> {
        entity.update(cx, |region, cx| {
            let observed = cx.observe(ui, |region, _, cx| {
                region.renew_key(cx);
                cx.notify();
            });
            region.subscriptions.push(observed);
        });
        entity
    }

    /// Returns whether the key changed. An equal one is replaced too, to let the old snapshot go.
    fn renew_key(&mut self, cx: &mut Context<Self>) -> bool {
        let key = self.body.key(self.session.read(cx), cx);
        std::mem::replace(&mut self.key, key) != self.key
    }
}

impl<B: RegionBody> Render for Region<B> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let body = &self.body;
        self.session
            .update(cx, |session, cx| body.prepare(session, cx));
        // Taken before the draw, so a change made by the draw itself still differs from it.
        self.renew_key(cx);
        let body = &self.body;
        let content = self.session.update(cx, |session, cx| {
            let layout = layout_for(
                session,
                f32::from(viewport.width),
                f32::from(viewport.height),
            );
            body.render(session, &layout, cx)
        });
        div().relative().size_full().child(content)
    }
}

/// The view state that regions share with the root.
pub(super) struct SharedUi<'a> {
    pub(super) shell: &'a Entity<ShellUiState>,
    pub(super) coordinator: &'a Entity<CoordinatorUiState>,
    pub(super) center: &'a Entity<CenterUi>,
    pub(super) covers: &'a Covers,
}

/// Every region of one main window.
pub(super) struct Regions {
    rail: Entity<RailRegion>,
    drawer: Entity<RailRegion>,
    header: Entity<HeaderRegion>,
    chat: Entity<ChatRegion>,
    panel: Entity<PanelRegion>,
    status: Entity<StatusRegion>,
    center: Entity<CenterRegion>,
    overlays: Entity<OverlayRegion>,
}

impl Regions {
    pub(super) fn open(
        session: &Entity<DesktopSession>,
        ui: &SharedUi<'_>,
        palette_focus: &FocusHandle,
        overlay_focus: &FocusHandle,
        window: &Window,
        cx: &mut App,
    ) -> Self {
        let SharedUi {
            shell: shell_ui,
            coordinator: coordinator_ui,
            center: center_ui,
            covers,
        } = *ui;
        let rail = |in_drawer, cx: &mut App| {
            let body = Rail::new(Some(shell_ui.clone()), in_drawer);
            Region::reading(Region::open(session, body, cx), shell_ui, cx)
        };
        let header = Header::new(Some(shell_ui.clone()));
        let chat = Chat {
            coordinator_ui: Some(coordinator_ui.clone()),
        };
        let overlays = Overlays {
            shell_ui: Some(shell_ui.clone()),
            window_id: Some(window.window_handle().window_id()),
            palette_focus: Some(palette_focus.clone()),
            overlay_focus: Some(overlay_focus.clone()),
            covers: covers.clone(),
        };
        Self {
            rail: rail(false, cx),
            drawer: rail(true, cx),
            header: Region::open(session, header, cx),
            chat: Region::reading(Region::open(session, chat, cx), coordinator_ui, cx),
            panel: Region::open(session, Panel, cx),
            status: Region::open(session, Status::default(), cx),
            center: {
                let body = Center::new(center_ui.clone());
                Region::reading(Region::open(session, body, cx), center_ui, cx)
            },
            overlays: Region::reading(Region::open(session, overlays, cx), shell_ui, cx),
        }
    }

    pub(super) fn surfaces(&self) -> Surfaces {
        Surfaces {
            panel: self.panel.entity_id(),
            chat: self.chat.entity_id(),
        }
    }

    pub(super) fn element(&self, part: Part) -> AnyElement {
        let view = match part {
            Part::Rail => AnyView::from(self.rail.clone()),
            Part::Drawer => AnyView::from(self.drawer.clone()),
            Part::Header => AnyView::from(self.header.clone()),
            Part::Chat => AnyView::from(self.chat.clone()),
            Part::Panel => AnyView::from(self.panel.clone()),
            Part::Status => AnyView::from(self.status.clone()),
            Part::Center => AnyView::from(self.center.clone()),
            Part::Overlays => AnyView::from(self.overlays.clone()),
        };
        view.cached(StyleRefinement::default().size_full())
            .into_any_element()
    }

    /// Repaints the regions that show how long ago, or how soon, something is.
    pub(super) fn refresh_ages(&self, cx: &mut App) {
        cx.notify(self.panel.entity_id());
        if self.center.read(cx).key.is_some() {
            cx.notify(self.center.entity_id());
        }
        if self.overlays.read(cx).key != OverlayKey::Closed {
            cx.notify(self.overlays.entity_id());
        }
    }
}

#[cfg(test)]
mod tests;
