//! Shadow-backed window shared by the composer test files.

use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{AGENT_COORDINATOR, ENV_LOCAL, MISSION_LIVE, THREAD_COORDINATOR};
use akort_client::{
    AkortClient, AkortStore, BackendMode, DeviceScope, DeviceStorage, MemoryDeviceStorage,
    ShadowControls, connect,
};
use akort_gpui::RootView;
use akort_gpui::session::{AgentTarget, DesktopSession, bootstrap_store};
use akort_gpui::v1;
use akort_gpui::views::agent_chat::StagedComposerAttachment as Composer;
use akort_gpui::views::shortcuts::register_keybindings;
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, px, size};

pub const STEER_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-enter"
} else {
    "ctrl-enter"
};

pub const PNG_1X1: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

pub struct Harness {
    pub rt: Arc<tokio::runtime::Runtime>,
    pub session: Entity<DesktopSession>,
    _root: Entity<RootView>,
    pub vcx: VisualTestContext,
}

pub fn open_harness(cx: &mut TestAppContext) -> Harness {
    open_harness_with(cx, |client| client)
}

pub fn open_harness_with(
    cx: &mut TestAppContext,
    wrap: impl FnOnce(Arc<dyn AkortClient>) -> Arc<dyn AkortClient>,
) -> Harness {
    open_harness_on(cx, wrap, Arc::new(MemoryDeviceStorage::new()))
}

pub fn open_harness_on(
    cx: &mut TestAppContext,
    wrap: impl FnOnce(Arc<dyn AkortClient>) -> Arc<dyn AkortClient>,
    storage: Arc<dyn DeviceStorage>,
) -> Harness {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.into(),
            principal_id: "owner-test".into(),
            device_id: "desktop-local".into(),
        };
        let store = AkortStore::with_storage(wrap(connected.client.clone()), scope, storage);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    show(cx, rt, store, shadow, mission_id)
}

/// Opens the main window on a store that is loaded already.
pub fn show(
    cx: &mut TestAppContext,
    rt: Arc<tokio::runtime::Runtime>,
    store: AkortStore,
    shadow: Option<ShadowControls>,
    mission_id: String,
) -> Harness {
    cx.update(register_keybindings);
    let session = cx
        .new(|cx| DesktopSession::new(rt.clone(), store, shadow, "shadow", mission_id, false, cx));
    let (root, vcx) = cx.add_window_view(|w, cx| RootView::new(session.clone(), w, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1440.0), px(900.0)));
    vcx.run_until_parked();
    Harness {
        rt,
        session,
        _root: root,
        vcx,
    }
}

pub fn pump_once(h: &Harness) {
    h.rt.block_on(async {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    });
}

pub fn pump_until(h: &mut Harness, mut pred: impl FnMut(&DesktopSession) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut pass = 0u32;
    loop {
        h.vcx.run_until_parked();
        if h.session.read_with(&h.vcx, |s, _| pred(s)) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for shadow");
        pump_once(h);
        pass = pass.saturating_add(1);
        if pass >= 32 {
            h.rt.block_on(async { tokio::time::sleep(Duration::from_millis(1)).await });
        }
    }
}

pub fn find_text_item<'a>(
    s: &'a DesktopSession,
    tid: &str,
    text: &str,
) -> Option<&'a v1::TranscriptItem> {
    s.snapshot.transcript.values().find(|i| {
        i.thread_id == tid
            && matches!(i.body.as_ref(), Some(v1::transcript_item::Body::Text(seg)) if seg.text == text)
    })
}

pub fn pump_text(h: &mut Harness, tid: &str, text: &str) -> v1::TranscriptItem {
    pump_until(h, |s| find_text_item(s, tid, text).is_some());
    h.session.read_with(&h.vcx, |s, _| {
        find_text_item(s, tid, text).cloned().unwrap()
    })
}

pub fn send_inline(h: &mut Harness, target: &AgentTarget, text: &str, steer: bool) {
    h.session.update(&mut h.vcx, |s, cx| {
        if steer {
            Composer::steer_for_target(s, target, text, cx);
        } else {
            Composer::submit_for_target(s, target, text, cx);
        }
    });
}

pub fn coord_target() -> AgentTarget {
    AgentTarget {
        mission_id: MISSION_LIVE.into(),
        agent_id: AGENT_COORDINATOR.into(),
        thread_id: THREAD_COORDINATOR.into(),
    }
}

pub fn open_inline(h: &mut Harness, agent_id: &str) -> AgentTarget {
    let target = h.session.update(&mut h.vcx, |s, cx| {
        assert!(s.open_agent_inline_by_id(agent_id, cx));
        s.inline_agent.clone().expect("inline agent target")
    });
    h.vcx.run_until_parked();
    target
}

pub fn set_draft(h: &mut Harness, tid: &str, text: &str) {
    h.session
        .update(&mut h.vcx, |s, cx| s.set_thread_draft(tid, text.into(), cx));
}

pub fn draft(h: &Harness, tid: &str) -> String {
    h.session.read_with(&h.vcx, |s, _| s.thread_draft(tid))
}

pub fn queued(h: &Harness, tid: &str) -> Vec<String> {
    h.session.read_with(&h.vcx, |s, _| {
        s.snapshot
            .queue_view(tid)
            .into_iter()
            .filter_map(|entry| entry.text)
            .collect()
    })
}

pub fn focus_inline(h: &mut Harness, tid: &str) {
    h.vcx.update(|w, cx| {
        assert!(akort_gpui::views::agent_chat::focus_composer_for_thread(
            tid, w, cx
        ));
        w.refresh();
    });
    h.vcx.run_until_parked();
}

pub fn focus_coordinator(h: &mut Harness) {
    h.vcx.update(|w, cx| {
        akort_gpui::views::coordinator::coordinator_composer_focus_handle(cx).focus(w, cx);
        w.refresh();
    });
    h.vcx.run_until_parked();
}
