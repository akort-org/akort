//! The Plan tab shows each node's pipelining state, and one click reconciles a node that needs it.

use std::sync::Arc;
use std::time::Duration;

use crate::plan_pipelining_support::{Harness, Host};
use crate::receipts::echoed;
use akort_client::shadow::atlas::{
    MISSION_LIVE, MISSION_SEARCH, NODE_LOCATION_STREAM, NODE_MAP_VIEW,
};
use akort_client::{ClientError, v1};
use akort_gpui::session::PlanSubView;
use gpui::{Bounds, Modifiers, Pixels};

const CARD: &str = "plan-node-card-node-location-stream";
const BADGE: &str = "plan-pipelining-node-location-stream";
const MARKED_BADGE: &str = "plan-pipelining-node-position-event";
const BUTTON: &str = "plan-reconcile-node-location-stream";
const DRAWER_BUTTON: &str = "plan-drawer-reconcile-node-location-stream";
const DRAWER: &str = "plan-pipelining-drawer";
const CLOSE: &str = "plan-pipelining-close";
const RETRY: &str = "plan-pipelining-retry";
const GAP: Duration = Duration::from_secs(2);
/// Large enough for full cards.
const LARGE: (f32, f32) = (4200.0, 2000.0);

fn open(script: impl FnOnce(&Host)) -> Harness {
    Harness::open(LARGE.0, LARGE.1, script)
}

fn needs(node_id: &str) -> v1::NodePipelining {
    let state = Some(v1::ReconcileStateKind::NeedsReconcile as i32);
    v1::NodePipelining {
        node_id: node_id.to_owned(),
        state,
        upstreams: vec![v1::NodeUpstream {
            prerequisite_id: "node-position-event".to_owned(),
            speculative: true,
            base_sha: "aaaaaaa1111".to_owned(),
            final_sha: Some("bbbbbbb2222".to_owned()),
            state,
            reason: "contract_bumped".to_owned(),
            detail: "adapt the lane first".to_owned(),
            paths: vec!["src/one.rs".to_owned(), "src/two.rs".to_owned()],
            paths_total: 9,
            bumped_contracts: vec![v1::ContractBump {
                name: "Feed".to_owned(),
                consumed: 3,
                published: 5,
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
}

fn listed(rows: Vec<v1::NodePipelining>) -> v1::ListNodePipeliningResponse {
    v1::ListNodePipeliningResponse {
        rows,
        ..Default::default()
    }
}

fn receipt(phase: v1::ReceiptPhase) -> v1::Receipt {
    v1::Receipt {
        phase: Some(phase as i32),
        ..Default::default()
    }
}

/// Answers with `receipt` under the id of the request, as a host does.
fn answer(host: &Host, receipt: v1::Receipt) {
    host.reconcile_upstream.with(move |request| {
        let receipt = echoed(request.meta, receipt.clone());
        Box::pin(async move { Ok(receipt) })
    });
}

fn bump_revision(h: &mut Harness) {
    h.change(|s| {
        let mut snapshot = (*s.snapshot).clone();
        snapshot.revision += 1;
        s.snapshot = Arc::new(snapshot);
    });
}

fn inside(outer: Bounds<Pixels>, inner: Bounds<Pixels>) -> bool {
    inner.left() >= outer.left()
        && inner.top() >= outer.top()
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

fn opened_agent(h: &Harness) -> bool {
    h.session.read_with(&h.vcx, |s, _| s.inline_agent.is_some())
}

#[test]
fn badges_match_each_state_and_fit_their_cards() {
    let mut h = open(|_| {});
    h.redraw();
    for text in ["Code ready", "Rebased", "Needs reconcile", "Reconcile"] {
        assert!(h.shown(text), "{text}");
    }
    for (card, marks) in [
        (CARD, vec![BADGE, BUTTON]),
        ("plan-node-card-node-position-event", vec![MARKED_BADGE]),
        (
            "plan-node-card-node-map-view",
            vec!["plan-pipelining-node-map-view"],
        ),
    ] {
        let card = h.bounds(card);
        for mark in marks {
            let bounds = h.bounds(mark);
            assert!(inside(card, bounds), "{mark}: {bounds:?} in {card:?}");
        }
    }
    assert!(!h.has("plan-reconcile-node-map-view"));
    assert!(!h.has("plan-reconcile-node-position-event"));
    assert!(!h.has("plan-pipelining-node-mobile-bundle"));

    let calls = h.scripts.list_node_pipelining.calls();
    let target = calls[0].window.clone().and_then(|w| w.target);
    assert_eq!(
        target.and_then(|t| t.mission_id).as_deref(),
        Some(MISSION_LIVE)
    );
    assert_eq!(calls.len(), 1, "one fetch, however many frames");

    h.change(|s| s.plan_sub_view = PlanSubView::List);
    h.redraw();
    for text in ["Code ready", "Rebased", "Needs reconcile"] {
        assert!(h.shown(text), "{text} in the list");
    }
    h.close();
}

#[test]
fn the_panel_shows_paths_and_contract_bumps_and_closes() {
    let mut h = open(|host| {
        host.list_node_pipelining
            .reply(listed(vec![needs(NODE_LOCATION_STREAM)]));
    });
    assert!(!h.has(DRAWER));
    h.click(BADGE);
    assert!(!opened_agent(&h));
    h.redraw();
    for text in [
        "Position event",
        "aaaaaaa",
        "bbbbbbb",
        "A contract this node uses has a newer version.",
        "adapt the lane first",
        "Feed v3 → v5",
        "src/one.rs",
        "src/two.rs",
        "and 7 more",
    ] {
        assert!(h.shown(text), "{text}");
    }
    h.click(CLOSE);
    assert!(!h.has(DRAWER));

    h.click(CARD);
    assert!(opened_agent(&h), "a card click still opens the agent");
    assert!(h.has(DRAWER));
    h.close();
}

#[test]
fn the_code_ready_commit_and_branch_are_in_the_panel() {
    let mut h = open(|_| {});
    h.click(MARKED_BADGE);
    h.redraw();
    for text in ["4d8e1f7", "position-event", "9f1c2e0"] {
        assert!(h.shown(text), "{text}");
    }
    h.close();
}

#[test]
fn the_panel_fits_and_scrolls_at_every_size() {
    let mut row = needs(NODE_LOCATION_STREAM);
    let upstream = &mut row.upstreams[0];
    upstream.paths = (0..50)
        .map(|n| format!("src/a/rather/long/directory/name/for/file_{n}.rs"))
        .collect();
    upstream.paths_total = 80;
    for (width, height) in [(1440.0, 900.0), (1080.0, 1920.0), (700.0, 1000.0), LARGE] {
        for view in [PlanSubView::List, PlanSubView::Canvas] {
            let rows = listed(vec![row.clone()]);
            let mut h = Harness::open(width, height, |host| host.list_node_pipelining.reply(rows));
            let panel = h.layout().panel_body;
            h.change(|s| s.plan_sub_view = view);
            h.click(BADGE);
            let at = format!("{width}x{height}");
            let drawer = h.bounds(DRAWER);
            assert!(f32::from(drawer.left()) >= panel.x, "{at}: {drawer:?}");
            assert!(f32::from(drawer.right()) <= panel.x + panel.w, "{at}");
            assert!(f32::from(drawer.top()) >= panel.y, "{at}: {drawer:?}");
            assert!(f32::from(drawer.bottom()) <= panel.y + panel.h, "{at}");
            for part in [CLOSE, DRAWER_BUTTON, "plan-pipelining-scroll"] {
                let bounds = h.bounds(part);
                assert!(
                    inside(drawer, bounds),
                    "{at} {part}: {bounds:?} in {drawer:?}"
                );
            }
            if view == PlanSubView::Canvas {
                let card = h.bounds(CARD);
                assert!(inside(card, h.bounds(BADGE)), "{at}: badge in card");
                if h.has(BUTTON) {
                    let button = h.bounds(BUTTON);
                    assert!(inside(card, button), "{at}: {button:?} in {card:?}");
                }
            }
            h.close();
        }
    }
}

#[test]
fn one_click_reconciles_the_node_once_and_it_settles() {
    for from_panel in [false, true] {
        let mut h = open(|_| {});
        if from_panel {
            h.click(BADGE);
            h.click(DRAWER_BUTTON);
        } else {
            h.click(BUTTON);
        }
        assert!(!opened_agent(&h), "the card's own click must not fire");
        let calls = h.scripts.reconcile_upstream.calls();
        assert_eq!(calls.len(), 1);
        let target = calls[0].meta.clone().and_then(|m| m.target);
        assert_eq!(
            target.and_then(|t| t.node_id).as_deref(),
            Some(NODE_LOCATION_STREAM)
        );
        h.advance(GAP);
        h.redraw();
        assert!(!h.has(BUTTON) && !h.has(DRAWER_BUTTON));
        assert!(h.shown("Rebased") && !h.shown("Needs reconcile"));
        assert!(!h.shown("Reconciling…"));
        assert!(
            h.session
                .read_with(&h.vcx, |s, _| s.store.snapshot().pending.is_empty()),
            "an ACCEPTED receipt leaves nothing pending"
        );
        h.close();
    }
}

#[test]
fn a_run_shows_reconciling_and_is_polled_until_it_is_over() {
    let mut h = open(|host| {
        host.list_node_pipelining
            .reply(listed(vec![needs(NODE_LOCATION_STREAM)]));
        answer(host, receipt(v1::ReceiptPhase::Accepted));
    });
    let running = v1::NodePipelining {
        reconcile_running: true,
        ..needs(NODE_LOCATION_STREAM)
    };
    h.scripts.list_node_pipelining.reply(listed(vec![running]));
    h.click(BUTTON);
    h.redraw();
    assert!(h.shown("Reconciling…") && !h.shown("Needs reconcile"));
    h.click(BUTTON);
    assert_eq!(h.scripts.reconcile_upstream.calls().len(), 1);
    assert!(!opened_agent(&h), "nor does the disabled button open it");

    let fetches = |h: &Harness| h.scripts.list_node_pipelining.calls().len();
    let before = fetches(&h);
    h.advance(GAP / 2);
    assert_eq!(fetches(&h), before, "at least two seconds apart");
    h.advance(GAP / 2);
    assert_eq!(fetches(&h), before + 1);

    let over = needs(NODE_LOCATION_STREAM);
    h.scripts.list_node_pipelining.reply(listed(vec![over]));
    h.advance(GAP);
    h.redraw();
    assert!(h.shown("Needs reconcile") && !h.shown("Reconciling…"));
    let after = fetches(&h);
    h.advance(GAP * 5);
    assert_eq!(fetches(&h), after, "no polling once the run is over");
    h.close();
}

#[test]
fn a_rejection_is_shown_and_the_button_comes_back() {
    let mut h = open(|host| {
        let issue = v1::Issue {
            code: Some(v1::IssueCode::GateBlocked as i32),
            ..Default::default()
        };
        let rejected = v1::Receipt {
            issue: Some(issue),
            ..receipt(v1::ReceiptPhase::Rejected)
        };
        answer(host, rejected);
    });
    h.click(BUTTON);
    h.redraw();
    assert!(h.shown("Reconcile: blocked"));
    assert!(h.shown("Needs reconcile") && !h.shown("Reconciling…"));
    h.click(BADGE);
    h.redraw();
    assert!(h.shown("Reconcile: blocked"), "also in the panel");
    h.click(DRAWER_BUTTON);
    assert_eq!(h.scripts.reconcile_upstream.calls().len(), 2);
    h.close();
}

#[test]
fn an_unimplemented_rpc_is_a_failure_with_a_retry() {
    let mut h = open(|host| {
        host.list_node_pipelining.with(|_| {
            Box::pin(async { Err(ClientError::IncompatibleProtocol("unimplemented".into())) })
        });
    });
    h.redraw();
    assert!(h.shown("Couldn't load pipelining state") && h.shown("unimplemented"));
    assert!(h.has(RETRY));
    h.close();
}

#[test]
fn a_failed_refresh_keeps_the_rows_and_offers_a_retry() {
    let mut h = open(|_| {});
    h.scripts.list_node_pipelining.fail("socket closed");
    h.advance(GAP);
    bump_revision(&mut h);
    h.redraw();
    assert!(h.shown("Couldn't refresh pipelining state") && h.shown("socket closed"));
    assert!(h.has(BADGE));

    let row = needs(NODE_LOCATION_STREAM);
    h.scripts.list_node_pipelining.reply(listed(vec![row]));
    h.click(RETRY);
    h.redraw();
    assert!(!h.shown("Couldn't refresh pipelining state"));
    assert!(!h.has("plan-pipelining-node-map-view"));
    h.close();
}

#[test]
fn a_response_for_another_mission_is_dropped() {
    let (release, held) = tokio::sync::watch::channel(false);
    let mut h = open(|host| {
        host.list_node_pipelining.with(move |request| {
            let mission = request.window.and_then(|w| w.target?.mission_id);
            let mut held = held.clone();
            Box::pin(async move {
                if mission.as_deref() == Some(MISSION_LIVE) {
                    held.wait_for(|open| *open).await.expect("released");
                    return Ok(listed(vec![needs(NODE_LOCATION_STREAM)]));
                }
                Ok(listed(vec![needs(NODE_MAP_VIEW)]))
            })
        });
    });
    assert!(!h.has(BADGE));
    h.change(|s| s.active_mission_id = "mission-other".to_owned());
    release.send(true).expect("a fetch or its script listens");
    h.settle();
    assert_eq!(h.scripts.list_node_pipelining.calls().len(), 2);
    assert!(!h.has(BADGE), "the old mission's node");
    assert!(h.has("plan-pipelining-node-map-view"));
    h.close();
}

const OTHER_BUTTON: &str = "plan-reconcile-node-map-view";

/// The live mission's location stream and the search mission's map view need a reconcile.
fn answer_per_mission(host: &Host) {
    host.list_node_pipelining.with(|request| {
        let mission = request.window.and_then(|w| w.target?.mission_id);
        let node = match mission.as_deref() {
            Some(MISSION_LIVE) => NODE_LOCATION_STREAM,
            Some(MISSION_SEARCH) => NODE_MAP_VIEW,
            other => panic!("unexpected mission {other:?}"),
        };
        Box::pin(async move { Ok(listed(vec![needs(node)])) })
    });
}

fn fetches_for(h: &Harness, mission_id: &str) -> usize {
    let calls = h.scripts.list_node_pipelining.calls();
    let missions = calls
        .into_iter()
        .filter_map(|call| call.window?.target?.mission_id);
    missions.filter(|id| id == mission_id).count()
}

#[test]
fn a_detached_plan_keeps_its_mission_when_the_main_window_switches() {
    let mut h = open(|host| {
        answer_per_mission(host);
        answer(host, receipt(v1::ReceiptPhase::Accepted));
    });
    let mut detached = h.detach_plan(MISSION_LIVE, LARGE.0, LARGE.1);
    assert!(detached.debug_bounds(BUTTON).is_some());

    h.change(|s| s.active_mission_id = MISSION_SEARCH.to_owned());
    assert!(h.has(OTHER_BUTTON) && !h.has(BUTTON), "the main window");
    assert!(detached.debug_bounds(BADGE).is_some());
    assert!(detached.debug_bounds(OTHER_BUTTON).is_none());

    let button = detached.debug_bounds(BUTTON).expect(BUTTON);
    detached.simulate_click(button.center(), Modifiers::default());
    h.settle();
    let calls = h.scripts.reconcile_upstream.calls();
    assert_eq!(calls.len(), 1);
    let target = calls[0].meta.clone().and_then(|m| m.target);
    let target = target.expect("a target");
    assert_eq!(target.mission_id.as_deref(), Some(MISSION_LIVE));
    assert_eq!(target.node_id.as_deref(), Some(NODE_LOCATION_STREAM));
    assert_eq!(fetches_for(&h, MISSION_LIVE), 2, "the result is fetched");
    assert_eq!(fetches_for(&h, MISSION_SEARCH), 1);
    h.close();
}

#[test]
fn two_windows_on_different_missions_do_not_refetch_in_a_loop() {
    let mut h = open(answer_per_mission);
    let mut detached = h.detach_plan(MISSION_LIVE, LARGE.0, LARGE.1);
    h.change(|s| s.active_mission_id = MISSION_SEARCH.to_owned());
    // Opening the window changes the snapshot once, which is due one refetch.
    h.advance(GAP);
    let live = fetches_for(&h, MISSION_LIVE);
    let search = fetches_for(&h, MISSION_SEARCH);
    assert!(live <= 2 && search == 1, "{live} and {search}");
    for _ in 0..5 {
        h.advance(GAP);
    }
    assert!(h.has(OTHER_BUTTON) && detached.debug_bounds(BUTTON).is_some());
    assert_eq!(fetches_for(&h, MISSION_LIVE), live);
    assert_eq!(fetches_for(&h, MISSION_SEARCH), search);

    bump_revision(&mut h);
    h.advance(GAP);
    assert_eq!(fetches_for(&h, MISSION_LIVE), live + 1);
    assert_eq!(fetches_for(&h, MISSION_SEARCH), search + 1);
    h.close();
}

#[test]
fn dismissing_refusal_strip_and_retrying_clear_only_reconciles_own_error() {
    let mut h = open(|host| {
        answer_per_mission(host);
        let rejected = v1::Receipt {
            issue: Some(v1::Issue {
                code: Some(v1::IssueCode::GateBlocked as i32),
                ..Default::default()
            }),
            ..receipt(v1::ReceiptPhase::Rejected)
        };
        answer(host, rejected);
    });
    h.click(BUTTON);
    h.redraw();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error.as_deref(), Some("Reconcile: blocked"));
    });

    // Dismissing the refusal strip clears its own shared error.
    h.click("plan-reconcile-dismiss");
    h.redraw();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
    });

    // Dismissing the strip does not clear an unrelated error.
    h.click(BUTTON);
    h.redraw();
    h.session.update(&mut h.vcx, |s, _| {
        s.set_last_error_for_test(Some("unrelated error".into()));
    });
    h.click("plan-reconcile-dismiss");
    h.redraw();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error.as_deref(), Some("unrelated error"));
    });

    // Even if local state was dropped (e.g. visiting another mission), a successful retry clears the owned error.
    h.click(BUTTON);
    h.redraw();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error.as_deref(), Some("Reconcile: blocked"));
    });
    h.change(|s| s.active_mission_id = MISSION_SEARCH.to_owned());
    h.redraw();
    h.change(|s| s.active_mission_id = MISSION_LIVE.to_owned());
    h.redraw();
    answer(&h.scripts, receipt(v1::ReceiptPhase::Accepted));
    h.click(BUTTON);
    h.redraw();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
    });
    h.close();
}
