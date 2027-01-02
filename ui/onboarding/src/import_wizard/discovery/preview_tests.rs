//! No source gets a second manifest, whenever the outcome of its first preview becomes known.

use super::*;

pub(super) const DEADLINE: Duration = Duration::from_secs(120);
pub(super) const SECOND: Duration = Duration::from_secs(1);

pub(super) fn on_disk() -> LocalDiscovery {
    found(&[Codex], &["a"])
}

/// A session whose preview of Codex is held on its way to the host.
pub(super) fn held_preview(cx: &mut TestAppContext) -> (Live, Arc<Semaphore>) {
    let live = Live::open(cx);
    live.seed(Codex);
    let gate = live.hold("codex");
    live.scan_finds(cx, on_disk(), |cx| live.drive(cx));
    live.wait_for(cx, "codex", 1);
    (live, gate)
}

pub(super) fn overdue_preview(cx: &mut TestAppContext) -> (Live, Arc<Semaphore>) {
    let (live, gate) = held_preview(cx);
    cx.executor().advance_clock(DEADLINE - SECOND);
    live.pump(cx);
    assert!(live.summary(cx).scanning, "a slow import is not a failure");
    cx.executor().advance_clock(SECOND);
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Done, NotFound, NotFound, Failed]);
    assert_eq!(live.selected(cx), ["/repos/a"]);
    (live, gate)
}

/// Retries and expects one manifest, however often the same request was `sent`.
fn retry_finds_it(live: &Live, cx: &mut TestAppContext, sent: usize) {
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    assert_eq!((live.count("codex"), live.manifests(cx)), (sent, 1));
}

#[gpui::test]
fn a_late_import_that_lands_before_the_retry_lists_is_found(cx: &mut TestAppContext) {
    let (live, gate) = overdue_preview(cx);
    gate.add_permits(1);
    live.pump(cx);
    assert_eq!(statuses(&live.summary(cx))[3], Failed, "until a retry");
    retry_finds_it(&live, cx, 1);
}

#[gpui::test]
fn a_late_import_that_lands_after_the_retry_listed_is_not_previewed_again(cx: &mut TestAppContext) {
    let (live, gate) = overdue_preview(cx);
    live.scan_finds(cx, on_disk(), |cx| {
        let listed = live.count(LISTS);
        live.restart(cx);
        live.wait_for(cx, LISTS, listed + 1);
        live.pump(cx);
        gate.add_permits(1);
        live.pump(cx);
        assert!(live.update(cx, |_, cx| run_mut(cx).sources[2]) == DiscoveryStatus::Pending);
    });
    assert_eq!(
        statuses(&live.settle(cx)),
        [Done, NotFound, NotFound, Failed]
    );
    assert_eq!(live.count("codex"), 1);
    retry_finds_it(&live, cx, 1);
}

#[gpui::test]
fn a_retry_past_the_deadline_neither_waits_nor_previews(cx: &mut TestAppContext) {
    let (live, gate) = overdue_preview(cx);
    live.seed(ClaudeCode);
    let both = || found(&[Codex, ClaudeCode], &["b"]);
    for _ in 0..2 {
        live.scan_finds(cx, both(), |cx| live.restart(cx));
        let summary = live.settle(cx);
        assert_eq!(statuses(&summary), [Done, NotFound, Done, Failed]);
        assert_eq!(live.selected(cx), ["/repos/b"]);
        assert_eq!((live.count("codex"), live.count("claude_code")), (1, 1));
    }
    assert_eq!(
        (live.count(RECEIPT), live.count("withdrawn")),
        (0, 0),
        "a preview of its own is no stray"
    );
    gate.add_permits(1);
    live.pump(cx);
    live.scan_finds(cx, both(), |cx| live.restart(cx));
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    assert_eq!((live.count("codex"), live.manifests(cx)), (1, 2));
}

#[gpui::test]
fn a_retry_waits_for_a_running_preview_only_until_its_deadline(cx: &mut TestAppContext) {
    let (live, _gate) = held_preview(cx);
    let listed = live.count(LISTS);
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    cx.executor().advance_clock(DEADLINE - SECOND);
    live.pump(cx);
    assert_eq!(live.count(LISTS), listed, "its manifest may still come");
    assert!(live.summary(cx).scanning);

    cx.executor().advance_clock(SECOND);
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Done, NotFound, NotFound, Failed]);
    assert_eq!((live.count(LISTS), live.count("codex")), (listed + 1, 1));
}

#[gpui::test]
fn an_import_whose_answer_was_lost_is_found_by_the_retry(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.seed(Codex);
    live.host.loses_answers.store(true, Ordering::SeqCst);
    live.host.hides_receipts.store(true, Ordering::SeqCst);
    live.refuse(&[RECEIPT]);
    live.scan_finds(cx, on_disk(), |cx| live.drive(cx));
    assert_eq!(statuses(&live.settle(cx))[3], Failed);

    live.refuse(&[]);
    retry_finds_it(&live, cx, 1);
}

/// The first request may still be on its way when the retry lists, so listing alone proves nothing.
#[gpui::test]
fn a_preview_without_an_answer_is_repeated_not_replaced(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.seed(Codex);
    live.refuse(&["codex"]);
    live.scan_finds(cx, on_disk(), |cx| live.drive(cx));
    assert_eq!(statuses(&live.settle(cx))[3], Failed);

    live.refuse(&[]);
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    let sent = live.host.previews.lock().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1], "the same command");
    let straggler = live.client.preview_import(sent[0].clone());
    live.rt.block_on(straggler).expect("the host replays it");

    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    assert_eq!((live.count("codex"), live.manifests(cx)), (2, 1));
}
