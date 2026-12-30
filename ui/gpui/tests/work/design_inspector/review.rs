//! Decisions, notes and feedback stay bound to the revision the owner has on screen.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use akort_gpui::views::design_inspector::{confirm_feedback, pin_block, trigger_approve};
use gpui::{TestAppContext, point, px};

use super::bench::{
    Bench, CANVAS, FEEDBACK_INPUT, PIN_INPUT, first_design, key_of, second_design, version,
};

#[gpui::test]
fn a_newer_revision_is_offered_and_must_be_reviewed_before_approval(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    bench.client.serve(&second_design());
    assert!(!bench.has("design-review-newer"));

    bench.arrive(version(2, &second_design()));
    assert!(bench.has("design-review-newer"));
    let shown = bench.ui(|ui| ui.displayed.clone()).expect("design shown");
    assert_eq!(shown.key.revision, 1, "the inspected version stays put");
    bench.click("design-approve");
    bench.click("design-revise");
    assert_eq!(bench.approvals(), []);
    assert_eq!(bench.ui(|ui| ui.feedback_mode), None);
    let unseen = key_of(&version(2, &second_design()));
    let direct = bench.on_session(|s, cx| trigger_approve(s, &unseen, cx));
    assert_eq!(direct, Err("Open this version first"));

    bench.click("design-review-newer");
    bench.click("design-approve");
    assert_eq!(bench.approvals(), [], "version 2 is still loading");
    bench.until_drawn();
    assert!(!bench.has("design-review-newer"));
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(2, second_design().digest())]);
}

#[gpui::test]
fn a_note_placed_on_an_older_revision_is_kept_but_not_sent(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    bench.client.serve(&second_design());
    bench.click("design-pin-mode");
    bench.click(CANVAS);
    bench.write(PIN_INPUT, "Make this larger");
    assert_eq!(
        bench.ui(|ui| ui.pending_pin.as_ref().map(|pin| pin.artifact.revision)),
        Some(1)
    );

    bench.arrive(version(2, &second_design()));
    bench.click("design-pin-send");
    bench.click("design-review-newer");
    bench.until_drawn();
    bench.click("design-pin-send");
    bench.settle();
    assert_eq!(bench.sent_pins(), Vec::<String>::new());
    assert_eq!(bench.text(PIN_INPUT), "Make this larger");
    let blocked = bench.session.read_with(bench.vcx, pin_block);
    assert_eq!(
        blocked,
        Some("This note belongs to an older version. Place it again on the latest one")
    );

    let canvas = bench.bounds(CANVAS);
    bench.click_at(point(canvas.center().x, canvas.center().y + px(4.0)));
    bench.click("design-pin-send");
    bench.settle();
    let sent = bench.sent_pins();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].contains("rev=2"), "{sent:?}");
    assert!(!sent[0].contains(&first_design().digest()), "{sent:?}");
    assert_eq!(bench.text(PIN_INPUT), "");
}

#[gpui::test]
fn a_refused_note_stays_placed_and_written_and_is_sent_once(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    bench.click("design-pin-mode");
    bench.click(CANVAS);
    bench.write(PIN_INPUT, "Make this larger");
    let placed = bench.ui(|ui| ui.pending_pin.clone());
    assert!(placed.is_some());

    let client = Arc::clone(&bench.client);
    let state = &client.state;
    state.refuse_messages.store(true, Ordering::SeqCst);
    bench.click("design-pin-send");
    bench.click("design-pin-send");
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), placed);
    assert_eq!(bench.text(PIN_INPUT), "Make this larger");
    bench.click("design-inspect-mode");
    bench.settle();
    assert_eq!(state.messages.load(Ordering::SeqCst), 1, "sent once");
    assert_eq!(
        bench.ui(|ui| (ui.pin_mode, ui.pending_pin.clone())),
        (true, placed)
    );
    assert_eq!(bench.text(PIN_INPUT), "Make this larger");
    let status = bench.status();
    assert!(
        status.contains("not sent") && status.contains("already ended"),
        "{status}"
    );

    state.refuse_messages.store(false, Ordering::SeqCst);
    bench.click("design-pin-send");
    bench.settle();
    assert_eq!(state.messages.load(Ordering::SeqCst), 2);
    assert_eq!(bench.sent_pins().len(), 1);
    assert_eq!(bench.ui(|ui| ui.pending_pin.clone()), None);
    assert_eq!(bench.text(PIN_INPUT), "");
}

#[gpui::test]
fn a_change_request_must_be_confirmed_for_a_newer_revision(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    bench.client.serve(&second_design());
    bench.click("design-revise");
    bench.write(FEEDBACK_INPUT, "Tighten the padding");

    bench.arrive(version(2, &second_design()));
    bench.click("design-gate-submit");
    bench.click("design-review-newer");
    bench.until_drawn();
    bench.click("design-gate-submit");
    bench.click("design-gate-cancel");
    bench.click("design-revise");
    bench.click("design-gate-submit");
    bench.settle();
    assert_eq!(bench.revisions(), [], "written for version 1");
    assert_eq!(bench.text(FEEDBACK_INPUT), "Tighten the padding");

    bench.click("design-confirm-feedback");
    assert!(!bench.has("design-confirm-feedback"));
    bench.click("design-gate-submit");
    bench.settle();
    assert_eq!(bench.revisions(), [(2, "Tighten the padding".to_owned())]);
    assert_eq!(
        bench.text(FEEDBACK_INPUT),
        "Tighten the padding",
        "a refused request keeps its text"
    );
}

#[gpui::test]
fn renumbering_the_same_design_keeps_the_review_going(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    bench.click("design-revise");
    let fetched = bench.client.state.fetches.lock().len();
    bench.arrive(version(2, &first_design()));
    assert!(!bench.has("design-review-newer"));
    assert!(bench.has(CANVAS));
    assert_eq!(
        bench.client.state.fetches.lock().len(),
        fetched,
        "same bytes"
    );
    assert_eq!(
        bench.ui(|ui| ui.feedback_artifact.as_ref().map(|key| key.revision)),
        Some(2)
    );
    let confirmed = bench.on_session(|s, cx| confirm_feedback(s, cx));
    assert_eq!(confirmed, Ok(()));
    bench.click("design-gate-cancel");
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(2, first_design().digest())]);
}
