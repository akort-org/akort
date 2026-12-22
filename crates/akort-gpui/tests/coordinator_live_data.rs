//! The Coordinator conversation shows demo copy only for the seeded shadow thread, snapshot data everywhere else.

use std::sync::Arc;
use std::time::Duration;

use akort_client::shadow::atlas::{
    AGENT_EVENTS, AGENT_LOCATION_STREAM, AGENT_MAP_VIEW, ENV_LOCAL, MISSION_LIVE, MISSION_SEARCH,
    THREAD_COORDINATOR, WAVE_01, WAVE_02, WAVE_03,
};
use akort_client::{
    AkortStore, BackendMode, DeviceScope, MemoryDeviceStorage, StoreSnapshot, connect, v1,
};
use akort_gpui::RootView;
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::views::coordinator::resolve_composer_target;
use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, px, size};

const SEARCH_ROOT: &str = "agent-sr-root";
const DEMO: &str = "conversation-demo";

struct Harness {
    session: Entity<DesktopSession>,
    vcx: VisualTestContext,
}

fn open(cx: &mut TestAppContext, shadow_session: bool) -> Harness {
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let store = AkortStore::with_storage(
            connected.client.clone(),
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
            Arc::new(MemoryDeviceStorage::new()),
        );
        let mission_id = bootstrap_store(&store).await.expect("bootstraps");
        (store, connected.shadow, mission_id)
    });
    assert_eq!(mission_id, MISSION_LIVE);
    let shadow = shadow.filter(|_| shadow_session);
    let session = cx.new(|cx| {
        let mut s = DesktopSession::new(rt, store, shadow, "Test", mission_id, false, cx);
        s.projects_loaded = true;
        s
    });
    let (_root, vcx) = cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
    let vcx = vcx.clone();
    vcx.simulate_resize(size(px(1512.0), px(1400.0)));
    vcx.run_until_parked();
    Harness { session, vcx }
}

impl Harness {
    fn settle(&mut self, done: impl Fn(&DesktopSession) -> bool) {
        let rt = self.session.read_with(&self.vcx, |s, _| s.rt.clone());
        for _ in 0..500 {
            rt.block_on(async { tokio::time::sleep(Duration::from_millis(2)).await });
            self.vcx.run_until_parked();
            if self.session.read_with(&self.vcx, |s, _| done(s)) {
                return;
            }
        }
        panic!("session did not settle within one second");
    }

    fn open_search_thread(&mut self) {
        self.session.update(&mut self.vcx, |s, cx| {
            s.select_mission(MISSION_SEARCH.to_owned(), cx);
        });
        self.settle(|s| {
            s.coordinator_thread_id().is_some()
                && s.snapshot
                    .interest("coordinator-transcript")
                    .is_some_and(|i| {
                        i.phase == akort_client::InterestPhase::Live && i.applied_cursor.is_some()
                    })
        });
    }

    fn edit_snapshot(&mut self, edit: impl FnOnce(&mut StoreSnapshot)) {
        self.session.update(&mut self.vcx, |s, cx| {
            let mut next = (*s.snapshot).clone();
            next.revision += 1;
            edit(&mut next);
            s.snapshot = Arc::new(next);
            cx.notify();
        });
        self.vcx.run_until_parked();
    }

    fn y(&mut self, selector: &str) -> Option<f32> {
        let selector: &'static str = Box::leak(selector.to_owned().into_boxed_str());
        self.vcx
            .debug_bounds(selector)
            .map(|b| f32::from(b.origin.y))
    }

    fn shows(&mut self, selector: &str) -> bool {
        self.y(selector).is_some()
    }

    fn assert_order(&mut self, selectors: &[&str]) {
        let ys: Vec<f32> = selectors
            .iter()
            .map(|s| self.y(s).unwrap_or_else(|| panic!("{s} is on screen")))
            .collect();
        assert!(
            ys.windows(2).all(|pair| pair[0] < pair[1]),
            "{selectors:?} out of order: {ys:?}"
        );
    }

    fn click(&mut self, selector: &'static str) {
        let bounds = self.vcx.debug_bounds(selector).expect(selector);
        self.vcx
            .simulate_click(bounds.center(), Modifiers::default());
        self.vcx.run_until_parked();
    }
}

fn item(
    thread_id: &str,
    id: &str,
    ordinal: u64,
    body: v1::transcript_item::Body,
) -> v1::TranscriptItem {
    let mut item = v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            kind: "transcript_item".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        thread_id: thread_id.to_owned(),
        ordinal,
        body: Some(body),
        ..Default::default()
    };
    item.occurred_at.get_or_insert_default().seconds = 1_796_464_000 + ordinal as i64;
    item
}

fn text(body: &str) -> v1::transcript_item::Body {
    v1::transcript_item::Body::Text(v1::TextSegment {
        author_id: SEARCH_ROOT.to_owned(),
        text: body.to_owned(),
        author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32),
        ..Default::default()
    })
}

fn failed_tool() -> v1::transcript_item::Body {
    v1::transcript_item::Body::Tool(v1::ToolSummary {
        tool_key: "run_command".to_owned(),
        summary: "cargo test".to_owned(),
        outcome: Some(v1::ToolOutcome::Failed as i32),
        detail_ref: None,
    })
}

fn spawn(child: &str) -> v1::transcript_item::Body {
    v1::transcript_item::Body::Spawn(v1::SpawnNotice {
        child_agent_id: child.to_owned(),
        role_key: "lead".to_owned(),
        title: child.to_owned(),
    })
}

fn seed_search_conversation(h: &mut Harness) {
    let thread = h
        .session
        .read_with(&h.vcx, |s, _| s.coordinator_thread_id())
        .expect("search thread");
    h.edit_snapshot(|snapshot| {
        let transcript = Arc::make_mut(&mut snapshot.transcript);
        for (id, ordinal, body) in [
            ("sr-z", 1, text("Tune the ranker")),
            ("sr-y", 2, spawn("agent-sr-1")),
            ("sr-x", 3, spawn("agent-sr-2")),
            ("sr-w", 4, failed_tool()),
            (
                "sr-v",
                5,
                text("Wave 03 · Live updates, quoted by a real user"),
            ),
        ] {
            transcript.insert(id.to_owned(), item(&thread, id, ordinal, body));
        }
        Arc::make_mut(&mut snapshot.waves).insert(
            "wave-sr".to_owned(),
            v1::Wave {
                parent_id: SEARCH_ROOT.to_owned(),
                generation: 1,
                finished_count: 1,
                required_count: 2,
                ..Default::default()
            },
        );
        let agents = Arc::make_mut(&mut snapshot.agents);
        for id in ["agent-sr-1", "agent-sr-2"] {
            agents.get_mut(id).expect(id).wave_id = Some("wave-sr".to_owned());
        }
    });
}

#[gpui::test]
fn seeded_shadow_thread_keeps_the_demo_conversation(cx: &mut TestAppContext) {
    let mut h = open(cx, true);
    assert!(h.shows(DEMO));
    assert!(h.shows(&format!("spawn-card-{AGENT_LOCATION_STREAM}")));
    assert!(!h.shows(&format!("conversation-batch-{WAVE_01}")));
}

#[gpui::test]
fn live_session_on_the_same_thread_renders_only_snapshot_rows(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    assert!(!h.shows(DEMO), "demo copy leaked into a live session");
    h.assert_order(&[
        &format!("conversation-batch-{WAVE_01}"),
        "conversation-row-ti-00001",
        "conversation-row-ti-00038",
        &format!("conversation-batch-{WAVE_02}"),
        "conversation-row-ti-00039",
        "conversation-row-ti-00100",
        &format!("conversation-batch-{WAVE_03}"),
        &format!("spawn-card-{AGENT_EVENTS}"),
        &format!("spawn-card-{AGENT_MAP_VIEW}"),
        "conversation-row-ti-00107",
    ]);
    let count = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.thread_transcript(THREAD_COORDINATOR).len()
    });
    assert_eq!(count, 107);
    for ordinal in 1..=100 {
        assert!(h.shows(&format!("conversation-row-ti-{ordinal:05}")));
    }
}

#[gpui::test]
fn other_shadow_thread_starts_empty_then_shows_its_own_rows(cx: &mut TestAppContext) {
    let mut h = open(cx, true);
    h.open_search_thread();
    assert!(h.shows("conversation-empty"));
    assert!(!h.shows(DEMO), "demo copy leaked into another thread");
    assert!(!h.shows(&format!("spawn-card-{AGENT_LOCATION_STREAM}")));

    seed_search_conversation(&mut h);
    assert!(!h.shows("conversation-empty") && !h.shows(DEMO));
    h.assert_order(&[
        "conversation-row-sr-z",
        "conversation-batch-wave-sr",
        "spawn-card-agent-sr-1",
        "spawn-card-agent-sr-2",
        "conversation-row-sr-w",
        "conversation-row-sr-v",
        "spawn-card-agent-sr-3",
    ]);
    assert!(!h.shows(&format!("conversation-batch-{WAVE_03}")));
    assert!(!h.shows(&format!("spawn-card-{AGENT_MAP_VIEW}")));
}

#[gpui::test]
fn jump_filters_select_real_rows(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.open_search_thread();
    seed_search_conversation(&mut h);

    h.click("jump-decisions");
    assert!(h.shows("conversation-row-sr-z") && h.shows("conversation-row-sr-v"));
    assert!(!h.shows("spawn-card-agent-sr-1"));

    h.click("jump-errors");
    assert!(h.shows("conversation-row-sr-w"));
    assert!(!h.shows("conversation-row-sr-z") && !h.shows("spawn-card-agent-sr-1"));

    h.click("jump-latest");
    assert!(h.shows("conversation-row-sr-z") && h.shows("spawn-card-agent-sr-1"));
}

#[gpui::test]
fn streaming_updates_append_without_moving_earlier_rows(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.open_search_thread();
    seed_search_conversation(&mut h);
    let thread = h
        .session
        .read_with(&h.vcx, |s, _| s.coordinator_thread_id())
        .expect("search thread");
    h.edit_snapshot(|snapshot| {
        Arc::make_mut(&mut snapshot.transcript).insert(
            "sr-a".to_owned(),
            item(&thread, "sr-a", 6, text("Ranker 1 is done")),
        );
    });
    h.assert_order(&[
        "conversation-row-sr-z",
        "conversation-row-sr-w",
        "conversation-row-sr-v",
        "conversation-row-sr-a",
    ]);
}

#[gpui::test]
fn loading_and_missing_coordinator_differ_from_an_empty_thread(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.open_search_thread();
    h.edit_snapshot(|snapshot| {
        Arc::make_mut(&mut snapshot.interests)
            .retain(|i| i.interest_id != "coordinator-transcript");
    });
    assert!(h.shows("conversation-loading") && !h.shows("conversation-empty"));

    h.edit_snapshot(|snapshot| {
        Arc::make_mut(&mut snapshot.agents).remove(SEARCH_ROOT);
    });
    assert!(h.shows("conversation-no-coordinator"));
}

#[gpui::test]
fn composer_never_targets_a_fixture_agent(cx: &mut TestAppContext) {
    let mut h = open(cx, false);
    h.session.update(&mut h.vcx, |s, _| {
        s.active_mission_id = "mission-unknown".to_owned();
        let target = resolve_composer_target(s, "");
        assert_eq!(
            (target.agent_id.as_str(), target.thread_id.as_str()),
            ("", "")
        );
    });
}

#[test]
fn demo_copy_lives_only_in_the_demo_module() {
    let sources = [
        include_str!("../src/views/coordinator.rs"),
        include_str!("../src/views/coordinator/batches.rs"),
        include_str!("../src/views/coordinator/composer.rs"),
        include_str!("../src/views/coordinator/jump_strip.rs"),
        include_str!("../src/views/coordinator/live.rs"),
        include_str!("../src/views/coordinator/phase.rs"),
        include_str!("../src/views/coordinator/queue.rs"),
        include_str!("../src/views/coordinator/timeline.rs"),
        include_str!("../src/views/coordinator/transcript_row.rs"),
        include_str!("../src/views/coordinator/workers.rs"),
        include_str!("../src/views/tree/display.rs"),
    ];
    let demo = include_str!("../src/views/coordinator/demo.rs");
    for needle in [
        "Location events",
        "Map prototype",
        "Ship live courier tracking",
        "Splitting into Batch 3",
        "handed off cleanly",
        "Replay evidence",
    ] {
        assert!(demo.contains(needle), "stale needle: {needle}");
        for source in sources {
            assert!(!source.contains(needle), "{needle} outside demo.rs");
        }
    }
    for source in sources {
        let production = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        for needle in [
            "shadow::atlas",
            "Batch 1 ·",
            "\"queue-00",
            "\"Location stream\"",
        ] {
            assert!(!production.contains(needle), "{needle} outside demo.rs");
        }
    }
}
