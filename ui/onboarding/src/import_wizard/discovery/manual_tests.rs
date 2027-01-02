//! Previews the user asks for obey the same rule: one source, at most one open preview.

use super::previews::{DEADLINE, held_preview, on_disk, overdue_preview};
use super::*;

const RUNNING: &str = "An earlier preview of this source is still running";
const UNLISTED: &str = "An earlier preview of this source is not listed yet. Refresh first";

/// A settled session that found nothing on disk, with a source the user may preview.
fn idle(cx: &mut TestAppContext) -> Live {
    let live = Live::open(cx);
    live.seed(Codex);
    live.scan_finds(cx, found(&[], &["a"]), |cx| live.drive(cx));
    live.settle(cx);
    live
}

fn refresh(live: &Live, cx: &mut TestAppContext) -> DiscoveryStatus {
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    statuses(&live.settle(cx))[3]
}

#[gpui::test]
fn a_refresh_waits_for_a_manual_preview(cx: &mut TestAppContext) {
    let live = idle(cx);
    let gate = live.hold("codex");
    live.preview(cx, Codex);
    live.wait_for(cx, "codex", 1);
    assert!(!live.summary(cx).scanning, "the picker stays");
    live.preview(cx, Codex);
    assert_eq!(
        live.error(cx).as_deref(),
        Some("A preview of this source is already running")
    );
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    live.pump(cx);
    assert!(live.summary(cx).scanning);
    gate.add_permits(1);
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    assert_eq!((live.count("codex"), live.hosted()), (1, 1));
}

#[gpui::test]
fn a_manual_preview_past_its_deadline_says_so_and_keeps_its_source(cx: &mut TestAppContext) {
    let live = idle(cx);
    let gate = live.hold("codex");
    live.preview(cx, Codex);
    live.wait_for(cx, "codex", 1);
    cx.executor().advance_clock(DEADLINE);
    live.pump(cx);
    let error = live.error(cx).expect("an error");
    assert_eq!(error, "preview import: timed out after 120s");

    live.preview(cx, Codex);
    assert_eq!(live.error(cx).as_deref(), Some(RUNNING));
    assert_eq!(refresh(&live, cx), Failed);
    live.preview(cx, Codex);
    assert_eq!(live.error(cx).as_deref(), Some(RUNNING));

    gate.add_permits(1);
    live.pump(cx);
    live.preview(cx, Codex);
    assert_eq!(live.error(cx).as_deref(), Some(UNLISTED));
    assert_eq!(refresh(&live, cx), Done);
    assert_eq!((live.count("codex"), live.hosted()), (1, 1));
}

#[gpui::test]
fn no_manual_preview_joins_an_overdue_automatic_one(cx: &mut TestAppContext) {
    let (live, gate) = overdue_preview(cx);
    live.preview(cx, Codex);
    assert_eq!(live.error(cx).as_deref(), Some(RUNNING));
    gate.add_permits(1);
    live.pump(cx);
    live.preview(cx, Codex);
    assert_eq!(live.error(cx).as_deref(), Some(UNLISTED));
    assert_eq!(refresh(&live, cx), Done);
    assert_eq!((live.count("codex"), live.hosted()), (1, 1));
}

#[gpui::test]
fn a_click_that_runs_during_discovery_is_refused(cx: &mut TestAppContext) {
    let (live, gate) = held_preview(cx);
    live.preview(cx, Codex);
    assert_eq!(
        live.error(cx).as_deref(),
        Some("Wait for the workspace scan to finish")
    );
    gate.add_permits(1);
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    assert_eq!((live.count("codex"), live.hosted()), (1, 1));
}

#[gpui::test]
fn a_manual_preview_without_an_answer_is_repeated_not_replaced(cx: &mut TestAppContext) {
    let live = idle(cx);
    live.refuse(&["codex"]);
    live.preview(cx, Codex);
    live.pump(cx);
    let error = live.error(cx).expect("an error");
    assert!(error.starts_with("preview import: transport"), "{error}");

    live.refuse(&[]);
    live.preview(cx, Codex);
    assert_eq!(live.error(cx), None);
    live.pump(cx);
    let sent = live.host.previews.lock().clone();
    assert_eq!(sent[0], sent[1], "the same command");
    let straggler = live.client.preview_import(sent[0].clone());
    live.rt.block_on(straggler).expect("the host replays it");
    assert_eq!(refresh(&live, cx), Done);
    assert_eq!((live.count("codex"), live.hosted()), (2, 1));
}

#[gpui::test]
fn a_manual_import_that_was_not_read_is_not_made_twice(cx: &mut TestAppContext) {
    let live = idle(cx);
    live.refuse(&[ITEMS]);
    live.preview(cx, Codex);
    live.wait_for(cx, ITEMS, 1);
    live.pump(cx);
    assert!(live.error(cx).is_some(), "the failed read is shown");
    live.preview(cx, Codex);
    assert_eq!(live.error(cx).as_deref(), Some(UNLISTED));
    live.refuse(&[]);
    assert_eq!(refresh(&live, cx), Done);
    assert_eq!((live.count("codex"), live.hosted()), (1, 1));
}

#[gpui::test]
fn a_refused_manual_preview_shows_why_and_can_be_tried_again(cx: &mut TestAppContext) {
    let live = idle(cx);
    for _ in 0..2 {
        live.preview(cx, ClaudeCode);
        assert_eq!(live.error(cx), None);
        live.pump(cx);
        let error = live.error(cx).expect("an error");
        assert_eq!(error, "preview import: target not found");
    }
    live.update(cx, |s, cx| {
        preview_manually(s, Codex, "/src/../codex", cx);
        assert!(s.last_error.is_some(), "a bad path is named");
    });
    assert_eq!((live.count("codex"), live.hosted()), (0, 0));
}

#[gpui::test]
fn a_folder_preview_never_holds_a_source_back(cx: &mut TestAppContext) {
    let live = idle(cx);
    live.seed_folder("repo", "/src/repo");
    let gate = live.hold("repo");
    live.preview(cx, ImportSourceKind::Repo);
    live.wait_for(cx, "repo", 1);
    live.scan_finds(cx, on_disk(), |cx| live.restart(cx));
    live.pump(cx);
    assert!(live.summary(cx).scanning, "its card could still come");
    cx.executor().advance_clock(DEADLINE);
    assert_eq!(statuses(&live.settle(cx))[3], Done);
    assert_eq!((live.count("codex"), live.count("withdrawn")), (1, 0));
    gate.add_permits(1);
    live.pump(cx);
    assert_eq!(live.hosted(), 2);
}

/// The user picks fewer items of a staged import, which previews its source again.
#[gpui::test]
fn an_import_batch_does_not_preview_a_held_source(cx: &mut TestAppContext) {
    let live = idle(cx);
    let ops = |live: &Live, cx: &mut TestAppContext, kind: ImportSourceKind| {
        let source_ref = v1::Ref {
            kind: kind.as_ref_kind().to_owned(),
            ..a_ref(&source(kind).full_path)
        };
        let ops = [WorkspaceImportOp::RestageAndCommit {
            label: "x".to_owned(),
            manifest_ref: a_ref("m"),
            source_ref,
            selected_source_paths: Vec::new(),
            policy: v1::DuplicatePolicy::Skip,
        }];
        live.update(cx, |s, cx| refused_restage(s, &ops, cx))
    };
    assert_eq!(ops(&live, cx, Codex), None);
    live.refuse(&["codex"]);
    live.preview(cx, Codex);
    live.pump(cx);
    assert!(ops(&live, cx, Codex).is_some(), "an unanswered preview");
    live.refuse(&[]);
    live.hold("codex");
    live.preview(cx, Codex);
    live.wait_for(cx, "codex", 2);
    assert!(ops(&live, cx, Codex).is_some(), "a running preview");
    assert_eq!(ops(&live, cx, ClaudeCode), None);

    live.update(cx, |s, _| {
        s.onboarding_workspaces_batch.phase = OnboardingBatchPhase::Running;
    });
    live.preview(cx, ClaudeCode);
    assert_eq!(
        live.error(cx).as_deref(),
        Some("Wait for the workspace import to finish")
    );
    assert_eq!(live.count("claude_code"), 0);
}

#[gpui::test]
fn continue_says_why_a_changed_staged_import_cannot_go_on(cx: &mut TestAppContext) {
    let live = idle(cx);
    live.preview(cx, Codex);
    live.wait_for(cx, ITEMS, 1);
    live.pump(cx);
    live.update(cx, |s, cx| {
        let previewed = s.import_manifests()[0].r#ref.clone().expect("a ref");
        s.stage_import(previewed, v1::DuplicatePolicy::Skip, cx);
    });
    live.wait_for(cx, ITEMS, 2);
    live.pump(cx);
    live.hold("codex");
    live.preview(cx, Codex);
    live.wait_for(cx, "codex", 2);
    live.pump(cx);
    live.update(cx, |s, cx| {
        let snapshot = Arc::make_mut(&mut s.snapshot);
        for item in Arc::make_mut(&mut snapshot.import_items).values_mut() {
            item.workspace_root = Some("/repos/imported".to_owned());
            item.selected = Some(false);
        }
        set_selected_workspace_paths(["/repos/imported".to_owned()], cx);
        let (plan, _) = build_workspace_import_plan(s, cx);
        assert!(matches!(
            plan.history[..],
            [WorkspaceImportOp::RestageAndCommit { .. }]
        ));
        assert_eq!(trigger_workspace_import(s, cx), 0);
        let batch = &s.onboarding_workspaces_batch;
        assert_eq!(batch.phase, OnboardingBatchPhase::Failed);
        assert_eq!(
            batch.errors,
            ["A preview of this source is already running"]
        );
        assert_eq!(s.last_error, None);
        assert_eq!(s.center.log.len(), 1);
        assert_eq!(s.center.log[0].times, 1);
        assert!(s.toasts.is_empty());

        s.onboarding_workspaces_batch.phase = OnboardingBatchPhase::Running;
        let running = s.onboarding_workspaces_batch.clone();
        assert_eq!(trigger_workspace_import(s, cx), 0);
        assert_eq!(
            s.onboarding_workspaces_batch, running,
            "a click on the frame before keeps the import locked"
        );
    });
    live.pump(cx);
    assert_eq!(live.count("codex"), 2, "no third preview");
}

#[gpui::test]
fn an_unanswered_preview_is_repeated_however_its_path_is_spelled(cx: &mut TestAppContext) {
    let live = idle(cx);
    live.refuse(&["codex"]);
    live.preview(cx, Codex);
    live.pump(cx);
    live.refuse(&[]);
    live.update(cx, |s, cx| preview_manually(s, Codex, "/src/./codex/", cx));
    live.pump(cx);
    let sent = live.host.previews.lock().clone();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1], "the same command");
    assert_eq!(live.hosted(), 1);
}

/// The daemon made the first import, then the app lost both the answer and its own note of the request.
#[gpui::test]
fn a_preview_of_another_folder_never_replaces_an_unanswered_one(cx: &mut TestAppContext) {
    let live = idle(cx);
    let item = r#"{"source_path":"/src/y#t1","turns":[{"assistant":false,"text":"hi"}]}"#;
    live.seed_path("codex", "/src/other".to_owned(), vec![item.to_owned()]);
    live.refuse(&["codex"]);
    live.preview(cx, Codex);
    live.pump(cx);
    let other = |live: &Live, cx: &mut TestAppContext| {
        live.update(cx, |s, cx| preview_manually(s, Codex, "/src/other", cx));
        live.pump(cx);
    };
    other(&live, cx);
    let sent = live.host.previews.lock().clone();
    let lost = live.client.preview_import(sent[0].clone());
    live.rt.block_on(lost).expect("the daemon makes the first");

    live.refuse(&[]);
    live.preview(cx, Codex);
    live.wait_for(cx, ITEMS, 1);
    live.pump(cx);
    assert_eq!(live.error(cx), None);
    assert_eq!(live.hosted(), 1, "the retry finds the first import");
    other(&live, cx);
    live.wait_for(cx, ITEMS, 2);
    live.pump(cx);
    let resent = live.host.previews.lock()[2..].to_vec();
    // The stream has brought the receipt of the first one; only the second, which the host never got, goes out again.
    assert_eq!(resent, sent[1..], "the retry sends the original command");
    assert_eq!(live.hosted(), 2, "one import for each folder");
}

#[gpui::test]
fn a_second_continue_leaves_the_running_import_alone(cx: &mut TestAppContext) {
    let live = idle(cx);
    live.update(cx, |s, cx| {
        set_selected_workspace_paths(["/repos/a".to_owned()], cx);
        assert_eq!(trigger_workspace_import(s, cx), 1);
        let running = s.onboarding_workspaces_batch.clone();
        assert_eq!(running.phase, OnboardingBatchPhase::Running);
        assert_eq!(
            trigger_workspace_import(s, cx),
            0,
            "a click on the old frame"
        );
        assert_eq!(s.onboarding_workspaces_batch, running);
    });
}

/// A listed import of the same folder may be an older one, so it never settles an unanswered request.
#[gpui::test]
fn a_refresh_repeats_an_unanswered_preview_whatever_is_listed(cx: &mut TestAppContext) {
    for is_older_partial in [true, false] {
        let live = idle(cx);
        let items = ["/src/x#t1", "/src/x#t2"].map(|path| {
            format!(r#"{{"source_path":"{path}","turns":[{{"assistant":false,"text":"hi"}}]}}"#)
        });
        live.seed_path("codex", source(Codex).full_path, items.to_vec());
        live.preview(cx, Codex);
        live.wait_for(cx, ITEMS, 1);
        live.pump(cx);
        if is_older_partial {
            commit_one_item(&live, cx);
        }

        live.refuse(&["codex"]);
        live.preview(cx, Codex);
        live.pump(cx);
        live.refuse(&[]);
        assert_eq!(refresh(&live, cx), Done);
        let sent = live.host.previews.lock().clone();
        assert_eq!(sent.len(), 3, "older partial: {is_older_partial}");
        assert_eq!(sent[1], sent[2], "the same request ID");
        let late = live.client.preview_import(sent[1].clone());
        live.rt.block_on(late).expect("the daemon replays it");
        assert_eq!(live.hosted(), 2, "the older import and one new one");

        assert_eq!(refresh(&live, cx), Done);
        assert_eq!(live.count("codex"), 3, "an answered request is settled");
    }
}

#[gpui::test]
fn refresh_and_manual_preview_are_locked_while_history_imports(cx: &mut TestAppContext) {
    let live = idle(cx);
    live.seed(ClaudeCode);
    live.seed_folder("dir", "/repos/a");
    live.preview(cx, Codex);
    live.wait_for(cx, ITEMS, 1);
    live.pump(cx);
    live.update(cx, |s, cx| {
        let snapshot = Arc::make_mut(&mut s.snapshot);
        for item in Arc::make_mut(&mut snapshot.import_items).values_mut() {
            item.workspace_root = Some("/repos/a".to_owned());
        }
        set_selected_workspace_paths(["/repos/a".to_owned()], cx);
    });

    let gate = live.hold(COMMIT);
    live.update(cx, |s, cx| {
        assert_eq!(trigger_workspace_import(s, cx), 1);
    });
    live.wait_for(cx, COMMIT, 1);
    live.pump(cx);
    assert!(live.update(cx, |s, _| s.history_import.is_active()));
    assert!(live.update(cx, |s, _| s.is_workspace_import_busy()));

    let listed = live.count(LISTS);
    live.restart(cx);
    assert!(!live.summary(cx).scanning, "refresh locked during history");
    assert_eq!(live.count(LISTS), listed);

    live.preview(cx, ClaudeCode);
    assert_eq!(
        live.error(cx).as_deref(),
        Some("Wait for the workspace import to finish")
    );
    assert_eq!(live.count("claude_code"), 0);

    gate.add_permits(1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while live.update(cx, |s, _| s.history_import.is_active()) {
        assert!(Instant::now() < deadline, "history import stuck");
        live.pump(cx);
    }
    live.restart(cx);
    assert!(live.summary(cx).scanning, "refresh unlocks after history");
}

#[gpui::test]
fn a_restage_during_active_history_runs_after_it(cx: &mut TestAppContext) {
    let live = idle(cx);
    let repo_a = TempRepoDir::new("a");
    let repo_fresh = TempRepoDir::new("fresh");
    let repo_codex = TempRepoDir::new("codex");
    live.seed_for_workspace(ClaudeCode, repo_a.path());
    live.seed_for_workspace(Codex, repo_codex.path());
    live.seed_folder("dir", repo_a.path());
    live.seed_folder("dir", repo_fresh.path());
    live.seed_folder("dir", repo_codex.path());
    live.preview(cx, ClaudeCode);
    live.wait_for(cx, ITEMS, 1);
    live.pump(cx);
    live.preview(cx, Codex);
    live.wait_for(cx, ITEMS, 2);
    live.pump(cx);
    live.update(cx, |s, cx| {
        let codex_ref = s
            .import_manifests()
            .into_iter()
            .find(|m| m.source_ref.as_ref().is_some_and(|r| r.kind == "codex"))
            .and_then(|m| m.r#ref.clone())
            .expect("codex manifest");
        s.stage_import(codex_ref, v1::DuplicatePolicy::Skip, cx);
    });
    live.wait_for(cx, ITEMS, 3);
    live.pump(cx);

    let codex_id = live.update(cx, |s, _| {
        s.import_manifests()
            .into_iter()
            .find(|m| m.source_ref.as_ref().is_some_and(|r| r.kind == "codex"))
            .and_then(|m| m.r#ref.as_ref().map(|r| r.id.clone()))
            .expect("codex id")
    });
    live.update(cx, |_, cx| {
        set_selected_workspace_paths([repo_a.path().to_owned()], cx);
    });

    let gate = live.hold(COMMIT);
    gate.add_permits(1);
    live.update(cx, |s, cx| {
        assert_eq!(trigger_workspace_import(s, cx), 1);
    });
    live.wait_for(cx, COMMIT, 2);
    live.unhold(COMMIT);
    live.pump(cx);
    assert!(live.update(cx, |s, _| s.history_import.is_active()));

    live.update(cx, |s, cx| {
        let snapshot = Arc::make_mut(&mut s.snapshot);
        for item in Arc::make_mut(&mut snapshot.import_items).values_mut() {
            if item.manifest_id == codex_id {
                item.selected = Some(false);
            }
        }
        assert!(try_add_folder_path(s, repo_fresh.path(), cx));
        set_selected_workspace_paths(
            [repo_fresh.path().to_owned(), repo_codex.path().to_owned()],
            cx,
        );
        s.open_management(
            Some(ManagementView::Onboarding(OnboardingStep::Project)),
            cx,
        );
        let started = trigger_workspace_import_with_advance(s, Some(OnboardingStep::Launch), cx);
        assert_eq!(started, 2);
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while live.update(cx, |s, _| {
        s.onboarding_workspaces_batch.phase == OnboardingBatchPhase::Running
    }) {
        assert!(Instant::now() < deadline, "open batch stuck");
        live.pump(cx);
    }
    live.update(cx, |s, _| {
        assert_eq!(
            s.onboarding_workspaces_batch.phase,
            OnboardingBatchPhase::Succeeded
        );
        assert_eq!(
            s.active_management,
            Some(ManagementView::Onboarding(OnboardingStep::Launch))
        );
        assert_eq!(s.history_import.summary().queued, 1, "behind the first");
    });
    assert_eq!(live.count("codex"), 1, "not previewed again yet");
    gate.add_permits(1);
    let deadline = Instant::now() + Duration::from_secs(5);
    while live.update(cx, |s, _| s.history_import.is_active()) {
        assert!(Instant::now() < deadline, "the restage never ran");
        live.pump(cx);
    }
    live.update(cx, |s, _| {
        let failed: Vec<_> = s.history_import.failures().collect();
        assert!(failed.is_empty(), "{failed:?}");
        assert_eq!(s.history_import.summary().succeeded, 2);
        let old = s.import_manifest(&codex_id).expect("the staged import");
        assert_eq!(old.status(), v1::ImportStatus::Cancelled, "replaced");
    });
    assert_eq!(live.count("codex"), 2);
}

/// Leaves the only import committed without its second item, so its source is previewed again.
fn commit_one_item(live: &Live, cx: &mut TestAppContext) {
    let store = live.update(cx, |s, _| s.store.clone());
    let snapshot = store.snapshot();
    let ids = snapshot.import_items.values();
    let first = ids
        .filter_map(|item| Some(item.r#ref.as_ref()?.id.clone()))
        .min();
    let manifest_ref = || {
        let manifests = store.snapshot().import_manifests.clone();
        let mut refs = manifests.values().filter_map(|m| m.r#ref.clone());
        refs.next().expect("one import")
    };
    let skip = v1::DuplicatePolicy::Skip;
    live.rt.block_on(async {
        let first = vec![first.expect("an item")];
        let staged = store
            .stage_import_selected(manifest_ref(), skip, first)
            .await;
        staged.expect("staged");
        store.refresh_imports().await.expect("listed");
        store
            .commit_import(manifest_ref())
            .await
            .expect("committed");
        store.refresh_imports().await.expect("listed");
    });
    live.pump(cx);
}
