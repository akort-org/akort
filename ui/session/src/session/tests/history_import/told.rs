//! How failed imports are told: one entry each, its own Retry, and no contradiction with the journal.

use akort_client::shadow::atlas::{IMPORT_SHADOW_CLAUDE as CLAUDE, IMPORT_SHADOW_CODEX as CODEX};
use gpui::TestAppContext;

use super::host::Setup;
use super::overlap::{import_items, item_id, restage};
use super::{error_of, import, listed, run};
use crate::command_center::{Action, RecentItem, RecentQuery, Severity, recent};
use crate::session::HistoryImportPhase::{Cancelled, Failed, Succeeded};
use crate::session::{Failure, ToastKind, WorkspaceImportOp};
use crate::v1;

/// The failures in Recent, newest first.
fn failures(setup: &Setup, cx: &TestAppContext) -> Vec<RecentItem> {
    setup.session.read_with(cx, |s, _| {
        let mut items = recent::items(s, &RecentQuery::default());
        items.retain(|item| item.severity == Severity::Error);
        items
    })
}

fn retry_of(setup: &Setup, cx: &TestAppContext, id: &str) -> Option<Action> {
    setup.session.read_with(cx, |s, _| {
        let source = s.history_import.source(id).expect("a source");
        Some(Action::RetryImport(source.key()))
    })
}

fn act(setup: &Setup, cx: &mut TestAppContext, action: Action) {
    setup.session.update(cx, |s, cx| s.run_action(action, cx));
    setup.finish(cx);
}

/// Stages all of `id` and commits it in the wizard; the answer is lost when the sender is used.
fn commit_in_wizard(
    setup: &Setup,
    cx: &mut TestAppContext,
    id: &str,
) -> tokio::sync::oneshot::Sender<()> {
    setup.stage_on_host(id, Vec::new());
    setup.settle(cx);
    let lose = setup.lose_commit(id);
    let manifest_ref = setup.manifest_ref(id);
    setup
        .session
        .update(cx, |s, cx| s.commit_import(manifest_ref, cx));
    setup.settle(cx);
    lose
}

fn cached_status(setup: &Setup, cx: &TestAppContext, id: &str) -> v1::ImportStatus {
    setup
        .session
        .read_with(cx, |s, _| s.import_manifest(id).expect("listed").status())
}

fn last_error(setup: &Setup, cx: &TestAppContext) -> Option<String> {
    setup.session.read_with(cx, |s, _| s.last_error.clone())
}

#[gpui::test]
fn each_failed_import_has_one_entry_until_its_retry_succeeds(cx: &mut TestAppContext) {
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
    assert_eq!(shown.len(), 2, "the same words, but two imports");
    assert_eq!(
        (&shown[0].title, &shown[0].detail),
        (&shown[1].title, &shown[1].detail)
    );
    // The host's row does not hide the failure of a history import, and starts nothing.
    let calls = setup.calls();
    setup.record_commit(cx, CLAUDE);
    setup.settle(cx);
    assert_eq!(failures(&setup, cx).len(), 2);
    assert_eq!(setup.calls(), calls);

    let retry = retry_of(&setup, cx, CLAUDE).expect("Retry");
    setup.refuse_next(&format!("commit {CLAUDE}"));
    act(&setup, cx, retry.clone());
    assert_eq!(failures(&setup, cx).len(), 2, "still one entry each");
    act(&setup, cx, retry);
    let left = failures(&setup, cx);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].action, retry_of(&setup, cx, CODEX));
    assert_eq!(setup.toasts(cx, ToastKind::Error).len(), 1);
}

#[gpui::test]
fn an_old_retry_never_runs_another_selection(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let ids: Vec<_> = setup.read_import(CODEX).iter().map(item_id).collect();
    setup.settle(cx);
    setup.refuse_next(&format!("stage {CODEX}"));
    let first = vec![import_items(&setup, CODEX, ids[..2].to_vec())];
    run(&setup, cx, Vec::new(), first);
    setup.finish(cx);
    let old = failures(&setup, cx)[0].action.clone().expect("Retry");

    let release = setup.hold_commit(CLAUDE);
    let second = vec![
        import(&setup, CLAUDE),
        import_items(&setup, CODEX, ids[..1].to_vec()),
    ];
    run(&setup, cx, Vec::new(), second);
    setup.settle(cx);
    setup.session.update(cx, |s, cx| {
        assert!(s.cancel_history_import(CODEX, cx));
    });
    assert_eq!(failures(&setup, cx)[0].action, None);
    // A button painted before can still be clicked.
    setup.session.update(cx, |s, cx| s.run_action(old, cx));
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    let ended = [(CLAUDE, Succeeded), (CODEX, Cancelled)];
    assert_eq!(setup.phases(cx), listed(&ended));
    assert_eq!(setup.count(&format!("stage {CODEX}")), 1, "only the first");
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.center.log[0].title, "Import can no longer be retried");
    });
}

#[gpui::test]
fn the_journal_takes_back_the_failure_of_a_wizard_commit_and_does_no_more(cx: &mut TestAppContext) {
    for is_row_first in [true, false] {
        let setup = Setup::open(cx);
        let lose = commit_in_wizard(&setup, cx, CODEX);
        if is_row_first {
            setup.record_commit(cx, CODEX);
            lose.send(()).expect("the answer waits");
        } else {
            lose.send(()).expect("the answer waits");
            setup.until(cx, |s| s.last_error.is_some());
            // The row of another import changes nothing.
            setup.record_commit(cx, CLAUDE);
            let shown = failures(&setup, cx);
            assert_eq!((shown.len(), &shown[0].action), (1, &None));
            assert_eq!(setup.toasts(cx, ToastKind::Error).len(), 1);
            assert!(last_error(&setup, cx).is_some());
            setup.record_commit(cx, CODEX);
        }
        setup.settle(cx);
        assert_eq!(failures(&setup, cx), []);
        assert!(setup.toasts(cx, ToastKind::Error).is_empty());
        assert_eq!(last_error(&setup, cx), None);
        assert_eq!(setup.count(&format!("commit {CODEX}")), 1);
        let cached = cached_status(&setup, cx, CODEX);
        assert_eq!(cached, v1::ImportStatus::Staged, "nothing is read again");
    }
}

#[gpui::test]
fn the_journal_leaves_an_unrelated_inline_error_alone(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    drop(commit_in_wizard(&setup, cx, CODEX));
    setup.until(cx, |s| s.last_error.is_some());
    setup.session.update(cx, |s, cx| {
        s.report_failure(Failure::action("Something else", None), cx);
    });
    setup.record_commit(cx, CODEX);
    let left = failures(&setup, cx);
    assert_eq!((left.len(), left[0].title.as_str()), (1, "Something else"));
    assert_eq!(last_error(&setup, cx).as_deref(), Some("Something else"));
}

#[gpui::test]
fn another_workspace_of_a_manifest_committed_meanwhile_is_not_skipped(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let items = setup.read_import(CODEX);
    setup.stage_on_host(CODEX, vec![item_id(&items[0])]);
    setup.settle(cx);
    drop(setup.lose_commit(CODEX));
    let manifest_ref = setup.manifest_ref(CODEX);
    setup
        .session
        .update(cx, |s, cx| s.commit_import(manifest_ref, cx));
    setup.until(cx, |s| s.last_error.is_some());
    setup.record_commit(cx, CODEX);
    setup.settle(cx);
    // The wizard still offers the second item, because its lists are the old ones.
    let cached = cached_status(&setup, cx, CODEX);
    assert_eq!(cached, v1::ImportStatus::Staged);
    let second = restage(&setup, CODEX, &items[1].source_path);
    run(&setup, cx, Vec::new(), vec![second]);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    let reason = setup.session.read_with(cx, |s, _| error_of(s, CODEX));
    assert!(reason.contains("without some of the selected"), "{reason}");
    assert_eq!(failures(&setup, cx).len(), 1);
}

#[gpui::test]
fn a_commit_whose_receipt_comes_on_the_stream_counts_as_done(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.let_the_stream_answer();
    drop(commit_in_wizard(&setup, cx, CODEX));
    setup.until(cx, |s| {
        let manifest = s.import_manifest(CODEX).expect("listed");
        manifest.status() == v1::ImportStatus::Committed
    });
    setup.settle(cx);
    assert_eq!(last_error(&setup, cx), None);
    assert!(setup.toasts(cx, ToastKind::Error).is_empty());
    assert_eq!(setup.count(&format!("commit {CODEX}")), 1);
}
