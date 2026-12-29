//! Failed reads: what they mean for each source, and that nothing appears after the reveal.

use super::*;

fn shown_items(live: &Live, cx: &mut TestAppContext) -> usize {
    live.update(cx, |s, _| s.snapshot.import_items.len())
}

#[gpui::test]
fn an_import_that_was_made_but_not_read_stays_hidden_until_a_retry(cx: &mut TestAppContext) {
    for failing in [(LISTS, 1), (ITEMS, 0)] {
        let live = Live::open(cx);
        live.seed(Codex);
        *live.host.failing_after.lock() = Some(failing);
        live.scan_finds(cx, found(&[Codex], &["a"]), |cx| live.drive(cx));
        let summary = live.settle(cx);
        assert_eq!(statuses(&summary), [Done, NotFound, NotFound, Failed]);
        assert_eq!(live.count("codex"), 1);

        *live.host.failing_after.lock() = None;
        live.update(cx, |s, cx| s.refresh_imports(cx));
        live.pump(cx);
        assert_eq!(live.manifests(cx), 1, "its manifest is known by now");
        let asked = live.count(ITEMS);
        for _ in 0..3 {
            live.drive(cx);
            live.pump(cx);
        }
        assert_eq!((live.count(ITEMS), shown_items(&live, cx)), (asked, 0));
        assert_eq!(live.summary(cx).total_discovered, 1, "no late card");
        assert_eq!(live.selected(cx), ["/repos/a"]);

        live.scan_finds(cx, found(&[Codex], &["a"]), |cx| live.restart(cx));
        assert_eq!(statuses(&live.settle(cx))[3], Done);
        assert_eq!(shown_items(&live, cx), 1);
        assert_eq!((live.count("codex"), live.manifests(cx)), (1, 1));
    }
}

#[gpui::test]
fn a_list_that_stopped_early_previews_nothing_it_may_lack(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.seed(T3Code);
    live.scan_finds(cx, found(&[T3Code], &[]), |cx| live.drive(cx));
    assert_eq!(statuses(&live.settle(cx))[1], Done);

    live.seed(Codex);
    live.host.caps_lists.store(true, Ordering::SeqCst);
    let both = || found(&[T3Code, Codex], &["a"]);
    let items = live.count(ITEMS);
    live.scan_finds(cx, both(), |cx| live.restart(cx));
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Done, Done, NotFound, Failed]);
    assert_eq!((live.count("t3_code"), live.count("codex")), (1, 0));
    assert_eq!(live.count(ITEMS), items + 1, "the listed import is read");
    assert_eq!(shown_items(&live, cx), 1);

    live.host.caps_lists.store(false, Ordering::SeqCst);
    live.scan_finds(cx, both(), |cx| live.restart(cx));
    assert_eq!(statuses(&live.settle(cx)), [Done, Done, NotFound, Done]);
}

#[gpui::test]
fn an_unreadable_root_or_source_fails_alone(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.seed(Codex);
    let on_disk = LocalDiscovery {
        failed_sources: vec![ClaudeCode],
        is_repos_incomplete: true,
        ..found(&[Codex], &["a"])
    };
    live.scan_finds(cx, on_disk, |cx| live.drive(cx));
    let summary = live.settle(cx);
    assert_eq!(statuses(&summary), [Failed, NotFound, Failed, Done]);
    assert_eq!(
        summary.discovery.failed_labels(),
        ["Local repos", "Claude Code"]
    );
    assert_eq!(live.selected(cx), ["/repos/a"]);
}

#[gpui::test]
fn no_rescan_starts_while_an_import_runs(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.scan_finds(cx, found(&[], &["a"]), |cx| live.drive(cx));
    live.settle(cx);
    let listed = live.count(LISTS);
    let set_phase = |cx: &mut TestAppContext, phase| {
        live.update(cx, |s, _| s.onboarding_workspaces_batch.phase = phase);
    };
    set_phase(cx, OnboardingBatchPhase::Running);
    live.restart(cx);
    assert!(!live.summary(cx).scanning);
    live.pump(cx);
    assert_eq!(live.count(LISTS), listed);
    assert_eq!(live.selected(cx), ["/repos/a"]);

    set_phase(cx, OnboardingBatchPhase::Failed);
    live.restart(cx);
    assert!(live.summary(cx).scanning);
    live.settle(cx);
    assert_eq!(live.count(LISTS), listed + 1);
}

/// Opens every gate and checks that nothing changes any more.
fn nothing_follows(live: &Live, cx: &mut TestAppContext, gate: &Semaphore) {
    let before = (shown_items(live, cx), live.summary(cx).total_discovered);
    gate.add_permits(20);
    for _ in 0..5 {
        live.pump(cx);
        live.drive(cx);
    }
    let after = (shown_items(live, cx), live.summary(cx).total_discovered);
    assert_eq!(after, before, "a card came after the reveal");
}

#[gpui::test]
fn a_refresh_waits_until_the_new_import_is_read(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.seed(Codex);
    let on_disk = || found(&[Codex], &["a"]);
    let gate = live.hold(ITEMS);
    live.scan_finds(cx, on_disk(), |cx| live.drive(cx));
    live.wait_for(cx, ITEMS, 1);
    let listed = live.count(LISTS);
    live.unhold(ITEMS);
    live.refuse(&[ITEMS]);
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    live.pump(cx);
    assert!(live.summary(cx).scanning);
    assert_eq!(live.count(LISTS), listed, "the older read may still land");

    gate.add_permits(1);
    assert_eq!(statuses(&live.settle(cx))[3], Failed);
    assert_eq!((live.count("codex"), live.manifests(cx)), (1, 1));
    nothing_follows(&live, cx, &gate);
}

#[gpui::test]
fn a_refresh_waits_for_the_reads_it_interrupts_until_they_are_cut_off(cx: &mut TestAppContext) {
    for held in [LISTS, ITEMS] {
        let live = Live::open(cx);
        live.seed(Codex);
        live.scan_finds(cx, found(&[Codex], &["a"]), |cx| live.drive(cx));
        assert_eq!(statuses(&live.settle(cx))[3], Done);

        let live = live.relaunch(cx);
        let gate = live.hold(held);
        live.scan_finds(cx, found(&[Codex], &["a"]), |cx| live.drive(cx));
        live.wait_for(cx, held, 1);
        live.unhold(held);
        live.refuse(&[ITEMS]);
        live.scan_finds(cx, found(&[Codex], &["a"]), |cx| live.restart(cx));
        live.pump(cx);
        assert!(live.summary(cx).scanning, "{held}");
        assert_eq!(live.count(held), 1, "{held}");

        cx.executor().advance_clock(previews::DEADLINE);
        assert_eq!(statuses(&live.settle(cx))[3], Failed, "{held}");
        assert_eq!((live.count("codex"), shown_items(&live, cx)), (0, 0));
        nothing_follows(&live, cx, &gate);
    }
}

#[gpui::test]
fn an_import_from_elsewhere_shows_only_after_a_refresh_or_when_opened(cx: &mut TestAppContext) {
    let live = Live::open(cx);
    live.seed(Codex);
    live.scan_finds(cx, found(&[], &["a"]), |cx| live.drive(cx));
    live.settle(cx);
    let elsewhere = live.update(cx, |s, _| {
        s.store.preview_import(v1::Ref {
            kind: "codex".to_owned(),
            id: "/src/codex".to_owned(),
            ..Default::default()
        })
    });
    live.rt.block_on(elsewhere).expect("previewed");
    live.update(cx, |s, cx| s.refresh_imports(cx));
    live.pump(cx);
    assert_eq!(live.manifests(cx), 1);
    nothing_follows(&live, cx, &Semaphore::new(0));
    assert_eq!((live.count(ITEMS), shown_items(&live, cx)), (0, 0));

    let gate = live.hold(ITEMS);
    live.update(cx, |s, cx| {
        let opened = s.import_manifests()[0].r#ref.clone().expect("a ref");
        read_items_manually(s, opened, cx);
    });
    live.wait_for(cx, ITEMS, 1);
    let listed = live.count(LISTS);
    live.scan_finds(cx, found(&[], &["a"]), |cx| live.restart(cx));
    live.pump(cx);
    assert_eq!(live.count(LISTS), listed, "the opened import is being read");
    gate.add_permits(9);
    live.settle(cx);
    assert_eq!(shown_items(&live, cx), 1);
}
