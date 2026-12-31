use super::*;
use DiscoveryStatus::{Done, Failed, Pending, Scanning};

fn a_ref(id: &str) -> v1::Ref {
    v1::Ref {
        id: id.to_owned(),
        ..Default::default()
    }
}

fn previews() -> [SourcePlan; 3] {
    ["t3", "claude", "codex"].map(|id| {
        let mut command = Command::preview_import(None, a_ref(id)).expect("a source");
        command.bind("env", "device");
        SourcePlan::Preview(Box::new(command))
    })
}

/// Previews every source: T3 Code runs past its deadline, which lets the others start.
fn preview_all(run: &mut DiscoveryRun) {
    let generation = run.generation;
    assert_eq!(run.plan_sources(previews()).len(), 1);
    run.preview_settled(generation, T3_CODE, false);
    run.source_settled(generation, T3_CODE, false);
    assert_eq!(run.plan_sources(previews()).len(), 2);
}

#[test]
fn the_total_is_constant_and_the_bar_never_moves_back() {
    let mut run = DiscoveryRun::default();
    let mut last = -1.0;
    let mut step = |run: &DiscoveryRun, completed: usize| {
        let progress = run.progress();
        assert_eq!(
            (progress.completed_steps, progress.total_steps),
            (completed, 5)
        );
        assert!(progress.fraction() >= last);
        last = progress.fraction();
        progress
    };
    let labels: Vec<_> = step(&run, 0).sources.iter().map(|s| s.label).collect();
    assert_eq!(labels, ["Local repos", "T3 Code", "Claude Code", "Codex"]);
    assert!(run.begin_saved_imports());
    assert!(!run.begin_saved_imports(), "listed once");
    run.saved_imports_listed(0, true, ["a".to_owned(), "b".to_owned()].into());
    step(&run, 0);
    run.local = Scanning;
    step(&run, 0);
    run.local = Done;
    step(&run, 1);
    run.items_settled(0, "b".to_owned(), true);
    assert!(!run.can_plan_sources(), "items of `a` are unknown");
    step(&run, 1);
    run.items_settled(0, "a".to_owned(), false);
    step(&run, 2);
    assert!(run.can_plan_sources());
    assert_eq!(run.plan_sources(previews()).len(), 1);
    assert!(!run.can_plan_sources(), "the others wait for T3 Code");
    step(&run, 2);
    run.source_settled(0, T3_CODE, false);
    step(&run, 3);
    assert!(run.can_plan_sources());
    assert_eq!(run.plan_sources(previews()).len(), 2);
    assert!(!run.can_plan_sources(), "planned once");
    step(&run, 3);
    for (index, completed) in [(2, 4), (1, 5)] {
        assert!(!run.is_settled());
        run.source_settled(0, index, true);
        step(&run, completed);
    }
    let progress = step(&run, 5);
    assert!(run.is_settled());
    assert_eq!(progress.checked_sources(), 4);
    assert_eq!(progress.failed_labels(), ["T3 Code", "Saved imports"]);
    assert!((progress.fraction() - 1.0).abs() < f32::EPSILON);
    assert!(DiscoveryProgress::default().fraction().abs() < f32::EPSILON);
}

#[test]
fn results_of_an_older_run_are_ignored_but_its_previews_are_waited_for() {
    let mut run = DiscoveryRun {
        local: Done,
        saved: Done,
        ..DiscoveryRun::default()
    };
    preview_all(&mut run);
    run.restart();
    assert_eq!(run.progress().completed_steps, 0);
    assert!(
        !run.begin_saved_imports(),
        "older previews still make manifests"
    );
    for index in 0..3 {
        run.preview_ended(0, index, PreviewEnd::Refused);
        run.preview_settled(0, index, true);
        run.source_settled(0, index, true);
    }
    assert_eq!(run.sources, [Pending; 3]);
    assert!(run.begin_saved_imports());

    run.saved_imports_failed(0);
    run.saved_imports_listed(0, true, HashSet::new());
    assert_eq!(run.saved, Scanning);
    run.saved_imports_listed(1, true, ["a".to_owned()].into());
    run.items_settled(0, "a".to_owned(), false);
    assert_eq!(run.saved, Scanning);
    assert!(run.failed_items.is_empty());
    run.items_settled(1, "a".to_owned(), true);
    assert_eq!(run.saved, Done);
}

#[test]
fn an_unreadable_import_of_no_known_source_is_named() {
    let mut run = DiscoveryRun {
        local: Done,
        ..DiscoveryRun::default()
    };
    assert!(run.begin_saved_imports());
    run.saved_imports_listed(0, true, ["folder".to_owned()].into());
    run.items_settled(0, "folder".to_owned(), false);
    run.plan_sources([Done, Done, Done].map(SourcePlan::Finished));
    assert!(run.is_settled());
    assert_eq!(run.progress().failed_labels(), ["Saved imports"]);
}

#[test]
fn a_source_stays_reserved_until_its_own_preview_is_answered() {
    let mut run = DiscoveryRun {
        local: Done,
        saved: Done,
        ..DiscoveryRun::default()
    };
    preview_all(&mut run);
    run.preview_ended(0, 1, PreviewEnd::Unanswered);
    run.preview_ended(0, 2, PreviewEnd::Refused);
    run.restart();
    assert!(run.begin_saved_imports());
    run.saved_imports_listed(1, true, HashSet::new());
    run.read_ended();
    assert!(run.preview_refusal(0).is_some(), "it still runs");
    assert!(run.lost_preview(&a_ref("t3")).is_none());
    assert_eq!(run.preview_refusal(1), None);
    assert!(run.lost_preview(&a_ref("claude")).is_some());
    assert!(run.lost_preview(&a_ref("elsewhere")).is_none());
    assert_eq!(run.preview_refusal(2), None);
    assert!(run.lost_preview(&a_ref("codex")).is_none());

    run.preview_ended(0, 0, PreviewEnd::Refused);
    assert!(run.preview_refusal(0).is_some(), "it ended after the list");
    run.plan_sources([Failed, Done, Done].map(SourcePlan::Finished));
    assert!(
        run.lost_preview(&a_ref("claude")).is_some(),
        "a listed import may be an older one"
    );
    run.restart();
    assert!(run.begin_saved_imports());
    assert_eq!(run.preview_refusal(0), None);
}

#[test]
fn an_older_run_cannot_release_a_newer_preview() {
    let mut run = DiscoveryRun::default();
    run.restart();
    run.plan_sources(previews());
    run.preview_ended(0, 0, PreviewEnd::Refused);
    run.preview_settled(0, 0, false);
    assert!(run.is_preview_awaited());
    assert_eq!(run.answer(0), Some(PreviewAnswer::Awaited));
}

#[test]
fn a_preview_holds_its_source_until_its_import_is_read() {
    let mut run = DiscoveryRun::default();
    let [SourcePlan::Preview(command), ..] = previews() else {
        unreachable!("previews are planned");
    };
    for ok in [true, false] {
        run.reserve(0, command.clone());
        assert!(run.accounts_for(&request_id(&command).expect("an ID")));
        run.preview_ended(0, 0, PreviewEnd::Imported);
        assert!(run.is_preview_awaited() && run.manual_refusal(0).is_some());
        run.preview_settled(0, 0, ok);
        assert!(!run.is_preview_awaited());
        assert_eq!(run.manual_refusal(0).is_none(), ok, "an unread import");
        assert_eq!(run.preview_refusal(0).is_none(), ok);
    }
}

#[test]
fn a_run_lists_after_older_reads_and_one_bounded_resolver() {
    let mut run = DiscoveryRun::default();
    assert!(run.begin_saved_imports());
    run.saved_imports_listed(0, true, ["a".to_owned()].into());
    run.read_ended();
    run.restart();
    assert!(!run.can_list(), "an item read is left");
    run.read_ended();
    assert!(run.begin_resolving());
    assert!(!run.can_list() && !run.begin_resolving());
    run.resolver_settled();
    run.restart();
    assert!(run.can_list() && !run.begin_resolving(), "it still runs");
    run.resolver_ended();
    assert!(run.begin_resolving());
    run.resolver_ended();
    run.resolver_settled();
    assert!(run.can_list() && !run.begin_resolving(), "once per run");
}

#[test]
fn a_folder_is_the_same_however_its_path_is_spelled() {
    let codex = |id: &str| v1::Ref {
        kind: "codex".to_owned(),
        ..a_ref(id)
    };
    let ours = codex("/x/.codex");
    for same in ["/x/.codex/", "/x/./.codex", "//x//.codex/.", "/./x/.codex"] {
        assert!(is_same_source(&ours, &codex(same)), "{same}");
    }
    for other in ["/x/codex", "/x/.codex/sub", "/x", "x/.codex", "/x/.Codex"] {
        assert!(!is_same_source(&ours, &codex(other)), "{other}");
    }
    let claude = v1::Ref {
        kind: "claude_code".to_owned(),
        ..ours.clone()
    };
    assert!(!is_same_source(&ours, &claude));
}

#[test]
fn an_unanswered_preview_outlives_every_refresh() {
    let mut run = DiscoveryRun::default();
    preview_all(&mut run);
    run.preview_ended(0, 1, PreviewEnd::Unanswered);
    for _ in 0..2 {
        run.restart();
        assert!(run.lost_preview(&a_ref("claude")).is_some());
    }
}

#[test]
fn the_other_sources_wait_for_the_preview_of_t3_code_only() {
    let mut run = DiscoveryRun {
        local: Done,
        saved: Done,
        ..DiscoveryRun::default()
    };
    for end in [None, Some(PreviewEnd::Imported)] {
        match end {
            None => assert_eq!(run.plan_sources(previews())[0].0, T3_CODE),
            Some(end) => run.preview_ended(0, T3_CODE, end),
        }
        assert!(!run.can_plan_sources(), "{end:?}");
        assert!(run.plan_sources(previews()).is_empty(), "{end:?}");
        assert_eq!(run.sources, [Scanning, Pending, Pending], "{end:?}");
        assert!(
            run.answer(1).is_none() && run.answer(2).is_none(),
            "{end:?}"
        );
    }
    run.preview_settled(0, T3_CODE, true);
    run.source_settled(0, T3_CODE, true);
    let started: Vec<_> = run.plan_sources(previews()).iter().map(|p| p.0).collect();
    assert_eq!(started, [1, 2]);
    assert_eq!(run.sources, [Done, Scanning, Scanning], "T3 Code only once");

    for known in [Done, DiscoveryStatus::NotFound, Failed] {
        run = DiscoveryRun::default();
        let [_, claude, codex] = previews();
        let started = run.plan_sources([SourcePlan::Finished(known), claude, codex]);
        assert_eq!(started.len(), 2, "{known:?} needs no wait");
    }
}

#[test]
fn only_the_current_run_releases_the_sources_that_wait() {
    let mut run = DiscoveryRun {
        local: Done,
        saved: Done,
        ..DiscoveryRun::default()
    };
    run.plan_sources(previews());
    run.preview_ended(0, T3_CODE, PreviewEnd::Unanswered);
    run.restart();
    (run.local, run.saved) = (Done, Done);
    assert!(run.lost_preview(&a_ref("t3")).is_some(), "sent again as is");
    assert_eq!(run.plan_sources(previews()).len(), 1);
    run.preview_settled(0, T3_CODE, false);
    run.source_settled(0, T3_CODE, false);
    assert!(!run.can_plan_sources(), "a late callback of the older run");
    assert_eq!(run.answer(T3_CODE), Some(PreviewAnswer::Awaited));
    run.preview_ended(1, T3_CODE, PreviewEnd::Refused);
    assert!(!run.can_plan_sources(), "not settled yet");
    run.preview_settled(1, T3_CODE, false);
    run.source_settled(1, T3_CODE, false);
    assert_eq!(run.plan_sources(previews()).len(), 2);
}
