//! Notes and decisions that the backend answers late, once, or not at all.

use std::sync::atomic::Ordering;
use std::time::Duration;

use akort_client::shadow::atlas::NODE_MAP_VIEW;
use akort_gpui::views::design_inspector::{pin_block, select_node, trigger_approve};
use gpui::{TestAppContext, point, px};
use tokio::sync::oneshot;

use super::bench::{
    Bench, CANVAS, FEEDBACK_INPUT, PIN_INPUT, first_design, key_of, second_design, version,
};

const WAITING: &str = "Still waiting for a reply…";

fn write_note(bench: &mut Bench<'_>) {
    bench.click("design-pin-mode");
    bench.click(CANVAS);
    bench.write(PIN_INPUT, "Make this larger");
}

fn hold_next(bench: &Bench<'_>) -> oneshot::Sender<()> {
    let (release, held) = oneshot::channel();
    *bench.client.state.hold_next.lock() = Some(held);
    release
}

fn sent_ids(bench: &Bench<'_>) -> Vec<String> {
    bench.client.state.sent.lock().clone()
}

fn pass_a_minute(bench: &mut Bench<'_>) {
    bench.vcx.executor().advance_clock(Duration::from_secs(61));
    bench.draw();
}

#[gpui::test]
fn a_late_note_and_its_retry_are_one_note(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    write_note(&mut bench);
    let release = hold_next(&bench);
    bench.click("design-pin-send");
    bench.settle();
    assert_eq!(sent_ids(&bench).len(), 1);

    pass_a_minute(&mut bench);
    assert_eq!(bench.status(), WAITING);
    let blocked = bench.session.read_with(bench.vcx, pin_block);
    assert_eq!(blocked, Some("Sending your note"), "never released");
    assert_eq!(bench.text(PIN_INPUT), "Make this larger");
    bench.click("design-pin-send");
    bench.settle();
    release.send(()).expect("the first try still waits");
    bench.until("the note to be answered", |bench| {
        bench.ui(|ui| ui.sending_pins.is_empty())
    });
    let ids = sent_ids(&bench);
    assert!(ids.len() == 2 && ids[0] == ids[1], "{ids:?}");
    assert_eq!(bench.sent_pins().len(), 1);
    assert_eq!(bench.text(PIN_INPUT), "");
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), None);
}

fn change_the_note_while_it_is_sent(cx: &mut TestAppContext, change: impl FnOnce(&mut Bench<'_>)) {
    let mut bench = Bench::reviewing(cx, &first_design());
    write_note(&mut bench);
    let before = (bench.ui(|ui| ui.pending_pin.clone()), bench.text(PIN_INPUT));
    let release = hold_next(&bench);
    bench.click("design-pin-send");
    bench.settle();
    change(&mut bench);
    let changed = (bench.ui(|ui| ui.pending_pin.clone()), bench.text(PIN_INPUT));
    assert!(changed.0.is_some() && changed != before);
    release.send(()).expect("the note still waits");
    bench.until("the note to be answered", |bench| {
        bench.ui(|ui| ui.sending_pins.is_empty())
    });
    assert_eq!(bench.sent_pins().len(), 1);
    let kept = (bench.ui(|ui| ui.pending_pin.clone()), bench.text(PIN_INPUT));
    assert_eq!(kept, changed);
}

#[gpui::test]
fn an_accepted_note_stays_when_it_was_moved_meanwhile(cx: &mut TestAppContext) {
    change_the_note_while_it_is_sent(cx, |bench| {
        let center = bench.bounds(CANVAS).center();
        bench.click_at(point(center.x - px(30.0), center.y - px(20.0)));
    });
}

#[gpui::test]
fn an_accepted_note_stays_when_it_was_rewritten_meanwhile(cx: &mut TestAppContext) {
    change_the_note_while_it_is_sent(cx, |bench| {
        bench.write(PIN_INPUT, "Make this much larger");
    });
}

fn retry_an_unanswered_decision(cx: &mut TestAppContext, decide: impl FnOnce(&mut Bench<'_>)) {
    let mut bench = Bench::reviewing(cx, &first_design());
    let release = hold_next(&bench);
    decide(&mut bench);
    bench.settle();
    pass_a_minute(&mut bench);
    assert_eq!(bench.status(), WAITING);
    let key = key_of(&version(1, &first_design()));
    let second = bench.on_session(|s, cx| trigger_approve(s, &key, cx));
    assert_eq!(second, Err(WAITING));

    bench.on_session(|_, cx| {
        select_node(None, cx);
        select_node(Some(NODE_MAP_VIEW.to_owned()), cx);
    });
    bench.until_drawn();
    assert!(!bench.ui(|ui| ui.pending_decisions.is_empty()), "kept");

    bench.click("design-decision-retry");
    bench.settle();
    release.send(()).expect("the first try still waits");
    bench.until("the decision to be answered", |bench| {
        bench.ui(|ui| ui.pending_decisions.is_empty())
    });
    let ids = sent_ids(&bench);
    assert!(ids.len() == 2 && ids[0] == ids[1], "{ids:?}");
}

#[gpui::test]
fn an_unanswered_approval_is_retried_never_repeated(cx: &mut TestAppContext) {
    retry_an_unanswered_decision(cx, |bench| bench.click("design-approve"));
}

#[gpui::test]
fn an_unanswered_change_request_is_retried_never_repeated(cx: &mut TestAppContext) {
    retry_an_unanswered_decision(cx, |bench| {
        bench.click("design-revise");
        bench.write(FEEDBACK_INPUT, "Tighten the padding");
        bench.click("design-gate-submit");
    });
}

/// Sends a change request that is accepted only after version 2 arrived.
fn accept_a_change_request_late(cx: &mut TestAppContext, carried: bool) {
    let mut bench = Bench::reviewing(cx, &first_design());
    let accept = &bench.client.state.accept_revisions;
    accept.store(true, Ordering::SeqCst);
    bench.click("design-revise");
    bench.write(FEEDBACK_INPUT, "Tighten the padding");
    let release = hold_next(&bench);
    bench.click("design-gate-submit");
    bench.settle();
    if carried {
        bench.client.serve(&second_design());
        bench.arrive(version(2, &second_design()));
        bench.click("design-review-newer");
        bench.until_drawn();
        bench.click("design-confirm-feedback");
    } else {
        bench.arrive(version(2, &first_design()));
    }
    release.send(()).expect("the request still waits");
    bench.until("the request to be answered", |bench| {
        bench.ui(|ui| ui.pending_decisions.is_empty())
    });
    assert_eq!(bench.revisions().len(), 1);
    let kept = if carried { "Tighten the padding" } else { "" };
    assert_eq!(bench.text(FEEDBACK_INPUT), kept);
    let written_for = bench.ui(|ui| ui.feedback_artifact.as_ref().map(|key| key.revision));
    assert_eq!(written_for, carried.then_some(2));
}

#[gpui::test]
fn an_accepted_change_request_keeps_the_text_carried_to_a_newer_revision(cx: &mut TestAppContext) {
    accept_a_change_request_late(cx, true);
}

#[gpui::test]
fn an_accepted_change_request_clears_the_text_after_a_mere_renumbering(cx: &mut TestAppContext) {
    accept_a_change_request_late(cx, false);
}
