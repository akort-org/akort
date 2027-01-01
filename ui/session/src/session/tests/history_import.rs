//! Workspaces open first and setup moves on; their history follows in the background.

mod committed;
mod host;
mod imported_items;
mod overlap;
mod partial_restage;
mod told;
mod unknown_projects;

use akort_client::shadow::atlas::{
    IMPORT_SHADOW_CLAUDE as CLAUDE, IMPORT_SHADOW_CODEX as CODEX, IMPORT_SHADOW_T3 as T3,
};
use gpui::TestAppContext;

use self::host::Setup;
use crate::session::HistoryImportPhase::{self, Cancelled, Failed, Queued, Running, Succeeded};
use crate::session::{
    DesktopSession, ManagementView, OnboardingBatchPhase, OnboardingStep, ToastKind,
    WorkspaceImportOp, WorkspaceImportPlan,
};
use crate::test_support::TestDir;
use crate::v1;

const ON_WORKSPACES: Option<ManagementView> =
    Some(ManagementView::Onboarding(OnboardingStep::Project));
const ON_START: Option<ManagementView> = Some(ManagementView::Onboarding(OnboardingStep::Launch));
const GONE: &str = "/nonexistent/akort-gone";

fn folder(path: &str, has_history: bool) -> WorkspaceImportOp {
    WorkspaceImportOp::ImportLocalRepo {
        label: "folder".into(),
        canonical_path: path.into(),
        has_history,
    }
}

fn import(setup: &Setup, id: &str) -> WorkspaceImportOp {
    WorkspaceImportOp::StageAndCommit {
        label: id.into(),
        manifest_ref: setup.manifest_ref(id),
        selected_item_ids: Vec::new(),
        policy: v1::DuplicatePolicy::Skip,
    }
}

fn discard(setup: &Setup, id: &str) -> WorkspaceImportOp {
    WorkspaceImportOp::CancelUnselectedManifest {
        label: id.into(),
        manifest_ref: setup.manifest_ref(id),
    }
}

/// Continues from the workspace step.
fn run(
    setup: &Setup,
    cx: &mut TestAppContext,
    open: Vec<WorkspaceImportOp>,
    history: Vec<WorkspaceImportOp>,
) {
    setup.session.update(cx, |s, cx| {
        s.active_management = ON_WORKSPACES;
        let plan = WorkspaceImportPlan { open, history };
        s.run_workspace_import_plan(plan, Some(OnboardingStep::Launch), cx);
    });
}

fn opened(session: &DesktopSession) -> bool {
    session.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Succeeded
}

fn has_project_at(session: &DesktopSession, path: &str) -> bool {
    session.all_projects().iter().any(|project| {
        let workspace = project.workspace_ref.as_ref();
        workspace.is_some_and(|workspace| workspace.id == path)
    })
}

fn error_of(session: &DesktopSession, id: &str) -> String {
    let mut sources = session.history_import.sources().iter();
    let source = sources.find(|source| source.id == id).expect("a source");
    source.error.clone().unwrap_or_default()
}

fn listed(phases: &[(&str, HistoryImportPhase)]) -> Vec<(String, HistoryImportPhase)> {
    phases
        .iter()
        .map(|(id, phase)| ((*id).to_owned(), *phase))
        .collect()
}

#[gpui::test]
fn setup_moves_on_with_its_projects_while_history_still_runs(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let dir = TestDir::new();
    let path = dir.path().to_string_lossy().into_owned();
    setup.seed_folder(&path);
    let release_claude = setup.hold_commit(CLAUDE);
    let release_codex = setup.hold_commit(CODEX);
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, vec![folder(&path, true)], history);
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.active_management, ON_WORKSPACES);
        assert!(s.is_workspace_import_busy());
        assert!(s.history_import.sources().is_empty(), "opening comes first");
    });

    setup.until(cx, |s| s.active_management == ON_START);
    setup.session.read_with(cx, |s, _| {
        assert!(has_project_at(s, &path) && s.projects_loaded);
        let batch = &s.onboarding_workspaces_batch;
        assert_eq!((batch.total, batch.succeeded, batch.failed), (1, 1, 0));
        assert!(batch.deferred.is_empty());
        assert!(s.is_workspace_import_busy());
    });
    setup.settle(cx);
    assert_eq!(
        setup.phases(cx),
        listed(&[(CLAUDE, Running), (CODEX, Queued)])
    );
    assert_eq!(setup.count(&format!("stage {CODEX}")), 0, "one at a time");

    let missions = |s: &DesktopSession| s.snapshot.missions.len();
    let before = setup.session.read_with(cx, |s, _| missions(s));
    release_claude.send(()).expect("the commit waits");
    setup.until(cx, |s| {
        s.history_import
            .current()
            .is_some_and(|source| source.id == CODEX)
    });
    setup.until(cx, |s| missions(s) > before);
    assert_eq!(
        setup.phases(cx),
        listed(&[(CLAUDE, Succeeded), (CODEX, Running)])
    );
    assert!(setup.toasts(cx, ToastKind::Info).is_empty(), "not done yet");

    release_codex.send(()).expect("the commit waits");
    setup.finish(cx);
    setup.session.read_with(cx, |s, _| {
        let summary = s.history_import.summary();
        assert_eq!((summary.total, summary.succeeded), (2, 2));
        assert!(!s.history_import.is_active() && s.history_import.current().is_none());
    });
    assert_eq!(setup.toasts(cx, ToastKind::Info), ["History imported"]);
    assert!(setup.toasts(cx, ToastKind::Error).is_empty());
}

#[gpui::test]
fn a_failed_source_is_shown_and_the_next_one_runs(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.refuse_next(&format!("commit {CLAUDE}"));
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    assert_eq!(
        setup.phases(cx),
        listed(&[(CLAUDE, Failed), (CODEX, Succeeded)])
    );
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.active_management, ON_START);
        assert_eq!(s.history_import.failures().count(), 1);
        assert_eq!(error_of(s, CLAUDE), "blocked", "its label is not repeated");
    });
    let title = format!("Couldn't import {CLAUDE} history");
    assert_eq!(setup.toasts(cx, ToastKind::Error), [title]);
    assert!(setup.toasts(cx, ToastKind::Info).is_empty());
}

#[gpui::test]
fn a_folder_that_cannot_open_keeps_setup_there_and_starts_no_history(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let history = vec![import(&setup, CLAUDE)];
    run(&setup, cx, vec![folder(GONE, false)], history);
    setup.until(cx, |s| {
        s.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Failed
    });
    setup.settle(cx);
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.active_management, ON_WORKSPACES);
        let batch = &s.onboarding_workspaces_batch;
        assert_eq!((batch.completed, batch.failed), (1, 1));
        assert!(batch.errors[0].contains(GONE), "{:?}", batch.errors);
        assert!(s.history_import.sources().is_empty() && !s.is_workspace_import_busy());
    });
    assert!(setup.calls().is_empty());
}

#[gpui::test]
fn a_project_list_that_cannot_be_read_keeps_setup_there(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let dir = TestDir::new();
    let path = dir.path().to_string_lossy().into_owned();
    setup.seed_folder(&path);
    setup.fail_project_reads();
    let history = vec![import(&setup, CLAUDE)];
    run(&setup, cx, vec![folder(&path, false)], history);
    setup.until(cx, |s| {
        s.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Failed
    });
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.active_management, ON_WORKSPACES);
        assert!(s.onboarding_workspaces_batch.errors[0].contains("host down"));
        assert!(s.projects_error.is_some() && s.history_import.sources().is_empty());
    });
}

#[gpui::test]
fn a_project_list_that_ends_early_keeps_setup_there(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let dir = TestDir::new();
    let path = dir.path().to_string_lossy().into_owned();
    setup.seed_folder(&path);
    setup.end_project_lists_early();
    let history = vec![import(&setup, CLAUDE)];
    run(&setup, cx, vec![folder(&path, false)], history);
    setup.until(cx, |s| {
        s.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Failed
    });
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.active_management, ON_WORKSPACES);
        let errors = &s.onboarding_workspaces_batch.errors;
        assert!(errors[0].contains("ended early"), "{errors:?}");
        assert!(s.history_import.sources().is_empty());
    });
}

#[gpui::test]
fn folders_covered_by_history_are_left_to_it(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let refused = TestDir::new();
    let refused = refused.path().to_string_lossy().into_owned();
    let open = vec![folder(GONE, true), folder(&refused, true)];
    let history = vec![import(&setup, CODEX)];
    run(&setup, cx, open, history);
    setup.until(cx, opened);
    setup.finish(cx);
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.active_management, ON_START);
        let batch = &s.onboarding_workspaces_batch;
        assert_eq!(batch.deferred, ["folder", "folder"]);
        let counts = (batch.completed, batch.succeeded, batch.failed);
        assert_eq!(counts, (2, 0, 0));
        assert!(batch.errors.is_empty());
    });
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
}

#[gpui::test]
fn a_second_plan_opens_and_adds_only_new_history(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold_commit(CLAUDE);
    let first = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    let again = first.clone();
    run(&setup, cx, Vec::new(), first);
    setup.settle(cx);

    let dir = TestDir::new();
    let path = dir.path().to_string_lossy().into_owned();
    setup.seed_folder(&path);
    let mut second = again;
    second.push(import(&setup, T3));
    run(&setup, cx, vec![folder(&path, false)], second);
    setup.until(cx, |s| s.active_management == ON_START);
    setup.settle(cx);
    setup
        .session
        .read_with(cx, |s, _| assert!(has_project_at(s, &path)));
    let expected = [(CLAUDE, Running), (CODEX, Queued), (T3, Queued)];
    assert_eq!(setup.phases(cx), listed(&expected));

    release.send(()).expect("the commit waits");
    setup.finish(cx);
    for id in [CLAUDE, CODEX, T3] {
        assert_eq!(setup.count(&format!("commit {id}")), 1, "{id}");
    }
    assert_eq!(setup.toasts(cx, ToastKind::Info), ["History imported"]);
}

#[gpui::test]
fn a_retry_commits_what_was_staged_already(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.refuse_next(&format!("commit {CODEX}"));
    let history = vec![import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));

    setup.session.update(cx, |s, cx| {
        assert!(!s.retry_history_import("unknown", cx));
        assert!(!s.cancel_history_import(CODEX, cx), "it is not queued");
        assert!(s.retry_history_import(CODEX, cx));
        assert!(!s.retry_history_import(CODEX, cx), "it is queued already");
        assert_eq!(error_of(s, CODEX), "");
    });
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(setup.count(&format!("stage {CODEX}")), 1);
    assert_eq!(setup.count(&format!("commit {CODEX}")), 2);
}

#[gpui::test]
fn a_retry_of_a_cancelled_manifest_says_why_it_fails(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.refuse_next(&format!("stage {CODEX}"));
    let history = vec![import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    setup.cancel_on_host(CODEX);
    setup.session.update(cx, |s, cx| {
        assert!(s.retry_history_import(CODEX, cx));
    });
    setup.finish(cx);
    setup.session.read_with(cx, |s, _| {
        assert_eq!(s.history_import.summary().failed, 1);
        assert!(error_of(s, CODEX).contains("was cancelled"));
    });
    assert_eq!(setup.count(&format!("stage {CODEX}")), 1);
}

#[gpui::test]
fn only_a_queued_source_can_be_cancelled(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold_commit(CLAUDE);
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.settle(cx);
    setup.session.update(cx, |s, cx| {
        assert!(!s.cancel_history_import(CLAUDE, cx), "it runs");
        assert!(s.cancel_history_import(CODEX, cx));
    });
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    assert_eq!(
        setup.phases(cx),
        listed(&[(CLAUDE, Succeeded), (CODEX, Cancelled)])
    );
    assert_eq!(setup.count(&format!("stage {CODEX}")), 0);
    assert!(setup.toasts(cx, ToastKind::Info).is_empty());
}

#[gpui::test]
fn leaving_setup_does_not_stop_the_history(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold_commit(CLAUDE);
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.settle(cx);
    setup.session.update(cx, |s, cx| {
        s.active_management = None;
        cx.notify();
    });
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    assert_eq!(
        setup.phases(cx),
        listed(&[(CLAUDE, Succeeded), (CODEX, Succeeded)])
    );
    setup
        .session
        .read_with(cx, |s, _| assert_eq!(s.active_management, None));
}

#[gpui::test]
fn unselected_manifests_are_cancelled_last_and_listed_only_on_failure(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.refuse_next(&format!("cancel {T3}"));
    let history = vec![
        discard(&setup, T3),
        discard(&setup, CLAUDE),
        import(&setup, CODEX),
    ];
    run(&setup, cx, Vec::new(), history);
    setup.settle(cx);
    setup.until(cx, |s| s.history_import.failures().count() == 1);
    setup.settle(cx);
    assert_eq!(
        setup.phases(cx),
        listed(&[(CODEX, Succeeded), (T3, Failed)])
    );
    let calls = [
        format!("stage {CODEX}"),
        format!("commit {CODEX}"),
        format!("cancel {T3}"),
        format!("cancel {CLAUDE}"),
    ];
    assert_eq!(setup.calls(), calls);
}

#[gpui::test]
fn an_empty_plan_moves_on_and_lists_no_history(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    run(&setup, cx, Vec::new(), Vec::new());
    setup.session.read_with(cx, |s, _| {
        assert!(opened(s) && s.active_management == ON_START);
        assert!(s.history_import.sources().is_empty() && !s.is_workspace_import_busy());
    });
}
