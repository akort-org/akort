//! Plans that meet a running import, and manifests that moved before their import ran.

use akort_client::shadow::atlas::{IMPORT_SHADOW_CLAUDE as CLAUDE, IMPORT_SHADOW_CODEX as CODEX};
use gpui::TestAppContext;

use super::host::Setup;
use super::{GONE, discard, error_of, folder, import, listed, run};
use crate::session::HistoryImportPhase::{Cancelled, Failed, Queued, Running, Succeeded};
use crate::session::{OnboardingBatchPhase, ToastKind, WorkspaceImportOp};
use crate::test_support::TestDir;
use crate::v1;

const CHANGED: &str = "the selection was changed elsewhere; review it and import again";

pub(super) fn item_id(item: &v1::ImportItem) -> String {
    item.r#ref.as_ref().expect("a ref").id.clone()
}

pub(super) fn import_items(setup: &Setup, id: &str, ids: Vec<String>) -> WorkspaceImportOp {
    WorkspaceImportOp::StageAndCommit {
        label: id.into(),
        manifest_ref: setup.manifest_ref(id),
        selected_item_ids: ids,
        policy: v1::DuplicatePolicy::Skip,
    }
}

pub(super) fn commit(setup: &Setup, id: &str) -> WorkspaceImportOp {
    WorkspaceImportOp::CommitStaged {
        label: id.into(),
        manifest_ref: setup.manifest_ref(id),
    }
}

/// Imports only one item of a staged manifest instead.
pub(super) fn restage(setup: &Setup, id: &str, source_path: &str) -> WorkspaceImportOp {
    let source_ref = setup.source_ref(id);
    WorkspaceImportOp::RestageAndCommit {
        label: id.into(),
        manifest_ref: setup.manifest_ref(id),
        source_ref,
        selected_source_paths: vec![source_path.to_owned()],
        policy: v1::DuplicatePolicy::Skip,
    }
}

fn selected(items: &[v1::ImportItem]) -> usize {
    items.iter().filter(|i| i.selected == Some(true)).count()
}

fn info_titles(setup: &Setup, cx: &TestAppContext) -> Vec<String> {
    setup.toasts(cx, ToastKind::Info)
}

#[gpui::test]
fn an_import_that_ends_while_the_next_plan_opens_stays_done(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.read_import(CLAUDE);
    let release_commit = setup.hold_commit(CLAUDE);
    let first = vec![import(&setup, CLAUDE)];
    run(&setup, cx, Vec::new(), first);
    setup.settle(cx);
    let items = setup.read_import(CLAUDE);
    setup.settle(cx);
    assert_eq!(selected(&items), items.len(), "the import staged them");

    let dir = TestDir::new();
    let path = dir.path().to_string_lossy().into_owned();
    setup.seed_folder(&path);
    let release_open = setup.hold(&format!("preview {path}"));
    let second = vec![commit(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, vec![folder(&path, false)], second);
    setup.settle(cx);
    release_commit.send(()).expect("the commit waits");
    setup.until(cx, |s| !s.history_import.is_active());
    setup.settle(cx);
    assert_eq!(setup.phases(cx), listed(&[(CLAUDE, Succeeded)]));

    release_open.send(()).expect("the folder waits");
    setup.finish(cx);
    let expected = [(CLAUDE, Succeeded), (CODEX, Succeeded)];
    assert_eq!(setup.phases(cx), listed(&expected));
    assert_eq!(setup.count(&format!("commit {CLAUDE}")), 1);
    assert!(setup.toasts(cx, ToastKind::Error).is_empty());
}

#[gpui::test]
fn an_op_for_a_committed_manifest_submits_nothing(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.stage_on_host(CODEX, Vec::new());
    let outdated = commit(&setup, CODEX);
    setup.commit_on_host(CODEX);
    run(&setup, cx, Vec::new(), vec![outdated]);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.count(&format!("commit {CODEX}")), 1);
}

#[gpui::test]
fn a_manifest_committed_with_fewer_items_is_no_success(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let ids: Vec<_> = setup.read_import(CODEX).iter().map(item_id).collect();
    let wanted = import_items(&setup, CODEX, ids[..2].to_vec());
    setup.stage_on_host(CODEX, ids[..1].to_vec());
    setup.commit_on_host(CODEX);
    run(&setup, cx, Vec::new(), vec![wanted]);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    setup.session.read_with(cx, |s, _| {
        assert!(error_of(s, CODEX).contains("without some of the selected items"));
    });
}

#[gpui::test]
fn a_restage_waits_for_the_running_import(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let path = setup.read_import(CODEX)[0].source_path.clone();
    setup.stage_on_host(CODEX, Vec::new());
    let release = setup.hold_commit(CLAUDE);
    let first = vec![import(&setup, CLAUDE)];
    run(&setup, cx, Vec::new(), first);
    setup.settle(cx);
    let second = vec![restage(&setup, CODEX, &path)];
    run(&setup, cx, Vec::new(), second);
    setup.settle(cx);
    let waiting = [(CLAUDE, Running), (CODEX, Queued)];
    assert_eq!(setup.phases(cx), listed(&waiting));

    release.send(()).expect("the commit waits");
    setup.finish(cx);
    let done = [(CLAUDE, Succeeded), (CODEX, Succeeded)];
    assert_eq!(setup.phases(cx), listed(&done));
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled, "replaced");
}

#[gpui::test]
fn a_restage_fails_while_a_preview_of_its_source_is_open(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let path = setup.read_import(CODEX)[0].source_path.clone();
    setup.stage_on_host(CODEX, Vec::new());
    let source_ref = setup.source_ref(CODEX);
    let release = setup.hold(&format!("preview {}", source_ref.id));
    setup.session.update(cx, |s, cx| {
        let preview = s.import_preview_command(source_ref).expect("a source");
        s.preview_import_then(preview, cx, |_, _, _| {}, |_, _, _| {});
    });
    let history = vec![restage(&setup, CODEX, &path)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
    setup.session.read_with(cx, |s, _| {
        assert!(error_of(s, CODEX).contains("no answer yet"));
    });

    release.send(()).expect("the preview waits");
    setup.settle(cx);
    setup.session.update(cx, |s, cx| {
        assert!(s.retry_history_import(CODEX, cx));
    });
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
}

#[gpui::test]
fn a_queued_import_takes_a_changed_selection(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let ids: Vec<_> = setup.read_import(CODEX).iter().map(item_id).collect();
    let release = setup.hold_commit(CLAUDE);
    let first = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), first);
    setup.settle(cx);
    let second = vec![import_items(&setup, CODEX, ids[..1].to_vec())];
    run(&setup, cx, Vec::new(), second);
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    let done = [(CLAUDE, Succeeded), (CODEX, Succeeded)];
    assert_eq!(setup.phases(cx), listed(&done));
    assert_eq!(selected(&setup.read_import(CODEX)), 1);
    assert_eq!(info_titles(&setup, cx), ["History imported"]);
}

#[gpui::test]
fn a_running_import_keeps_its_selection_and_says_so(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let items = setup.read_import(CLAUDE);
    let release = setup.hold_commit(CLAUDE);
    let first = vec![import(&setup, CLAUDE)];
    let same = first.clone();
    run(&setup, cx, Vec::new(), first);
    setup.settle(cx);
    run(&setup, cx, Vec::new(), same);
    assert!(info_titles(&setup, cx).is_empty(), "nothing changed");

    let changed = vec![import_items(&setup, CLAUDE, vec![item_id(&items[0])])];
    run(&setup, cx, Vec::new(), changed);
    let title = format!("Changed {CLAUDE} selection not applied");
    assert_eq!(info_titles(&setup, cx), std::slice::from_ref(&title));
    let dropped = vec![discard(&setup, CLAUDE)];
    run(&setup, cx, Vec::new(), dropped);
    assert_eq!(
        info_titles(&setup, cx),
        [title],
        "a late discard is only logged"
    );

    release.send(()).expect("the commit waits");
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CLAUDE, Succeeded)]));
    assert_eq!(selected(&setup.read_import(CLAUDE)), items.len());
    assert_eq!(setup.count(&format!("cancel {CLAUDE}")), 0);
}

#[gpui::test]
fn a_queued_import_that_is_deselected_is_discarded(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold_commit(CLAUDE);
    let first = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), first);
    setup.settle(cx);
    let second = vec![discard(&setup, CODEX)];
    run(&setup, cx, Vec::new(), second);
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    let done = [(CLAUDE, Succeeded), (CODEX, Cancelled)];
    assert_eq!(setup.phases(cx), listed(&done));
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
    assert_eq!(setup.count(&format!("stage {CODEX}")), 0);
}

#[gpui::test]
fn a_selection_staged_elsewhere_is_never_committed(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let ids: Vec<_> = setup.read_import(CODEX).iter().map(item_id).collect();
    let release = setup.hold_commit(CLAUDE);
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.settle(cx);
    setup.stage_on_host(CODEX, ids[..1].to_vec());
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    for _ in 0..2 {
        let done = [(CLAUDE, Succeeded), (CODEX, Failed)];
        assert_eq!(setup.phases(cx), listed(&done));
        setup.session.update(cx, |s, cx| {
            assert_eq!(error_of(s, CODEX), CHANGED);
            assert!(s.retry_history_import(CODEX, cx));
        });
        setup.finish(cx);
    }
    assert_eq!(setup.count(&format!("commit {CODEX}")), 0);
}

#[gpui::test]
fn ops_made_for_another_revision_touch_nothing(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let path = setup.read_import(CODEX)[0].source_path.clone();
    let outdated = [commit(&setup, CODEX), restage(&setup, CODEX, &path)];
    setup.stage_on_host(CODEX, Vec::new());
    for op in outdated {
        run(&setup, cx, Vec::new(), vec![op]);
        setup.finish(cx);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
        setup
            .session
            .read_with(cx, |s, _| assert_eq!(error_of(s, CODEX), CHANGED));
    }
    assert_eq!(setup.calls(), [format!("stage {CODEX}")], "only the host's");
}

#[gpui::test]
fn a_plan_that_cannot_open_leaves_the_queued_history_alone(cx: &mut TestAppContext) {
    for is_discard in [false, true] {
        let setup = Setup::open(cx);
        let items = setup.read_import(CODEX);
        let release = setup.hold_commit(CLAUDE);
        let first = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
        run(&setup, cx, Vec::new(), first);
        setup.settle(cx);
        let second = match is_discard {
            true => discard(&setup, CODEX),
            false => import_items(&setup, CODEX, vec![item_id(&items[0])]),
        };
        run(&setup, cx, vec![folder(GONE, false)], vec![second]);
        setup.until(cx, |s| {
            s.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Failed
        });
        let waiting = [(CLAUDE, Running), (CODEX, Queued)];
        assert_eq!(setup.phases(cx), listed(&waiting));
        assert!(info_titles(&setup, cx).is_empty());

        release.send(()).expect("the commit waits");
        setup.finish(cx);
        let done = [(CLAUDE, Succeeded), (CODEX, Succeeded)];
        assert_eq!(setup.phases(cx), listed(&done));
        assert_eq!(selected(&setup.read_import(CODEX)), items.len());
        assert_eq!(setup.count_all("cancel"), 0);
        assert_eq!(info_titles(&setup, cx), ["History imported"]);
    }
}

#[gpui::test]
fn a_failed_plan_keeps_an_earlier_discard(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold_commit(CLAUDE);
    let first = vec![import(&setup, CLAUDE), discard(&setup, CODEX)];
    run(&setup, cx, Vec::new(), first);
    setup.settle(cx);
    let second = vec![import(&setup, CODEX)];
    run(&setup, cx, vec![folder(GONE, false)], second);
    setup.settle(cx);
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
}

#[gpui::test]
fn a_change_that_opens_after_its_import_ran_is_not_applied(cx: &mut TestAppContext) {
    for (is_discard, is_running) in [(false, false), (false, true), (true, false), (true, true)] {
        let setup = Setup::open(cx);
        let items = setup.read_import(CODEX);
        let release_claude = setup.hold_commit(CLAUDE);
        let release_codex = setup.hold_commit(CODEX);
        let first = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
        run(&setup, cx, Vec::new(), first);
        setup.settle(cx);

        let dir = TestDir::new();
        let path = dir.path().to_string_lossy().into_owned();
        setup.seed_folder(&path);
        let release_open = setup.hold(&format!("preview {path}"));
        let second = match is_discard {
            true => discard(&setup, CODEX),
            false => import_items(&setup, CODEX, vec![item_id(&items[0])]),
        };
        run(&setup, cx, vec![folder(&path, false)], vec![second]);
        release_claude.send(()).expect("the commit waits");
        setup.settle(cx);
        let mut release_codex = Some(release_codex);
        if !is_running {
            let release = release_codex.take().expect("held");
            release.send(()).expect("the commit waits");
            setup.until(cx, |s| !s.history_import.is_active());
        }
        release_open.send(()).expect("the folder waits");
        setup.until(cx, |s| {
            s.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Succeeded
        });
        drop(release_codex);
        setup.finish(cx);

        let done = [(CLAUDE, Succeeded), (CODEX, Succeeded)];
        assert_eq!(setup.phases(cx), listed(&done));
        assert_eq!(selected(&setup.read_import(CODEX)), items.len());
        let commits = setup.count(&format!("commit {CODEX}"));
        assert_eq!((commits, setup.count_all("cancel")), (1, 0));
        let title = format!("Changed {CODEX} selection not applied");
        assert_eq!(info_titles(&setup, cx).contains(&title), !is_discard);
    }
}
