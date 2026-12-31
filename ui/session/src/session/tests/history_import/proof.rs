//! What proves the end of an import, what does not, and that nothing goes further than on a click.

use std::sync::Arc;

use akort_client::StoreSnapshot;
use akort_client::shadow::atlas::{IMPORT_SHADOW_CLAUDE as CLAUDE, IMPORT_SHADOW_CODEX as CODEX};
use gpui::TestAppContext;
use tokio::sync::oneshot;

use super::host::{Loss, Setup};
use super::overlap::{import_items, item_id, restage};
use super::sent::{assert_finished, assert_told, lost_after, sent_manifest, start_restage};
use super::{error_of, import, listed, run};
use crate::command_center::{RecentQuery, recent};
use crate::session::HistoryImportPhase::{Cancelled, Failed, Queued, Running, Succeeded};
use crate::session::{Failure, ToastKind};
use crate::v1;

/// The host does what was asked; its answer is lost when the sender is used.
fn held_after() -> (oneshot::Sender<()>, Loss) {
    let (release, held) = oneshot::channel();
    let loss = Loss {
        held: Some(held),
        ..lost_after()
    };
    (release, loss)
}

fn reason(setup: &Setup, cx: &TestAppContext) -> String {
    setup.session.read_with(cx, |s, _| error_of(s, CODEX))
}

fn retry(setup: &Setup, cx: &mut TestAppContext) {
    setup.session.update(cx, |s, cx| {
        assert!(s.retry_history_import(CODEX, cx));
    });
    setup.finish(cx);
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
    assert!(reason(&setup, cx).contains("ended early"));
    // The rows of earlier lists still have it, and prove nothing.
    assert_eq!(cached_status(&setup, cx, CODEX), v1::ImportStatus::Staged);
    assert_eq!(setup.count(&cancel), 1);

    setup.omit(&[]);
    setup.reconnect(cx);
    setup.finish(cx);
    assert_eq!(setup.count(&cancel), 1, "the whole list shows it cancelled");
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
        let reason = reason(setup, cx);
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
fn an_original_that_is_already_cancelled_is_done(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold(&format!("cancel {CODEX}"));
    start_restage(&setup, cx);
    setup.settle(cx);
    // Another cancel comes first, so this one meets a conflict.
    setup.cancel_on_host(CODEX);
    release.send(()).expect("the cancel waits");
    setup.finish(cx);
    let new = sent_manifest(&setup);
    assert_finished(&setup, cx, &new);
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
        }
        let before = setup.listings();
        lose.send(()).expect("the answer waits");
        if !is_row_first {
            setup.until(cx, |s| s.last_error.is_some());
            assert_told(&setup, cx, 1);
            // Dismissing the row leaves the inline error, which the proof still ends.
            setup.session.update(cx, |s, cx| {
                let key = recent::items(s, &RecentQuery::default())[0].keys.clone();
                s.dismiss_event(&key, cx);
            });
            // The row of another import changes nothing.
            setup.record_commit(cx, CLAUDE);
            setup.settle(cx);
            assert!(setup.session.read_with(cx, |s, _| s.last_error.is_some()));
            assert_eq!(cached_status(&setup, cx, CODEX), v1::ImportStatus::Staged);
            setup.record_commit(cx, CODEX);
        }
        setup.until(cx, |s| {
            let manifest = s.import_manifest(CODEX).expect("a manifest");
            manifest.status() == v1::ImportStatus::Committed
        });
        setup.settle(cx);
        assert_eq!(setup.listings(), before + 1, "one normal read");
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
        s.report_failure(Failure::action("Something else", None), cx);
    });
    setup.record_commit(cx, CODEX);
    setup.settle(cx);
    assert_eq!(shown(cx).as_deref(), Some("Something else"));
    setup.session.read_with(cx, |s, _| {
        let titles: Vec<_> = s.center.log.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, ["Something else"]);
    });
}

#[gpui::test]
fn the_journal_is_searched_only_when_it_is_a_new_one(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.record_commit(cx, CODEX);
    setup.settle(cx);
    setup.session.update(cx, |s, cx| {
        s.report_failure(Failure::action("Lost", None).with_manifest(CODEX), cx);
        s.publish_edit_for_test(|_| {}, cx);
        assert_eq!(s.center.log.len(), 1, "the same journal");
        let copy = |next: &mut StoreSnapshot| {
            next.activity = Arc::new((*next.activity).clone());
        };
        s.publish_edit_for_test(copy, cx);
        assert!(s.center.log.is_empty(), "a new one");
    });
}

#[gpui::test]
fn a_commit_without_an_answer_holds_the_queue_whatever_the_journal_says(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let (lose, loss) = held_after();
    setup.lose(&format!("commit {CLAUDE}"), loss);
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.settle(cx);
    setup.record_commit(cx, CLAUDE);
    setup.settle(cx);
    let waiting = [(CLAUDE, Running), (CODEX, Queued)];
    assert_eq!(setup.phases(cx), listed(&waiting));
    lose.send(()).expect("the call still waits");
    setup.finish(cx);
    let done = [(CLAUDE, Succeeded), (CODEX, Succeeded)];
    assert_eq!(setup.phases(cx), listed(&done));
    assert_eq!(setup.count(&format!("commit {CLAUDE}")), 1);
    assert_told(&setup, cx, 0);
    assert_eq!(setup.toasts(cx, ToastKind::Info), ["History imported"]);
}

#[gpui::test]
fn a_commit_that_never_reached_the_host_leaves_nothing_behind(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.lose("commit *", Loss::default());
    start_restage(&setup, cx);
    setup.finish(cx);
    let first = sent_manifest(&setup);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    assert_eq!(setup.status(&first), v1::ImportStatus::Cancelled);
    assert_told(&setup, cx, 1);
    setup.reconnect(cx);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]), "no proof");

    retry(&setup, cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!((setup.commits_made(), setup.count_all("preview")), (1, 2));
    assert_told(&setup, cx, 0);
}

#[gpui::test]
fn without_a_click_nothing_is_committed_again(cx: &mut TestAppContext) {
    for is_restage in [false, true] {
        let setup = Setup::open(cx);
        // The journal tells of a commit the host does not have, as after a restored backup.
        setup.lose("commit *", Loss::default());
        if is_restage {
            setup.lose("cancel *", Loss::default());
            start_restage(&setup, cx);
        } else {
            let history = vec![import(&setup, CODEX)];
            run(&setup, cx, Vec::new(), history);
        }
        setup.finish(cx);
        let sent = sent_manifest(&setup);
        setup.record_commit(cx, &sent);
        setup.finish(cx);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
        let reason = reason(&setup, cx);
        assert!(reason.contains("no longer shows"), "{reason}");
        assert_eq!(setup.count_all("commit"), 1);
        assert_eq!(setup.count_all("preview"), usize::from(is_restage));

        retry(&setup, cx);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
        assert_eq!(setup.commits_made(), 1);
        assert_told(&setup, cx, 0);
    }
}

#[gpui::test]
fn another_workspace_of_a_manifest_committed_meanwhile_is_not_skipped(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let items = setup.read_import(CODEX);
    setup.stage_on_host(CODEX, vec![item_id(&items[0])]);
    setup.settle(cx);
    // What the wizard makes of the lists it has.
    let second = restage(&setup, CODEX, &items[1].source_path);
    setup.lose("commit *", lost_after());
    commit_in_wizard(&setup, cx, CODEX);
    setup.record_commit(cx, CODEX);
    run(&setup, cx, Vec::new(), vec![second]);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    let reason = reason(&setup, cx);
    assert!(
        reason.contains("without some of the selected items"),
        "{reason}"
    );
    assert_told(&setup, cx, 1);
}

#[gpui::test]
fn a_replacement_that_could_not_be_cancelled_blocks_no_new_selection(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold("commit *");
    setup.refuse_next("commit *");
    start_restage(&setup, cx);
    setup.settle(cx);
    let replacement = sent_manifest(&setup);
    // It is not among the manifests a list shows, and its cancel gets no answer.
    setup.omit(&[&replacement]);
    setup.lose(&format!("cancel {replacement}"), Loss::default());
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));

    let second = setup.read_import(CODEX)[1].source_path.clone();
    let history = vec![restage(&setup, CODEX, &second)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.commits_made(), 1);
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
    assert_told(&setup, cx, 0);
}
