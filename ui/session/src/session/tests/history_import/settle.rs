//! An earlier commit without an outcome gets one before anything else is committed from its source.

use std::time::Duration;

use akort_client::shadow::atlas::IMPORT_SHADOW_CODEX as CODEX;
use gpui::TestAppContext;
use tokio::sync::oneshot;

use super::host::{Loss, Setup};
use super::overlap::{commit, restage};
use super::sent::{assert_told, lost_after, sent_manifest, start_restage};
use super::{error_of, import, listed, run};
use crate::session::HistoryImportPhase::{Failed, Running, Succeeded};
use crate::session::import_outcome::COMMAND_LIMIT;
use crate::session::{ToastKind, WorkspaceImportOp};
use crate::v1;

const PAST_LIMIT: Duration = COMMAND_LIMIT.saturating_add(Duration::from_secs(1));

/// The original is staged whole with "Keep both"; then only its first item is wanted, and that commit is under way.
fn restage_of_one(setup: &Setup, cx: &mut TestAppContext) -> String {
    let path = setup.read_import(CODEX)[0].source_path.clone();
    setup.stage_with(CODEX, v1::DuplicatePolicy::KeepBoth, Vec::new());
    setup.settle(cx);
    let history = vec![restage(setup, CODEX, &path)];
    run(setup, cx, Vec::new(), history);
    setup.settle(cx);
    sent_manifest(setup)
}

/// The user selects everything again.
fn import_all(setup: &Setup, cx: &mut TestAppContext) {
    let history = vec![commit(setup, CODEX)];
    run(setup, cx, Vec::new(), history);
    setup.finish(cx);
}

fn assert_each_copied_once(setup: &Setup) {
    let copies = setup.copies();
    let wanted = setup.read_import(CODEX).len();
    assert_eq!(copies.len(), wanted, "{copies:?}");
    assert!(copies.values().all(|times| *times == 1), "{copies:?}");
}

#[gpui::test]
fn a_commit_that_arrives_after_the_next_selection_is_refused(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let arrives = setup.hold("commit *");
    let replacement = restage_of_one(&setup, cx);
    setup.wait(cx, PAST_LIMIT);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));

    import_all(&setup, cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.status(&replacement), v1::ImportStatus::Cancelled);
    arrives.send(()).expect("the commit is still on its way");
    setup.settle(cx);
    assert_eq!(setup.status(&replacement), v1::ImportStatus::Cancelled);
    assert_each_copied_once(&setup);
    assert_eq!(setup.commits_made(), 1);
    assert_told(&setup, cx, 0);
}

#[gpui::test]
fn a_commit_that_was_made_after_all_is_built_upon(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let (_never, held) = oneshot::channel();
    let loss = Loss {
        held: Some(held),
        ..lost_after()
    };
    setup.lose("commit *", loss);
    let replacement = restage_of_one(&setup, cx);
    setup.wait(cx, PAST_LIMIT);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));

    import_all(&setup, cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.status(&replacement), v1::ImportStatus::Committed);
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
    assert_each_copied_once(&setup);
}

#[gpui::test]
fn a_known_commit_whose_original_still_stands_counts_too(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.refuse_next(&format!("cancel {CODEX}"));
    restage_of_one(&setup, cx);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    // The rest fails once as well, and its retry still knows what is imported already.
    setup.refuse_next("commit *");
    import_all(&setup, cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    setup.session.update(cx, |s, cx| {
        assert!(s.retry_history_import(CODEX, cx));
    });
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
    assert_each_copied_once(&setup);
}

#[gpui::test]
fn without_any_outcome_nothing_more_is_imported(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.lose("commit *", Loss::default());
    let replacement = restage_of_one(&setup, cx);
    setup.finish(cx);
    setup.lose(&format!("cancel {replacement}"), Loss::default());
    import_all(&setup, cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    let reason = setup.session.read_with(cx, |s, _| error_of(s, CODEX));
    assert!(reason.starts_with("an earlier import"), "{reason}");
    assert_eq!(setup.commits_made(), 0);
    assert_eq!(setup.count(&format!("commit {CODEX}")), 0);

    setup.session.update(cx, |s, cx| {
        assert!(s.retry_history_import(CODEX, cx));
    });
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_each_copied_once(&setup);
}

#[gpui::test]
fn a_replacement_whose_stage_got_no_answer_is_not_left_behind(cx: &mut TestAppContext) {
    for is_done in [false, true] {
        let setup = Setup::open(cx);
        let path = setup.read_import(CODEX)[0].source_path.clone();
        setup.stage_with(CODEX, v1::DuplicatePolicy::KeepBoth, Vec::new());
        setup.settle(cx);
        // Neither the stage nor the cancel that tidies up gets an answer.
        let loss = Loss {
            is_done,
            ..Default::default()
        };
        setup.lose("stage *", loss);
        setup.lose("cancel *", Loss::default());
        let history = vec![restage(&setup, CODEX, &path)];
        run(&setup, cx, Vec::new(), history);
        setup.finish(cx);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
        let calls = setup.calls();
        let mut stages = calls.iter().filter_map(|call| call.strip_prefix("stage "));
        let left = stages.rfind(|id| *id != CODEX).expect("a stage").to_owned();
        import_all(&setup, cx);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
        assert_eq!(setup.status(&left), v1::ImportStatus::Cancelled);
        assert_each_copied_once(&setup);
    }
}

#[gpui::test]
fn a_selection_that_is_imported_already_only_ends_the_original(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let items = setup.read_import(CODEX);
    let paths: Vec<String> = items.iter().map(|i| i.source_path.clone()).collect();
    setup.stage_with(CODEX, v1::DuplicatePolicy::KeepBoth, Vec::new());
    setup.settle(cx);
    let mut both = restage(&setup, CODEX, &paths[0]);
    if let WorkspaceImportOp::RestageAndCommit {
        selected_source_paths,
        ..
    } = &mut both
    {
        *selected_source_paths = paths[..2].to_vec();
    }
    setup.refuse_next(&format!("cancel {CODEX}"));
    run(&setup, cx, Vec::new(), vec![both]);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));

    let fewer = vec![restage(&setup, CODEX, &paths[0])];
    run(&setup, cx, Vec::new(), fewer);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
    assert_eq!(setup.commits_made(), 1);
    let copies = setup.copies();
    assert!(copies.len() == 2 && copies.values().all(|times| *times == 1));
}

#[gpui::test]
fn a_plan_that_names_the_replacement_too_imports_nothing_twice(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.lose("commit *", Loss::default());
    let replacement = restage_of_one(&setup, cx);
    setup.finish(cx);
    let history = vec![commit(&setup, CODEX), commit(&setup, &replacement)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_each_copied_once(&setup);
}

#[gpui::test]
fn the_wizard_commits_an_original_only_after_its_replacement_is_settled(cx: &mut TestAppContext) {
    for is_made in [false, true] {
        let setup = Setup::open(cx);
        let loss = Loss {
            is_done: is_made,
            ..Default::default()
        };
        setup.lose("commit *", loss);
        restage_of_one(&setup, cx);
        setup.finish(cx);
        for _ in 0..2 {
            let original = setup.manifest_ref(CODEX);
            setup
                .session
                .update(cx, |s, cx| s.commit_import(original, cx));
            setup.settle(cx);
        }
        let commits = setup.count(&format!("commit {CODEX}"));
        let shown = setup.session.read_with(cx, |s, _| s.last_error.clone());
        if is_made {
            assert_eq!(commits, 0);
            assert!(shown.is_some_and(|text| text.contains("completed after all")));
            assert_eq!(setup.copies().len(), 1);
        } else {
            assert!(commits >= 1);
            assert_each_copied_once(&setup);
        }
        assert_eq!(setup.commits_made(), 1);
    }
}

#[gpui::test]
fn two_commits_from_one_source_never_run_side_by_side(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold("commit *");
    let replacement = restage_of_one(&setup, cx);
    let original = setup.manifest_ref(CODEX);
    setup
        .session
        .update(cx, |s, cx| s.commit_import(original, cx));
    setup.settle(cx);
    let shown = setup.session.read_with(cx, |s, _| s.last_error.clone());
    assert!(shown.is_some_and(|text| text.contains("still running")));
    assert_eq!(setup.count(&format!("cancel {replacement}")), 0);
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.copies().len(), 1);
}

#[gpui::test]
fn a_cancel_that_took_effect_late_is_no_failure(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let cancel = format!("cancel {CODEX}");
    let first = setup.hold(&cancel);
    start_restage(&setup, cx);
    setup.settle(cx);
    // The commit is known, so the import goes on by itself once the limit is over.
    let second = setup.hold(&cancel);
    setup.wait(cx, PAST_LIMIT);
    assert_eq!(setup.count(&cancel), 2);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Running)]));
    first.send(()).expect("the first is on its way");
    setup.settle(cx);
    second.send(()).expect("the second waits");
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
    assert_told(&setup, cx, 0);
}

#[gpui::test]
fn proof_from_the_journal_leaves_an_unrelated_error_alone(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.stage_on_host(CODEX, Vec::new());
    setup.settle(cx);
    let (_never, held) = oneshot::channel();
    let loss = Loss {
        held: Some(held),
        ..lost_after()
    };
    setup.lose("commit *", loss);
    let manifest_ref = setup.manifest_ref(CODEX);
    setup.session.update(cx, |s, cx| {
        s.commit_import(manifest_ref, cx);
        s.push_error_toast("Something else", None, cx);
    });
    setup.settle(cx);
    // The list does not show the commit, so the wizard would still offer it.
    setup.omit(&[CODEX]);
    setup.record_commit(cx, CODEX);
    setup.settle(cx);
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.last_error.as_deref(), Some("Something else"));
        let cached = s.import_manifest(CODEX).expect("a manifest");
        let proven = s.proven_manifest(cached);
        assert_eq!(proven.status(), v1::ImportStatus::Committed);
    });
    assert_eq!(setup.toasts(cx, ToastKind::Error), ["Something else"]);
}

#[gpui::test]
fn real_receipts_after_the_limit_change_no_newer_run(cx: &mut TestAppContext) {
    for is_refused in [false, true] {
        let setup = Setup::open(cx);
        let call = format!("commit {CODEX}");
        let release = if is_refused {
            setup.refuse_next(&call);
            setup.hold(&call)
        } else {
            let (release, held) = oneshot::channel();
            let loss = Loss {
                held: Some(held),
                is_only_late: true,
                ..Default::default()
            };
            setup.lose(&call, loss);
            release
        };
        let history = vec![import(&setup, CODEX)];
        run(&setup, cx, Vec::new(), history);
        setup.wait(cx, PAST_LIMIT);
        setup.finish(cx);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
        assert_told(&setup, cx, 1);

        // The newer run waits for its items or its commit when the old receipt comes.
        let step = if is_refused {
            call.clone()
        } else {
            format!("items {CODEX}")
        };
        let (go_on, held) = oneshot::channel();
        let loss = Loss {
            held: Some(held),
            is_only_late: true,
            ..Default::default()
        };
        setup.lose(&step, loss);
        setup.session.update(cx, |s, cx| {
            assert!(s.retry_history_import(CODEX, cx));
        });
        setup.settle(cx);
        release.send(()).expect("the receipt is on its way");
        setup.settle(cx);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Running)]));
        go_on.send(()).expect("the newer run waits");
        setup.finish(cx);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
        assert_eq!(setup.commits_made(), 1);
        assert_told(&setup, cx, 0);
    }
}
