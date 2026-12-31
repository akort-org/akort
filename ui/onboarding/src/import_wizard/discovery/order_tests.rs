//! T3 Code is previewed first, and whatever becomes of its preview, the other sources follow.

use super::previews::DEADLINE;
use super::*;
use DiscoveryStatus::{Pending, Scanning};

fn all() -> LocalDiscovery {
    found(&[ClaudeCode, Codex, T3Code], &["a"])
}

fn open(cx: &mut TestAppContext, seeded: &[ImportSourceKind]) -> Live {
    let live = Live::open(cx);
    for kind in seeded {
        live.seed(*kind);
    }
    live
}

/// How often T3 Code, Claude Code and Codex were previewed.
fn previewed(live: &Live) -> [usize; 3] {
    ["t3_code", "claude_code", "codex"].map(|kind| live.count(kind))
}

fn refresh(live: &Live, cx: &mut TestAppContext) -> [DiscoveryStatus; 4] {
    live.scan_finds(cx, all(), |cx| live.restart(cx));
    statuses(&live.settle(cx))
}

/// A session whose preview of T3 Code is held on its way to the host.
fn held_t3(cx: &mut TestAppContext) -> (Live, Arc<Semaphore>) {
    let live = open(cx, &[T3Code, ClaudeCode, Codex]);
    let gate = live.hold("t3_code");
    live.scan_finds(cx, all(), |cx| live.drive(cx));
    live.wait_for(cx, "t3_code", 1);
    (live, gate)
}

fn stays_held(live: &Live, cx: &mut TestAppContext) {
    for _ in 0..5 {
        live.drive(cx);
        live.pump(cx);
        let now = statuses(&live.summary(cx));
        assert_eq!(now, [Done, Scanning, Pending, Pending]);
        assert_eq!(previewed(live), [1, 0, 0]);
    }
}

#[gpui::test]
fn the_other_sources_are_previewed_after_the_import_of_t3_code_is_read(cx: &mut TestAppContext) {
    let (live, gate) = held_t3(cx);
    stays_held(&live, cx);
    let items = live.hold(ITEMS);
    gate.add_permits(1);
    live.wait_for(cx, ITEMS, 1);
    stays_held(&live, cx);

    items.add_permits(9);
    assert_eq!(statuses(&live.settle(cx)), [Done; 4]);
    assert_eq!(previewed(&live), [1, 1, 1]);
    let sent = live.host.previews.lock().clone();
    let first = sent[0].source_ref.as_ref().expect("a source");
    assert_eq!(first.kind, "t3_code");
}

#[gpui::test]
fn a_failed_preview_of_t3_code_does_not_hold_the_others(cx: &mut TestAppContext) {
    for refused in ["", "t3_code", ITEMS] {
        let is_unread = refused == ITEMS;
        let live = open(cx, &[ClaudeCode, Codex]);
        if is_unread {
            live.seed(T3Code);
        }
        live.refuse(&[refused]);
        live.scan_finds(cx, all(), |cx| live.drive(cx));
        let other = if is_unread { Failed } else { Done };
        let now = statuses(&live.settle(cx));
        assert_eq!(now, [Done, Failed, other, other], "{refused}");
        assert_eq!(previewed(&live), [1, 1, 1], "{refused}");
    }
}

#[gpui::test]
fn t3_code_past_its_deadline_lets_the_others_go_on(cx: &mut TestAppContext) {
    let (live, gate) = held_t3(cx);
    live.pump(cx);
    cx.executor().advance_clock(DEADLINE);
    assert_eq!(statuses(&live.settle(cx)), [Done, Failed, Done, Done]);
    assert_eq!(previewed(&live), [1, 1, 1]);

    let again = refresh(&live, cx);
    assert_eq!(again, [Done, Failed, Done, Done], "it still runs");
    gate.add_permits(1);
    live.pump(cx);
    assert_eq!(refresh(&live, cx), [Done; 4]);
    assert_eq!((previewed(&live), live.hosted()), ([1, 1, 1], 3));
}

#[gpui::test]
fn an_absent_or_covered_t3_code_needs_no_wait(cx: &mut TestAppContext) {
    let live = open(cx, &[ClaudeCode, Codex]);
    live.scan_finds(cx, found(&[ClaudeCode, Codex], &[]), |cx| live.drive(cx));
    assert_eq!(statuses(&live.settle(cx)), [Done, NotFound, Done, Done]);

    let live = open(cx, &[T3Code, ClaudeCode, Codex]);
    live.scan_finds(cx, found(&[T3Code], &[]), |cx| live.drive(cx));
    assert_eq!(statuses(&live.settle(cx)), [Done, Done, NotFound, NotFound]);
    assert_eq!(refresh(&live, cx), [Done; 4]);
    assert_eq!(previewed(&live), [1, 1, 1]);
}

#[gpui::test]
fn a_refresh_while_t3_code_is_held_settles_every_source_once(cx: &mut TestAppContext) {
    let (live, gate) = held_t3(cx);
    live.scan_finds(cx, all(), |cx| live.restart(cx));
    live.pump(cx);
    assert!(live.summary(cx).scanning);
    assert_eq!(previewed(&live), [1, 0, 0]);
    gate.add_permits(1);
    assert_eq!(statuses(&live.settle(cx)), [Done; 4]);
    assert_eq!((previewed(&live), live.hosted()), ([1, 1, 1], 3));
}

#[gpui::test]
fn an_unanswered_preview_of_t3_code_is_sent_again_first(cx: &mut TestAppContext) {
    let live = open(cx, &[T3Code]);
    live.refuse(&["t3_code"]);
    live.scan_finds(cx, found(&[T3Code], &[]), |cx| live.drive(cx));
    assert_eq!(statuses(&live.settle(cx))[1], Failed);

    live.seed(ClaudeCode);
    live.seed(Codex);
    live.refuse(&[]);
    assert_eq!(refresh(&live, cx), [Done; 4]);
    let sent = live.host.previews.lock().clone();
    assert_eq!(sent[0], sent[1], "the same command");
    assert_eq!((previewed(&live), live.hosted()), ([2, 1, 1], 3));
}
