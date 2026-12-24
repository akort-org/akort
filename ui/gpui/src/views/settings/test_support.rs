//! A window over the shadow host whose RPCs only advance when a test drives them.

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{
    AkortClient, AkortStore, BackendMode, DeviceScope, ShadowControls, StoreSnapshot, connect,
};
use gpui::{
    AppContext as _, Context, Entity, IntoElement, Modifiers, ParentElement, Render, Styled,
    Subscription, TestAppContext, VisualTestContext, Window, div, px, size,
};

use super::page::{render_settings_page, render_usage_page};
use crate::layout::{Rect, compute_layout_full};
use crate::session::{DesktopSession, ManagementView, SessionEvent, bootstrap_store};
use crate::surface::placed;

/// The page of the main window, at its place there; the shell around it is left out.
struct SettingsHost {
    session: Entity<DesktopSession>,
    _follows_session: [Subscription; 2],
}

impl SettingsHost {
    fn new(session: Entity<DesktopSession>, cx: &mut Context<Self>) -> Self {
        let follows_session = [
            cx.observe(&session, |_, _, cx| cx.notify()),
            cx.subscribe(&session, |_, _, SessionEvent::StoreChanged, cx| cx.notify()),
        ];
        session.update(cx, |session, cx| {
            if !session.projects_loaded {
                session.refresh_projects(cx);
            }
        });
        Self {
            session,
            _follows_session: follows_session,
        }
    }
}

impl Render for SettingsHost {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        self.session.update(cx, |session, cx| {
            let layout = compute_layout_full(
                f32::from(viewport.width),
                f32::from(viewport.height),
                session.sidebar_collapsed,
                session.full_page_open(),
                session.panel_collapsed,
                session.portrait_fraction,
            );
            // Any other page is not drawn, so a test that opened none finds no selector.
            let page = match session.active_management {
                Some(ManagementView::Usage) => render_usage_page(session, &layout, cx),
                None if session.settings_open => render_settings_page(session, &layout, cx),
                _ => return div(),
            };
            let detail = layout.management_detail.expect("the page is open");
            let left = layout.management_list.map_or(detail.x, |list| list.x);
            let area = Rect::new(left, detail.y, detail.right() - left, detail.h);
            div().relative().size_full().child(placed(area).child(page))
        })
    }
}

pub(in crate::views) struct Harness {
    pub(in crate::views) rt: Arc<tokio::runtime::Runtime>,
    pub(in crate::views) store: AkortStore,
    pub(in crate::views) controls: ShadowControls,
    pub(in crate::views) session: Entity<DesktopSession>,
    pub(in crate::views) vcx: VisualTestContext,
    client: Arc<dyn AkortClient>,
}

fn scope(environment_id: &str) -> DeviceScope {
    DeviceScope {
        environment_id: environment_id.to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

impl Harness {
    /// `live` opens the session as a real user's, without the shadow-only controls.
    pub(in crate::views) fn open(cx: &mut TestAppContext, live: bool) -> Self {
        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("tokio runtime"),
        );
        let (client, store, controls, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let store = AkortStore::new(connected.client.clone(), scope(ENV_LOCAL));
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            let controls = connected.shadow.expect("shadow controls");
            (connected.client, store, controls, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(
                rt.clone(),
                store.clone(),
                (!live).then(|| controls.clone()),
                "Test",
                mission_id,
                false,
                cx,
            )
        });
        let (_host, vcx) = cx.add_window_view(|_, cx| SettingsHost::new(session.clone(), cx));
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1512.0), px(2400.0)));
        vcx.run_until_parked();
        Self {
            rt,
            store,
            controls,
            session,
            vcx,
            client,
        }
    }

    /// Lets every RPC started so far finish and its result reach the session.
    pub(in crate::views) fn drive(&mut self) {
        for _ in 0..4 {
            self.rt.block_on(async {
                for _ in 0..50 {
                    tokio::task::yield_now().await;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            });
            self.vcx.run_until_parked();
        }
    }

    pub(in crate::views) fn shows(&mut self, selector: &'static str) -> bool {
        self.vcx.debug_bounds(selector).is_some()
    }

    pub(in crate::views) fn click(&mut self, selector: &'static str) {
        let bounds = self
            .vcx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is on screen"));
        self.vcx
            .simulate_click(bounds.center(), Modifiers::default());
        self.vcx.run_until_parked();
    }

    pub(in crate::views) fn edit_snapshot(&mut self, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.session.update(&mut self.vcx, |s, cx| {
            edit(Arc::make_mut(&mut s.snapshot));
            cx.notify();
        });
        self.vcx.run_until_parked();
    }

    /// Points the session at an environment the host does not serve, so its RPCs fail.
    pub(in crate::views) fn break_host(&mut self) {
        let store = AkortStore::new(self.client.clone(), scope("env-not-served"));
        self.session.update(&mut self.vcx, |s, _| s.store = store);
    }

    pub(in crate::views) fn restore_host(&mut self) {
        let store = self.store.clone();
        self.session.update(&mut self.vcx, |s, _| s.store = store);
    }

    pub(in crate::views) fn sent(&self, method: &str) -> u64 {
        self.controls.dispatch_count(method)
    }
}
