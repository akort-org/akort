//! Which steps the inspector lists, what another mission shows, and the findings of a design under review.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_client::shadow::atlas::{MISSION_LIVE, MISSION_SEARCH, NODE_MAP_VIEW};
use akort_client::{DesignGateNeed, StoreSnapshot, v1};
use akort_design_host::DesignBundle;
use akort_gpui::views::design_inspector::{ArtifactFetchState, select_node};
use akort_ui_session::design_gates;
use gpui::{Modifiers, ScrollDelta, ScrollEvent, TestAppContext, point, px, size};

use super::bench::{Bench, CANVAS, Surface, first_design};

const STRIP: &str = "design-steps";
const CHIPS: [&str; 9] = [
    "design-node-step-0",
    "design-node-step-1",
    "design-node-step-2",
    "design-node-step-3",
    "design-node-step-4",
    "design-node-step-5",
    "design-node-step-6",
    "design-node-step-7",
    "design-node-step-8",
];

fn blocked_in(mission_id: &str) -> DesignGateNeed {
    DesignGateNeed {
        mission_id: mission_id.to_owned(),
        required: true,
        block: Some(v1::DesignGateBlock::NoDesign),
        unverified: false,
        ui_scopes: vec!["src/App.tsx".to_owned()],
        step_changed: false,
    }
}

/// Goes to another mission with nine steps that wait for a design.
fn switch_to_search(bench: &mut Bench<'_>) {
    bench.on_session(|s, cx| {
        let mut needs = (*s.snapshot.design_gate_needs).clone();
        needs.insert(NODE_MAP_VIEW.to_owned(), blocked_in(MISSION_LIVE));
        for n in 0..CHIPS.len() {
            needs.insert(format!("step-{n}"), blocked_in(MISSION_SEARCH));
        }
        s.snapshot = Arc::new(StoreSnapshot {
            design_gate_needs: Arc::new(needs),
            ..(*s.snapshot).clone()
        });
        s.active_mission_id = MISSION_SEARCH.to_owned();
        cx.notify();
    });
    bench.draw();
}

fn selected(bench: &mut Bench<'_>) -> Option<String> {
    bench.ui(|ui| ui.selected_node_id.clone())
}

#[gpui::test]
fn another_mission_shows_and_fetches_nothing_of_the_last_one(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    bench.click("design-revise");
    let fetched = bench.client.state.fetches.lock().len();

    switch_to_search(&mut bench);
    bench.settle();
    assert_eq!(selected(&mut bench).as_deref(), Some("step-0"));
    assert!(!bench.has(CANVAS) && !bench.has("design-node-node-map-view"));
    assert!(bench.has("design-attach") && !bench.has("design-approve"));
    let is_idle = bench.ui(|ui| matches!(ui.fetch_state, ArtifactFetchState::Idle));
    assert!(is_idle && bench.ui(|ui| ui.displayed.is_none() && ui.feedback_mode.is_none()));
    assert_eq!(bench.client.state.fetches.lock().len(), fetched);
}

#[gpui::test]
fn every_one_of_nine_steps_can_be_reached(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    switch_to_search(&mut bench);
    bench.vcx.simulate_resize(size(px(360.0), px(800.0)));
    bench.draw();
    for (n, chip) in CHIPS.into_iter().enumerate() {
        for _ in 0..CHIPS.len() {
            let (strip, at) = (bench.bounds(STRIP), bench.bounds(chip).center());
            if strip.contains(&at) {
                break;
            }
            bench.vcx.simulate_event(ScrollEvent {
                position: strip.center(),
                delta: ScrollDelta::Pixels(point(px(0.0), strip.center().y - at.y)),
                modifiers: Modifiers::none(),
                ..Default::default()
            });
            bench.draw();
        }
        bench.click(chip);
        assert_eq!(selected(&mut bench), Some(format!("step-{n}")));
    }
}

#[gpui::test]
fn a_list_that_cannot_be_read_says_so_and_can_be_retried(cx: &mut TestAppContext) {
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.on_session(|_, cx| select_node(None, cx));
    bench.settle();
    assert!(bench.has("design-nothing-open") && !bench.has("design-list-retry"));

    let mission_id = bench.mission_id.clone();
    let client = Arc::clone(&bench.client);
    client.state.refuse_gates.store(true, Ordering::SeqCst);
    bench.on_session(|_, cx| design_gates::reload(&mission_id, cx));
    bench.until("the list to fail", |bench| bench.has("design-list-retry"));

    client.state.refuse_gates.store(false, Ordering::SeqCst);
    bench.click("design-list-retry");
    bench.until("the list to be read", |bench| {
        !bench.has("design-list-retry")
    });
    assert!(bench.has("design-nothing-open"));
}

#[gpui::test]
fn a_lint_error_is_listed_and_does_not_stop_the_approval(cx: &mut TestAppContext) {
    let source = concat!(
        "design \"Faint\" version=1 {\n",
        "artboard \"Home\" id=\"home\" w=400 h=300 layout=none fill=#ffffff {\n",
        "text \"Too faint\" id=\"faint\" x=8 y=8 w=120 h=24 size=16 color=#eeeeee\n}\n}\n",
    );
    let design = DesignBundle::inline(source).expect("a small design fits");
    let mut bench = Bench::reviewing(cx, &design);
    bench.until("the checks to answer", |bench| {
        bench.ui(|ui| ui.document_report.is_some())
    });
    bench.draw();
    assert!(bench.has("design-finding-error"));
    assert!(!bench.has("design-checks-retry"));
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(1, design.digest())]);
}
