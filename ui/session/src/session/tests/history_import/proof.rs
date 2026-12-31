//! What proves the outcome of a sent command, what does not, and that waiting for it always ends.

use std::time::Duration;

use akort_client::shadow::atlas::{IMPORT_SHADOW_CLAUDE as CLAUDE, IMPORT_SHADOW_CODEX as CODEX};
use gpui::TestAppContext;
use tokio::sync::oneshot;

use super::host::{Loss, Setup};
use super::overlap::{import_items, item_id};
use super::sent::{assert_finished, assert_told, lost_after, sent_manifest, start_restage};
use super::{error_of, import, listed, run};
use crate::command_center::{RecentQuery, recent};
use crate::session::HistoryImportPhase::{Cancelled, Failed, Queued, Running, Succeeded};
use crate::session::ToastKind;
use crate::session::import_outcome::COMMAND_LIMIT;
use crate::session::receipts::BACKGROUND_RPC_TIMEOUT;
use crate::v1;

const SECOND: Duration = Duration::from_secs(1);

/// The host does what was asked; its answer comes, as a lost one, when the sender is used.
fn held_after() -> (oneshot::Sender<()>, Loss) {
    let (release, held) = oneshot::channel();
    let loss = Loss {
        held: Some(held),
        ..lost_after()
    };
    (release, loss)
}

#[gpui::test]
fn a_list_that_leaves_a_manifest_out_says_nothing_about_it(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let cancel = format!("cancel {CODEX}");
    let release = setup.hold("commit *");
    start_restage(&setup, cx);
    setup.settle(cx);
    setup.lose(&cancel, lost_after());
    setup.omit(&[CODEX]);
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    let new = sent_manifest(&setup);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    let reason = setup.session.read_with(cx, |s, _| error_of(s, CODEX));
    assert!(reason.contains("ended early"), "{reason}");
    let sent = setup.count(&cancel);

    setup.omit(&[]);
    setup.reconnect(cx);
    setup.finish(cx);
    assert_eq!(
        setup.count(&cancel),
        sent,
        "the whole list shows it cancelled"
    );
    assert_finished(&setup, cx, &new);
}

#[gpui::test]
fn an_import_removed_elsewhere_does_not_come_back(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release_commit = setup.hold("commit *");
    start_restage(&setup, cx);
    setup.settle(cx);
    let new = sent_manifest(&setup);
    let (release, loss) = held_after();
    setup.lose("items *", loss);
    release_commit.send(()).expect("the commit waits");
    setup.settle(cx);
    setup.read_import(&new);
    setup.remove_on_host(&new);
    release.send(()).expect("the read waits");
    setup.finish(cx);
    let check = |setup: &Setup, cx: &TestAppContext| {
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
        let reason = setup.session.read_with(cx, |s, _| error_of(s, CODEX));
        assert!(reason.contains("was removed"), "{reason}");
        assert_eq!(setup.count_all("preview"), 1);
        assert_eq!(setup.commits_made(), 1);
        assert_eq!(setup.status(CODEX), v1::ImportStatus::Staged);
        assert_told(setup, cx, 1);
    };
    check(&setup, cx);

    setup.reconnect(cx);
    setup.finish(cx);
    check(&setup, cx);
    setup.session.update(cx, |s, cx| {
        assert_eq!(recent::items(s, &RecentQuery::default())[0].action, None);
        assert!(
            !s.retry_history_import(CODEX, cx),
            "it could only say so again"
        );
    });
}

#[gpui::test]
fn the_journal_frees_the_queue_from_a_commit_without_an_answer(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let (late, loss) = held_after();
    setup.lose(&format!("commit {CLAUDE}"), loss);
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.settle(cx);
    let waiting = [(CLAUDE, Running), (CODEX, Queued)];
    assert_eq!(setup.phases(cx), listed(&waiting));
    setup.record_commit(cx, CLAUDE);
    setup.finish(cx);
    let done = listed(&[(CLAUDE, Succeeded), (CODEX, Succeeded)]);
    assert_eq!(setup.phases(cx), done);
    late.send(()).expect("the call still waits");
    setup.settle(cx);
    assert_eq!(setup.phases(cx), done);
    assert_told(&setup, cx, 0);
    assert_eq!(setup.toasts(cx, ToastKind::Info), ["History imported"]);
}

#[gpui::test]
fn without_proof_a_limit_ends_the_wait_and_a_late_answer_changes_nothing(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let (late, loss) = held_after();
    setup.lose(&format!("commit {CLAUDE}"), loss);
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.wait(cx, COMMAND_LIMIT - SECOND);
    let waiting = [(CLAUDE, Running), (CODEX, Queued)];
    assert_eq!(setup.phases(cx), listed(&waiting));
    setup.wait(cx, SECOND * 2);
    setup.finish(cx);
    let ended = [(CLAUDE, Failed), (CODEX, Succeeded)];
    assert_eq!(setup.phases(cx), listed(&ended));
    let reason = setup.session.read_with(cx, |s, _| error_of(s, CLAUDE));
    assert!(reason.contains("did not answer"), "{reason}");
    assert_told(&setup, cx, 1);

    // The limit is a lost answer, so the row makes the import go on by itself.
    let (release, items) = held_after();
    setup.lose(&format!("items {CLAUDE}"), items);
    setup.record_commit(cx, CLAUDE);
    setup.settle(cx);
    let again = listed(&[(CLAUDE, Running), (CODEX, Succeeded)]);
    assert_eq!(setup.phases(cx), again);
    late.send(()).expect("the call still waits");
    setup.settle(cx);
    assert_eq!(setup.phases(cx), again, "the newer run goes on");
    release.send(()).expect("the read waits");
    setup.finish(cx);
    setup.reconnect(cx);
    setup.finish(cx);
    let done = listed(&[(CLAUDE, Succeeded), (CODEX, Succeeded)]);
    assert_eq!(setup.phases(cx), done);
    assert_eq!(setup.count(&format!("commit {CLAUDE}")), 1);
    assert_told(&setup, cx, 0);
}

#[gpui::test]
fn a_host_that_stays_silent_holds_the_queue_only_for_a_time(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    setup.hang(true);
    run(&setup, cx, Vec::new(), history);
    // Each run reads the manifests, and once more afterwards.
    for _ in 0..4 {
        setup.session.read_with(cx, |s, _| {
            assert!(s.history_import.is_active());
        });
        setup.wait(cx, BACKGROUND_RPC_TIMEOUT + SECOND);
    }
    let failed = [(CLAUDE, Failed), (CODEX, Failed)];
    assert_eq!(setup.phases(cx), listed(&failed));
    assert!(setup.calls().is_empty(), "nothing was sent blindly");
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
    let row = |setup: &Setup, cx: &TestAppContext| {
        setup.session.read_with(cx, |s, _| {
            recent::items(s, &RecentQuery::default())[0].action.clone()
        })
    };
    let old = row(&setup, cx).expect("Retry");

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
    assert_eq!(row(&setup, cx), None);
    // A button painted before can still be clicked.
    setup.session.update(cx, |s, cx| s.run_action(old, cx));
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    let ended = [(CLAUDE, Succeeded), (CODEX, Cancelled)];
    assert_eq!(setup.phases(cx), listed(&ended));
    assert_eq!(setup.count(&format!("stage {CODEX}")), 1, "only the first");
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.center.log[0].title, "Import can no longer be retried");
        let source = s.history_import.source(CODEX).expect("a source");
        assert!(source.can_retry_as(&source.key()), "its own Retry works");
    });
}

fn commit_in_wizard(setup: &Setup, cx: &mut TestAppContext, id: &str) {
    let manifest_ref = setup.manifest_ref(id);
    setup
        .session
        .update(cx, |s, cx| s.commit_import(manifest_ref, cx));
    setup.settle(cx);
}

/// The status the wizard offers its buttons by.
fn cached_status(setup: &Setup, cx: &TestAppContext, id: &str) -> v1::ImportStatus {
    setup.session.read_with(cx, |s, _| {
        s.import_manifest(id).expect("a manifest").status()
    })
}

#[gpui::test]
fn a_wizard_commit_the_journal_proves_is_complete_in_both_orders(cx: &mut TestAppContext) {
    for is_row_first in [true, false] {
        let setup = Setup::open(cx);
        setup.stage_on_host(CODEX, Vec::new());
        setup.settle(cx);
        let (lose, loss) = held_after();
        setup.lose("commit *", loss);
        commit_in_wizard(&setup, cx, CODEX);
        if is_row_first {
            setup.record_commit(cx, CODEX);
        } else {
            lose.send(()).expect("the answer waits");
            setup.until(cx, |s| s.last_error.is_some());
            assert_told(&setup, cx, 1);
            // Dismissing the row does not end the interest in the outcome.
            setup.session.update(cx, |s, cx| {
                let key = recent::items(s, &RecentQuery::default())[0].keys.clone();
                s.dismiss_event(&key, cx);
            });
            // The row of another import changes nothing.
            setup.record_commit(cx, CLAUDE);
            setup.settle(cx);
            setup
                .session
                .read_with(cx, |s, _| assert!(s.last_error.is_some()));
            setup.record_commit(cx, CODEX);
        }
        setup.settle(cx);
        assert_eq!(
            cached_status(&setup, cx, CODEX),
            v1::ImportStatus::Committed
        );
        setup.session.read_with(cx, |s, _| {
            assert_eq!(s.last_error, None);
            let items = s.import_items(CODEX);
            assert!(items.iter().any(|item| item.copy_ref.is_some()));
        });
        assert_told(&setup, cx, 0);
        assert!(setup.toasts(cx, ToastKind::Error).is_empty());
        assert_eq!(setup.commits_made(), 1);
    }
}

#[gpui::test]
fn a_proven_commit_clears_only_its_own_inline_error(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    for id in [CLAUDE, CODEX] {
        setup.stage_on_host(id, Vec::new());
        setup.settle(cx);
        setup.lose("commit *", lost_after());
        commit_in_wizard(&setup, cx, id);
    }
    let shown = |cx: &TestAppContext| setup.session.read_with(cx, |s, _| s.last_error.clone());
    let words = shown(cx);
    assert!(words.is_some());
    setup.record_commit(cx, CLAUDE);
    setup.settle(cx);
    assert_eq!(shown(cx), words, "the other one failed with the same words");
    assert_told(&setup, cx, 1);
    setup.session.update(cx, |s, cx| {
        s.push_error_toast("Something else", None, cx);
    });
    setup.record_commit(cx, CODEX);
    setup.settle(cx);
    assert_eq!(shown(cx).as_deref(), Some("Something else"));
    assert_told_only(&setup, cx, "Something else");
}

fn assert_told_only(setup: &Setup, cx: &TestAppContext, title: &str) {
    setup.session.read_with(cx, |s, _| {
        let titles: Vec<_> = s.center.log.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, [title]);
    });
}

#[gpui::test]
fn a_conflict_with_the_same_commit_is_no_refusal(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.stage_on_host(CODEX, Vec::new());
    setup.settle(cx);
    let staged = setup.manifest_ref(CODEX);
    setup.commit_on_host(CODEX);
    setup
        .session
        .update(cx, |s, cx| s.commit_import(staged, cx));
    setup.settle(cx);
    assert_eq!(setup.count(&format!("commit {CODEX}")), 2);
    assert_eq!(setup.commits_made(), 1);
    assert_told(&setup, cx, 0);
}

#[gpui::test]
fn a_lost_answer_of_a_plain_import_is_made_up_for(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.lose("commit *", lost_after());
    let history = vec![import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    assert_told(&setup, cx, 1);
    setup.record_commit(cx, CODEX);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.commits_made(), 1);
    assert_eq!(setup.count_all("commit"), 1);
    assert_told(&setup, cx, 0);
}

#[gpui::test]
fn a_commit_that_never_reached_the_host_is_called_off(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.lose("commit *", Loss::default());
    start_restage(&setup, cx);
    setup.finish(cx);
    let first = sent_manifest(&setup);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    let reason = setup.session.read_with(cx, |s, _| error_of(s, CODEX));
    assert!(reason.contains("was called off"), "{reason}");
    assert_eq!(setup.status(&first), v1::ImportStatus::Cancelled);
    assert_told(&setup, cx, 1);
    setup.reconnect(cx);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]), "a clean end");

    setup.session.update(cx, |s, cx| {
        assert!(s.retry_history_import(CODEX, cx));
    });
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!((setup.commits_made(), setup.count_all("preview")), (1, 2));
    assert_told(&setup, cx, 0);
}

#[gpui::test]
fn a_recorded_commit_needs_no_list(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold("commit *");
    start_restage(&setup, cx);
    setup.settle(cx);
    let new = sent_manifest(&setup);
    setup.lose("items *", Loss::default());
    setup.omit(&[&new, CODEX]);
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    setup.omit(&[]);
    assert_finished(&setup, cx, &new);
    assert_eq!(setup.count(&format!("cancel {new}")), 0);
}

#[gpui::test]
fn items_whose_list_was_lost_on_the_way_are_read_again(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold("commit *");
    start_restage(&setup, cx);
    setup.settle(cx);
    let loss = Loss {
        breaks_link: true,
        ..lost_after()
    };
    setup.lose("items *", loss);
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    let new = sent_manifest(&setup);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    setup.reconnect(cx);
    setup.finish(cx);
    assert_finished(&setup, cx, &new);
}
