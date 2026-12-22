#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, connect, v1};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, ManagementView, bootstrap_store};
use akort_gpui::views::home::composer_input;
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px, size};

pub const HOME: Option<ManagementView> = Some(ManagementView::Home);

pub fn open_home(
    cx: &mut TestAppContext,
    seeded: bool,
    prepare: impl FnOnce(&mut DesktopSession),
) -> (Entity<DesktopSession>, VisualTestContext) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: if seeded { ENV_LOCAL } else { "env-home-test" }.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::with_storage(
            connected.client.clone(),
            scope,
            Arc::new(MemoryDeviceStorage::new()),
        );
        let mission_id = if seeded {
            bootstrap_store(&store).await.expect("bootstraps")
        } else {
            String::new()
        };
        (store, connected.shadow, mission_id)
    });
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        let mut s = DesktopSession::new(rt.clone(), store, shadow, "Shadow", mission_id, false, cx);
        s.projects_loaded = true;
        prepare(&mut s);
        s
    });
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let mut vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(1600.0)));
    session.update(&mut vcx, |s, cx| {
        s.open_management(HOME, cx);
    });
    vcx.run_until_parked();
    (session, vcx)
}

pub fn click(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is on screen"));
    vcx.simulate_click(bounds.center(), Modifiers::default());
    vcx.run_until_parked();
}

pub fn leak(selector: String) -> &'static str {
    Box::leak(selector.into_boxed_str())
}

pub fn settle(
    session: &Entity<DesktopSession>,
    vcx: &mut VisualTestContext,
    done: impl Fn(&DesktopSession) -> bool,
) {
    let rt = session.read_with(vcx, |s, _| s.rt.clone());
    for _ in 0..500 {
        rt.block_on(async { tokio::time::sleep(Duration::from_millis(2)).await });
        vcx.run_until_parked();
        if session.read_with(vcx, |s, _| done(s)) {
            return;
        }
    }
    panic!("session did not settle within one second");
}

pub fn draft(vcx: &mut VisualTestContext) -> String {
    vcx.update(|_, cx| composer_input(cx).read(cx).text().to_owned())
}

pub fn project(id: &str, name: &str) -> v1::Project {
    v1::Project {
        r#ref: Some(v1::Ref {
            kind: "projects".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: "env-home-test".to_owned(),
        }),
        name: name.to_owned(),
        ..Default::default()
    }
}

pub fn composer_focused(vcx: &mut VisualTestContext) -> bool {
    vcx.update(|window, cx| composer_input(cx).read(cx).is_focused(window))
}

/// A project the backend does not know, so every launch into it is rejected.
pub fn ghost(session: &mut DesktopSession) {
    Arc::make_mut(&mut session.projects).push(project("project-ghost", "Ghost"));
}
