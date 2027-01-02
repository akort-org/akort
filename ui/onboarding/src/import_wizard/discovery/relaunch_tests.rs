//! The app closed during a preview: its outcome is settled before anything is previewed again.

use super::previews::{DEADLINE, held_preview, on_disk};
use super::*;

fn drive(live: &Live, cx: &mut TestAppContext) {
    live.scan_finds(cx, on_disk(), |cx| live.drive(cx));
}

fn retry(live: &Live, cx: &mut TestAppContext) -> [DiscoveryStatus; 4] {
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    statuses(&live.settle(cx))
}

/// A relaunched app whose first preview made its manifest, but whose receipt the outbox did not get.
fn landed(cx: &mut TestAppContext) -> Live {
    let (first, gate) = held_preview(cx);
    first.host.loses_answers.store(true, Ordering::SeqCst);
    first.refuse(&[RECEIPT]);
    gate.add_permits(1);
    let live = first.relaunch(cx);
    live.host.loses_answers.store(false, Ordering::SeqCst);
    let sent = live.host.previews.lock()[0].clone();
    live.rt
        .block_on(live.client.preview_import(sent))
        .expect("it landed");
    assert_eq!(live.hosted(), 1);
    live
}

#[gpui::test]
fn a_preview_the_host_never_got_cannot_import_any_more(cx: &mut TestAppContext) {
    let (first, gate) = held_preview(cx);
    let live = first.relaunch(cx);
    live.unhold("codex");
    drive(&live, cx);
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    assert_eq!((live.count("withdrawn"), live.count("codex")), (1, 1));

    gate.add_permits(1);
    first.pump(cx);
    assert_eq!(live.hosted(), 1, "the straggler is refused");
    assert_eq!(retry(&live, cx)[3], Done);
    assert_eq!((live.count("withdrawn"), live.count("codex")), (1, 1));
    assert_eq!(live.relaunch(cx).hosted(), 1);
}

#[gpui::test]
fn a_preview_that_landed_is_found_and_not_repeated(cx: &mut TestAppContext) {
    let live = landed(cx);
    live.refuse(&[]);
    drive(&live, cx);
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    assert_eq!((live.count("withdrawn"), live.count("codex")), (0, 0));
    assert_eq!((live.hosted(), live.manifests(cx)), (1, 1));
}

#[gpui::test]
fn a_preview_that_lands_while_it_is_withdrawn_is_found(cx: &mut TestAppContext) {
    let (first, straggler) = held_preview(cx);
    let live = first.relaunch(cx);
    let gate = live.hold("withdrawn");
    drive(&live, cx);
    live.wait_for(cx, "withdrawn", 1);
    straggler.add_permits(1);
    first.pump(cx);
    assert_eq!((live.hosted(), live.count(LISTS)), (1, 0));
    gate.add_permits(1);
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    assert_eq!((live.hosted(), live.count("codex")), (1, 0));
}

#[gpui::test]
fn an_unresolved_preview_fails_what_no_import_covers(cx: &mut TestAppContext) {
    let both = || found(&[T3Code, Codex], &["a"]);
    let first = Live::open(cx);
    first.seed(T3Code);
    first.seed(Codex);
    let _straggler = first.hold("codex");
    first.scan_finds(cx, both(), |cx| first.drive(cx));
    first.wait_for(cx, "codex", 1);
    let live = first.relaunch(cx);
    live.unhold("codex");
    live.refuse(&[RECEIPT, "withdrawn"]);
    live.scan_finds(cx, both(), |cx| live.drive(cx));
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Done, Done, NotFound, Failed]);
    live.preview(cx, Codex);
    let refusal = live.error(cx).expect("a reason");
    assert!(refusal.contains("no answer yet"), "{refusal}");
    assert_eq!(live.count("codex"), 0);

    live.refuse(&[]);
    live.scan_finds(cx, both(), |cx| live.restart(cx));
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Done, Done, NotFound, Done]);
    assert_eq!((live.count("codex"), live.hosted()), (1, 2));
}

#[gpui::test]
fn a_host_that_does_not_say_holds_discovery_only_until_the_deadline(cx: &mut TestAppContext) {
    let (first, _straggler) = held_preview(cx);
    let gate = first.hold(RECEIPT);
    let live = first.relaunch(cx);
    drive(&live, cx);
    live.wait_for(cx, RECEIPT, 1);
    assert_eq!(live.count(LISTS), 0, "its import may still come");
    cx.executor().advance_clock(DEADLINE);
    assert_eq!(
        statuses(&live.settle(cx)),
        [Done, NotFound, NotFound, Failed]
    );
    assert_eq!(live.selected(cx), ["/repos/a"]);

    assert_eq!(retry(&live, cx)[3], Failed);
    assert_eq!(live.count(RECEIPT), 1, "one question at a time");
    live.unhold("codex");
    live.scan_finds(cx, on_disk(), |cx| {
        let listed = live.count(LISTS);
        live.restart(cx);
        live.wait_for(cx, LISTS, listed + 1);
        live.pump(cx);
        // The withdrawal looks once more before it is sent.
        gate.add_permits(1);
        live.unhold(RECEIPT);
        live.wait_for(cx, "withdrawn", 1);
        live.pump(cx);
    });
    let late = statuses(&live.settle(cx))[3];
    assert_eq!((late, live.count("codex")), (Failed, 0), "listed too early");
    assert_eq!(retry(&live, cx)[3], Done);
    assert_eq!((live.count("codex"), live.hosted()), (1, 1));
}
