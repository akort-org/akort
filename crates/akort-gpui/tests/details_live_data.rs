//! Details must show sample data and local-only buttons on the shadow backend only.

mod details_support;

use std::sync::Arc;

use akort_client::shadow::atlas::{AGENT_PR_WATCH, MISSION_SEARCH};
use akort_client::{StoreSnapshot, v1};
use details_support::Harness;
use gpui::{px, size};

struct TabCase {
    tab: &'static str,
    demo_text: &'static [&'static str],
    local_buttons: &'static [&'static str],
    live_text: &'static str,
}

const TABS: [TabCase; 8] = [
    TabCase {
        tab: "details-tab-Resources",
        demo_text: &[
            "41%",
            "68%",
            "Running commands",
            "cargo test -p delivery",
            "cargo build -p events",
            "Running · 06:43",
            "Stuck · 12:08",
            "Shared build slots",
            "compile 2/2 · held 06:12",
            "Free on Studio",
            "Force release",
            "Reserve GPU",
        ],
        local_buttons: &["details-force-release", "details-acquire-lease"],
        live_text: "Shared resources in use",
    },
    TabCase {
        tab: "details-tab-Ownership",
        demo_text: &[
            "Who owns which files",
            "src/events/position.rs",
            "src/map/courier_layer.tsx",
            "tests/replay/offline.rs",
            "Contested",
            "Exclusive",
            "main → feat/live-map #248",
            "main → feat/stream #193",
            "Cleaned up after merge",
            "Grant files",
        ],
        local_buttons: &["details-grant-files"],
        live_text: "File owners",
    },
    TabCase {
        tab: "details-tab-Contracts",
        demo_text: &[
            "PositionEvent { courier_id, lat, lng, ts }",
            "C3 FallbackMarker",
            "C6 bind_feed",
            "replay.json · 8 cases",
            "48 KB · head b21a4dc",
            "ios-replay.log · 148 lines",
            "Verification",
        ],
        local_buttons: &[],
        live_text: "Published contracts",
    },
    TabCase {
        tab: "details-tab-Stages",
        demo_text: &[
            "Map view courier interpolation",
            "Build checklist",
            "4 of 6 done",
            "PositionEvent schema frozen",
            "Offline fallback marker gate",
            "Acknowledge escalation",
        ],
        local_buttons: &["details-ack-escalation"],
        live_text: "Queued for Coordinator",
    },
    TabCase {
        tab: "details-tab-Watcher",
        demo_text: &[
            "Pull request watch · every 30 min",
            "Poll PRs #248, #193, #251",
            "Wakes the lead when",
            "Merge conflict introduced on main",
            "Last runs",
            "4 of 26",
            "Wake the lead on failure only",
            "Notified",
        ],
        local_buttons: &[],
        live_text: "Recent runs",
    },
    TabCase {
        tab: "details-tab-Log",
        demo_text: &[],
        local_buttons: &[],
        live_text: "Read-only. Closing the log does not stop the agent.",
    },
    TabCase {
        tab: "details-tab-Route",
        demo_text: &[],
        local_buttons: &[],
        live_text: "Model route for Coordinator",
    },
    TabCase {
        tab: "design-tab-Design",
        demo_text: &[],
        local_buttons: &[],
        live_text: "No designs to review yet",
    },
];

#[test]
fn shadow_backend_keeps_sample_data_and_local_buttons() {
    let mut h = Harness::open(true);
    for case in &TABS {
        h.open_tab(case.tab);
        for text in case.demo_text {
            assert!(h.shown(text), "{} lost {text:?}", case.tab);
        }
        for button in case.local_buttons {
            assert!(h.has(button), "{} lost {button}", case.tab);
        }
    }
    h.close();
}

#[test]
fn live_backend_never_renders_sample_data_or_local_buttons() {
    let mut h = Harness::open(false);
    for case in &TABS {
        h.open_tab(case.tab);
        assert!(
            h.shown(case.live_text),
            "{} shows {:?}",
            case.tab,
            case.live_text
        );
        for button in TABS.iter().flat_map(|c| c.local_buttons) {
            assert!(!h.has(button), "{} rendered {button}", case.tab);
        }
    }
    for text in TABS.iter().flat_map(|c| c.demo_text) {
        assert!(!h.shown(text), "live Details rendered {text:?}");
    }
    h.close();
}

#[test]
fn live_backend_keeps_real_state_and_rpc_buttons() {
    let mut h = Harness::open(false);
    h.open_tab("details-tab-Watcher");
    assert!(h.has("watcher-toggle-pause"));

    h.open_tab("details-tab-Contracts");
    assert!(!h.has("details-resume-tree"));
    h.change(|s| {
        let mut missions = (*s.snapshot.missions).clone();
        let mission = missions
            .get_mut(&s.active_mission_id)
            .expect("active mission");
        mission.pause_phase = Some(v1::PausePhase::Paused as i32);
        s.snapshot = Arc::new(StoreSnapshot {
            missions: Arc::new(missions),
            ..(*s.snapshot).clone()
        });
    });
    assert!(h.has("details-resume-tree"));
    assert!(!h.shown("checkpoints saved"));

    h.open_tab("details-tab-Stages");
    h.change(|s| s.selected_agent_id = Some(AGENT_PR_WATCH.to_owned()));
    assert!(h.shown("Nothing queued."));

    h.open_tab("details-tab-Watcher");
    h.change(|s| {
        s.selected_agent_id = None;
        let mut agents = (*s.snapshot.agents).clone();
        agents.retain(|_, agent| agent.role_key != "watcher");
        s.snapshot = Arc::new(StoreSnapshot {
            agents: Arc::new(agents),
            ..(*s.snapshot).clone()
        });
    });
    assert!(h.shown("No watcher yet"));
    assert!(!h.has("watcher-toggle-pause"));
    h.close();
}

#[test]
fn watcher_tab_never_shows_or_controls_another_threads_watcher() {
    const TOGGLE: &str = "watcher-toggle-pause";
    for shadow_backend in [false, true] {
        let mut h = Harness::open(shadow_backend);
        h.open_tab("details-tab-Watcher");
        assert!(h.has(TOGGLE));

        h.change(|s| {
            s.active_mission_id = MISSION_SEARCH.to_owned();
            s.selected_agent_id = None;
            let mut agents = (*s.snapshot.agents).clone();
            let orphan = v1::Agent {
                parent_id: Some("agent-not-loaded".to_owned()),
                ..agents[AGENT_PR_WATCH].clone()
            };
            agents.insert("agent-a-orphan-watcher".to_owned(), orphan);
            s.snapshot = Arc::new(StoreSnapshot {
                agents: Arc::new(agents),
                ..(*s.snapshot).clone()
            });
        });
        assert!(h.shown("No watcher yet"));
        assert!(!h.has(TOGGLE), "discovered another thread's watcher");

        h.change(|s| s.selected_agent_id = Some(AGENT_PR_WATCH.to_owned()));
        assert!(!h.has(TOGGLE), "followed a selection into another thread");

        h.change(|s| {
            let root = s.coordinator_agent_id().expect("search root");
            let mut agents = (*s.snapshot.agents).clone();
            agents.insert(root.clone(), v1::Agent::default());
            let own = v1::Agent {
                parent_id: Some(root),
                ..agents[AGENT_PR_WATCH].clone()
            };
            agents.insert("agent-search-watcher".to_owned(), own);
            s.snapshot = Arc::new(StoreSnapshot {
                agents: Arc::new(agents),
                ..(*s.snapshot).clone()
            });
        });
        assert!(
            h.has(TOGGLE),
            "this thread's own watcher stays controllable"
        );
        h.close();
    }
}

#[test]
fn every_tab_stays_inside_a_narrow_panel() {
    let mut h = Harness::open(true);
    for width in [360.0, 520.0, 700.0] {
        h.vcx.simulate_resize(size(px(width), px(800.0)));
        h.vcx.run_until_parked();
        for case in &TABS {
            let tab = h.vcx.debug_bounds(case.tab).expect(case.tab);
            assert!(
                tab.left() >= px(0.0) && tab.right() <= px(width),
                "{} is clipped at {width}: {tab:?}",
                case.tab
            );
        }
    }
    h.close();
}
