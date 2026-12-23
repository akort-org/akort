//! Setup opens by itself once on a fresh install; a skip is kept on the device and Home takes it back.

use std::sync::Arc;

use akort_client::{
    AkortStore, BackendMode, DeviceScope, DeviceStorage, LocalBatch, LocalState,
    MemoryDeviceStorage, Rpc, connect,
};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, ManagementView, OnboardingStep};
use akort_gpui::views::onboarding::{open_create_project_flow, reset_onboarding_ui_state};
use akort_gpui::views::shell::should_start_setup;
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px, size};
use tokio::sync::Notify;

const STEP_01: Option<ManagementView> = Some(ManagementView::Onboarding(OnboardingStep::Connect));
const STEP_02: Option<ManagementView> = Some(ManagementView::Onboarding(OnboardingStep::Project));
const HOME: Option<ManagementView> = Some(ManagementView::Home);

fn scope() -> DeviceScope {
    DeviceScope {
        environment_id: "env-setup-test".to_owned(),
        principal_id: "owner-test".to_owned(),
        device_id: "desktop-local".to_owned(),
    }
}

/// A fresh store, session and window on `storage`, as after a restart of the app.
fn launch(
    cx: &mut TestAppContext,
    storage: Arc<dyn DeviceStorage>,
) -> (Entity<DesktopSession>, VisualTestContext) {
    reset_onboarding_ui_state();
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let connected = rt
        .block_on(connect(BackendMode::Shadow))
        .expect("shadow connects");
    let store = AkortStore::with_storage(connected.client.clone(), scope(), storage);
    cx.update(register_keybindings);
    let session = cx.new(|cx| {
        let mut s = DesktopSession::new(rt, store, None, "Local", String::new(), false, cx);
        s.projects_loaded = true;
        s
    });
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    (session, vcx)
}

fn click(vcx: &mut VisualTestContext, selector: &'static str) {
    let bounds = vcx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("{selector} is on screen"));
    vcx.simulate_click(bounds.center(), Modifiers::default());
    vcx.run_until_parked();
}

fn page(session: &Entity<DesktopSession>, vcx: &VisualTestContext) -> Option<ManagementView> {
    session.read_with(vcx, |s, _| s.visible_management())
}

#[gpui::test]
fn a_skip_is_remembered_by_the_next_launch(cx: &mut TestAppContext) {
    let storage = MemoryDeviceStorage::new();
    let (session, mut vcx) = launch(cx, Arc::new(storage.clone()));
    assert_eq!(page(&session, &vcx), STEP_01);
    click(&mut vcx, "onboard-skip-setup");
    assert_eq!(page(&session, &vcx), HOME);
    assert!(storage.state(&scope()).setup_skipped);

    let (next, vcx) = launch(cx, Arc::new(storage));
    assert_eq!(page(&next, &vcx), HOME);
}

#[gpui::test]
fn home_offers_setup_again_and_takes_the_skip_back(cx: &mut TestAppContext) {
    let storage = MemoryDeviceStorage::new();
    let (_, mut vcx) = launch(cx, Arc::new(storage.clone()));
    click(&mut vcx, "onboard-skip-setup");
    let (session, mut vcx) = launch(cx, Arc::new(storage.clone()));
    assert!(vcx.debug_bounds("home-add-project").is_some());
    click(&mut vcx, "home-set-up-akort");
    assert_eq!(page(&session, &vcx), STEP_01);
    assert!(!storage.state(&scope()).setup_skipped);

    let (next, vcx) = launch(cx, Arc::new(storage));
    assert_eq!(page(&next, &vcx), STEP_01);
}

#[gpui::test]
fn add_project_and_new_project_still_open_step_02(cx: &mut TestAppContext) {
    let storage = MemoryDeviceStorage::new();
    let (_, mut vcx) = launch(cx, Arc::new(storage.clone()));
    click(&mut vcx, "onboard-skip-setup");
    let (session, mut vcx) = launch(cx, Arc::new(storage.clone()));
    click(&mut vcx, "home-add-project");
    assert_eq!(page(&session, &vcx), STEP_02);
    session.update(&mut vcx, |s, cx| s.open_management(None, cx));
    session.update(&mut vcx, open_create_project_flow);
    vcx.run_until_parked();
    assert_eq!(page(&session, &vcx), STEP_02);
    assert!(
        storage.state(&scope()).setup_skipped,
        "a project leaves the skip"
    );
}

#[gpui::test]
fn other_exits_close_setup_for_this_session_only(cx: &mut TestAppContext) {
    type Leave = fn(&Entity<DesktopSession>, &mut VisualTestContext);
    let exits: [(&str, Leave); 3] = [
        ("escape", |_, vcx| vcx.simulate_keystrokes("escape")),
        ("rail", |session, vcx| {
            session.update(vcx, |s, cx| s.open_management(None, cx))
        }),
        ("settings", |session, vcx| {
            session.update(vcx, |s, cx| {
                s.reopen_settings(cx);
                s.close_settings(cx);
            })
        }),
    ];
    for (name, leave) in exits {
        let storage = MemoryDeviceStorage::new();
        let (session, mut vcx) = launch(cx, Arc::new(storage.clone()));
        assert_eq!(page(&session, &vcx), STEP_01, "{name}");
        leave(&session, &mut vcx);
        vcx.run_until_parked();
        assert_eq!(page(&session, &vcx), HOME, "{name}");
        session.read_with(&vcx, |s, _| assert!(!should_start_setup(s), "{name}"));
        assert!(!storage.state(&scope()).setup_skipped, "{name}");

        let (next, vcx) = launch(cx, Arc::new(storage));
        assert_eq!(page(&next, &vcx), STEP_01, "{name}");
    }
}

/// Storage whose reads wait for `open`, like a slow disk.
struct SlowStorage {
    inner: MemoryDeviceStorage,
    open: Arc<Notify>,
}

impl DeviceStorage for SlowStorage {
    fn load(&self, scope: DeviceScope) -> Rpc<LocalState> {
        let (inner, open) = (self.inner.clone(), self.open.clone());
        Box::pin(async move {
            open.notified().await;
            inner.load(scope).await
        })
    }

    fn commit(&self, batch: LocalBatch) -> Rpc<()> {
        self.inner.commit(batch)
    }
}

#[gpui::test]
fn setup_waits_for_the_stored_choice_and_never_covers_an_open_step(cx: &mut TestAppContext) {
    for (skipped, opens_step_02, expected) in [
        (true, false, HOME),
        (false, false, STEP_01),
        (false, true, STEP_02),
    ] {
        let inner = MemoryDeviceStorage::new();
        let mut batch = LocalBatch::new(scope());
        batch.setup_skipped = Some(skipped);
        drop(inner.commit(batch));
        let open = Arc::new(Notify::new());
        let storage = SlowStorage {
            inner,
            open: open.clone(),
        };
        let (session, mut vcx) = launch(cx, Arc::new(storage));
        assert_eq!(page(&session, &vcx), HOME, "nothing opens before the read");
        if opens_step_02 {
            session.update(&mut vcx, open_create_project_flow);
        }
        open.notify_one();
        vcx.run_until_parked();
        assert_eq!(page(&session, &vcx), expected);
    }
}
