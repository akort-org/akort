//! A skip is about the step that was on screen when its form opened, never about a newer one.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_client::StoreSnapshot;
use akort_client::shadow::atlas::NODE_MAP_VIEW;
use akort_gpui::v1::DesignGateState;
use akort_gpui::views::design_inspector::{trigger_revoke_waiver, trigger_waive};
use gpui::TestAppContext;

use super::bench::{Bench, FEEDBACK_INPUT, first_design, version};

const CHANGED: &str = "The step changed. Check it again";

fn change_step(bench: &mut Bench<'_>, structural_revision: u64) {
    bench.on_session(|s, cx| {
        let mut nodes = (*s.snapshot.plan_nodes).clone();
        let node = nodes.get_mut(NODE_MAP_VIEW).expect("the step is loaded");
        node.structural_revision = structural_revision;
        s.snapshot = Arc::new(StoreSnapshot {
            plan_nodes: Arc::new(nodes),
            ..(*s.snapshot).clone()
        });
        cx.notify();
    });
    bench.draw();
}

fn skipped_at(bench: &Bench<'_>) -> Vec<u64> {
    let waivers = bench.client.state.waivers.lock();
    let revisions = waivers.iter().filter_map(|sent| sent.meta.as_ref());
    revisions.map(|meta| meta.expected_revision).collect()
}

#[gpui::test]
fn a_step_that_changed_while_the_form_was_open_is_not_skipped(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    change_step(&mut bench, 1);
    bench.click("design-waive");
    bench.write(FEEDBACK_INPUT, "Backend-only change");
    assert!(bench.has("design-gate-submit"));

    change_step(&mut bench, 2);
    assert!(!bench.has("design-gate-submit"));
    // What a click on the button of the last frame would do.
    let late = bench.on_session(|s, cx| trigger_waive(s, NODE_MAP_VIEW, 1, "Backend-only", cx));
    assert_eq!(late, Err(CHANGED));
    bench.click("design-gate-check-again");
    bench.settle();
    assert_eq!(skipped_at(&bench), Vec::<u64>::new());
    assert_eq!(bench.ui(|ui| ui.feedback_mode), None, "the form is closed");
    assert_eq!(bench.text(FEEDBACK_INPUT), "Backend-only change");

    // Opened again, the form is about the step as it is now.
    bench.click("design-waive");
    bench.click("design-gate-submit");
    bench.settle();
    assert_eq!(skipped_at(&bench), [2]);
}

#[gpui::test]
fn a_skip_carries_the_revision_that_was_on_screen(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    change_step(&mut bench, 1);
    bench.click("design-waive");
    bench.write(FEEDBACK_INPUT, "Backend-only change");
    bench.click("design-gate-submit");
    change_step(&mut bench, 2);
    bench.settle();
    assert_eq!(skipped_at(&bench), [1]);
}

#[gpui::test]
fn a_skip_is_taken_back_only_for_the_step_on_screen(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    let accept = &bench.client.state.accept_revisions;
    accept.store(true, Ordering::SeqCst);
    bench.arrive_as(version(1, &first_design()), DesignGateState::Waived);
    change_step(&mut bench, 1);
    bench.click("design-revoke-waiver");
    bench.write(FEEDBACK_INPUT, "It has a view after all");
    change_step(&mut bench, 2);
    let late = bench.on_session(|s, cx| trigger_revoke_waiver(s, NODE_MAP_VIEW, 1, "why", cx));
    assert_eq!(late, Err(CHANGED));
    assert!(bench.has("design-gate-check-again") && !bench.has("design-gate-submit"));
    bench.settle();
    assert_eq!(bench.revisions(), []);
}
