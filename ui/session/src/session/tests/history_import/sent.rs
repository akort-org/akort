//! Imports whose last answer was lost: they are finished without a click, and nothing is imported twice.

use akort_client::shadow::atlas::{IMPORT_SHADOW_CLAUDE as CLAUDE, IMPORT_SHADOW_CODEX as CODEX};
use gpui::TestAppContext;
use tokio::sync::oneshot;

use super::host::{Loss, Setup};
use super::overlap::restage;
use super::{error_of, import, listed, run};
use crate::command_center::{Action, RecentItem, RecentQuery, pulse, recent};
use crate::session::HistoryImportPhase::{Failed, Running, Succeeded};
use crate::session::{ToastKind, WorkspaceImportOp};
use crate::v1;

/// The host did what was asked, but its answer never comes.
pub(super) fn lost_after() -> Loss {
    Loss {
        is_done: true,
        ..Default::default()
    }
}

/// The link breaks with the commit's answer, so calling the replacement off tells nothing either.
pub(super) fn lose_outcome(setup: &Setup, is_made: bool) {
    let loss = Loss {
        is_done: is_made,
        breaks_link: true,
        ..Default::default()
    };
    setup.lose("commit *", loss);
}

/// Ends that run; the link is back, and nobody knows what became of the commit.
pub(super) fn end_without_outcome(setup: &Setup, cx: &mut TestAppContext) {
    setup.finish(cx);
    setup.reconnect(cx);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
}

/// Starts a restage of the staged Codex import to one of its items.
pub(super) fn start_restage(setup: &Setup, cx: &mut TestAppContext) {
    let path = setup.read_import(CODEX)[0].source_path.clone();
    setup.stage_on_host(CODEX, Vec::new());
    let history = vec![restage(setup, CODEX, &path)];
    run(setup, cx, Vec::new(), history);
}

/// The manifest whose commit the host got.
pub(super) fn sent_manifest(setup: &Setup) -> String {
    let calls = setup.calls();
    let mut commits = calls.iter().filter_map(|call| call.strip_prefix("commit "));
    let id = commits.next().expect("a commit was sent").to_owned();
    assert_eq!(commits.next(), None, "only one");
    id
}

/// What Recent says about failed imports.
fn failures(setup: &Setup, cx: &TestAppContext) -> Vec<RecentItem> {
    setup.session.read_with(cx, |s, _| {
        let items = recent::items(s, &RecentQuery::default()).into_iter();
        items
            .filter(|item| item.title.contains("import"))
            .filter(|item| item.severity == crate::command_center::Severity::Error)
            .collect()
    })
}

fn retry_codex(setup: &Setup, cx: &TestAppContext) -> Option<Action> {
    setup.session.read_with(cx, |s, _| {
        let source = s.history_import.source(CODEX).expect("a source");
        Some(Action::RetryImport(source.key()))
    })
}

/// The log, Recent and the trigger tell the same number of failures.
pub(super) fn assert_told(setup: &Setup, cx: &TestAppContext, expected: usize) {
    assert_eq!(failures(setup, cx).len(), expected);
    setup.session.read_with(cx, |s, _| {
        let log = &s.center.log;
        let imports = log.iter().filter(|entry| entry.manifest_id.is_some());
        assert_eq!(imports.count(), expected);
        // The project list can fail to load beside them.
        assert_eq!(pulse(s).unread_failures, log.len());
    });
}

pub(super) fn assert_finished(setup: &Setup, cx: &TestAppContext, new: &str) {
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_told(setup, cx, 0);
    let is_about_import = |text: &String| text.contains("Couldn't import");
    assert!(
        !setup
            .toasts(cx, ToastKind::Error)
            .iter()
            .any(is_about_import)
    );
    let error = setup.session.read_with(cx, |s, _| s.last_error.clone());
    assert!(!error.iter().any(is_about_import), "{error:?}");
    assert_eq!(setup.status(new), v1::ImportStatus::Committed);
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
    assert_eq!(sent_manifest(setup), new);
    assert_eq!(setup.commits_made(), 1);
    assert_eq!(setup.count_all("preview"), 1);
}

#[gpui::test]
fn a_lost_commit_answer_is_made_up_for_when_the_row_comes_later(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    lose_outcome(&setup, true);
    let release_cancel = setup.hold(&format!("cancel {CODEX}"));
    start_restage(&setup, cx);
    end_without_outcome(&setup, cx);
    let new = sent_manifest(&setup);
    assert_ne!(new, CODEX);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    setup.session.read_with(cx, |s, _| {
        let source = s.history_import.source(CODEX).expect("a source");
        assert_eq!(source.sent_manifest.as_deref(), Some(new.as_str()));
        assert_eq!(source.committed_manifest, None);
    });
    assert_eq!(failures(&setup, cx)[0].action, retry_codex(&setup, cx));

    setup.record_commit(cx, &new);
    setup.settle(cx);
    assert_eq!(setup.count(&format!("cancel {CODEX}")), 1);
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Staged);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Running)]));
    let shown = failures(&setup, cx);
    assert_eq!(shown.len(), 1, "it stays until both steps are done");
    assert_eq!(shown[0].action, None, "no Retry while it runs");
    assert_told(&setup, cx, 1);

    release_cancel.send(()).expect("the cancel waits");
    setup.finish(cx);
    assert_finished(&setup, cx, &new);
}

#[gpui::test]
fn a_row_that_comes_first_takes_the_place_of_the_answer(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let (_never, held) = oneshot::channel();
    let loss = Loss {
        held: Some(held),
        ..lost_after()
    };
    setup.lose("commit *", loss);
    let release_cancel = setup.hold(&format!("cancel {CODEX}"));
    start_restage(&setup, cx);
    setup.settle(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Running)]));
    let new = sent_manifest(&setup);
    setup.record_commit(cx, &new);
    setup.settle(cx);
    assert_eq!(setup.count(&format!("cancel {CODEX}")), 1, "it went on");
    assert_told(&setup, cx, 0);
    release_cancel.send(()).expect("the cancel waits");
    setup.finish(cx);
    assert_finished(&setup, cx, &new);
}

#[gpui::test]
fn a_step_cut_off_by_a_disconnect_runs_again_after_the_reconnect(cx: &mut TestAppContext) {
    let cancel = format!("cancel {CODEX}");
    for (step, is_done) in [("items *", false), (&cancel, false), (&cancel, true)] {
        let setup = Setup::open(cx);
        let release = setup.hold("commit *");
        start_restage(&setup, cx);
        setup.settle(cx);
        let loss = Loss {
            is_done,
            breaks_link: true,
            ..Default::default()
        };
        setup.lose(step, loss);
        release.send(()).expect("the commit waits");
        setup.finish(cx);
        let new = sent_manifest(&setup);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]), "{step}");
        setup.session.read_with(cx, |s, _| {
            let source = s.history_import.source(CODEX).expect("a source");
            assert_eq!(source.committed_manifest.as_deref(), Some(new.as_str()));
        });
        let shown = failures(&setup, cx);
        assert_eq!(shown.len(), 1, "one entry for the import: {shown:?}");
        assert_eq!(shown[0].action, retry_codex(&setup, cx));

        setup.reconnect(cx);
        setup.finish(cx);
        assert_finished(&setup, cx, &new);
    }
}

#[gpui::test]
fn a_host_that_never_answers_gets_one_automatic_retry_per_load(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    lose_outcome(&setup, true);
    start_restage(&setup, cx);
    end_without_outcome(&setup, cx);
    let new = sent_manifest(&setup);
    setup.fall_silent();
    let before = setup.listings();
    for _ in 0..3 {
        setup.record_commit(cx, &new);
        setup.finish(cx);
        assert_eq!(
            setup.listings(),
            before + 2,
            "one run and what it reads back"
        );
    }
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    let shown = failures(&setup, cx);
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].action, retry_codex(&setup, cx));

    setup.reconnect(cx);
    setup.finish(cx);
    assert_eq!(setup.listings(), before + 4, "one more for the new load");
    assert_eq!(setup.commits_made(), 1);
}

#[gpui::test]
fn a_replacement_that_lacks_an_item_waits_for_the_user(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    lose_outcome(&setup, true);
    start_restage(&setup, cx);
    end_without_outcome(&setup, cx);
    let new = sent_manifest(&setup);
    setup.skip_all_items();
    setup.record_commit(cx, &new);
    setup.finish(cx);
    let runs = setup.listings();
    let check = |setup: &Setup, cx: &TestAppContext| {
        let reason = setup.session.read_with(cx, |s, _| error_of(s, CODEX));
        assert!(reason.contains("skipped or omitted 1"), "{reason}");
        let shown = failures(setup, cx);
        assert_eq!(shown.len(), 1, "the new reason replaces the old one");
        assert_eq!(shown[0].detail.as_deref(), Some(reason.as_str()));
        assert_eq!(shown[0].action, retry_codex(setup, cx));
    };
    check(&setup, cx);

    setup.reconnect(cx);
    setup.finish(cx);
    check(&setup, cx);
    assert_eq!(
        setup.listings(),
        runs,
        "a final answer is not asked for again"
    );
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Staged);
    assert_eq!(setup.count(&format!("cancel {CODEX}")), 0);
}

#[gpui::test]
fn two_imports_that_fail_with_the_same_words_stay_two_entries(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let same_label = |id: &str| match import(&setup, id) {
        WorkspaceImportOp::StageAndCommit {
            manifest_ref,
            selected_item_ids,
            policy,
            ..
        } => WorkspaceImportOp::StageAndCommit {
            label: "Codex".into(),
            manifest_ref,
            selected_item_ids,
            policy,
        },
        other => panic!("{other:?}"),
    };
    let history = vec![same_label(CLAUDE), same_label(CODEX)];
    setup.refuse_next(&format!("commit {CLAUDE}"));
    setup.refuse_next(&format!("commit {CODEX}"));
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    let shown = failures(&setup, cx);
    assert_eq!(shown.len(), 2);
    assert_eq!(
        (&shown[0].title, &shown[0].detail),
        (&shown[1].title, &shown[1].detail)
    );
    assert_eq!((shown[0].times, shown[1].times), (1, 1));
    // The host's row alone never hides the failure of a history import.
    setup.record_commit(cx, CLAUDE);
    assert_eq!(failures(&setup, cx).len(), 2);

    setup.session.update(cx, |s, cx| {
        let key = s.history_import.source(CLAUDE).expect("a source").key();
        s.run_action(Action::RetryImport(key), cx);
    });
    setup.finish(cx);
    let left = failures(&setup, cx);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].action, retry_codex(&setup, cx));
    assert_eq!(setup.toasts(cx, ToastKind::Error).len(), 1);
}
