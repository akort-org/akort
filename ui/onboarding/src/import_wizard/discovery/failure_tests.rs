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
