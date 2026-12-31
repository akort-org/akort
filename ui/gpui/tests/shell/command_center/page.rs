//! The page: its lists, its banner, its links and its imports.

use std::sync::Arc;

use akort_client::shadow::atlas::{
    IMPORT_SHADOW_CLAUDE, IMPORT_SHADOW_CODEX, MISSION_LIVE, PROJECT_ATLAS,
};
use akort_client::v1;
use akort_gpui::session::{HistoryImportPhase, WorkspaceImportOp, WorkspaceImportPlan};
use akort_ui_session::command_center::InboxFilter;
use gpui::TestAppContext;

use super::exposure::{event, event_id, event_row, put_event};
use super::sync::{put_request, put_thread, put_two_projects, question_of};
use super::{Center, prompt};

/// What the surface on screen should list, by the one rule for it.
fn listed(app: &Center) -> Vec<String> {
    app.read(|s| {
        let requests = s.requests_in(&s.needs_scope()).into_iter();
        let shown = requests.filter(|request| s.center.inbox_filter.matches(request));
        shown
            .map(|request| request.r#ref.as_ref().expect("a ref").id.clone())
            .collect()
    })
}

fn assert_agrees(app: &mut Center, expected: &[&str]) {
    assert_eq!(app.painted_cards(), expected);
    assert_eq!(listed(app), expected);
}

#[gpui::test]
fn the_cards_are_the_listed_requests_on_every_surface(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| {
        put_two_projects(next);
        // Blocking requests come first, whatever their id.
        for (id, blocking, mission) in [
            ("z-blocks", true, MISSION_LIVE),
            ("m-blocks", true, "beacon-thread"),
        ] {
            let request = v1::OwnerRequest {
                blocking,
                ..question_of(id, mission)
            };
            put_request(next, request);
        }
    });
    app.open_inbox_page();
    assert_agrees(&mut app, &["m-blocks", "z-blocks", "a1", "a2", "b1", "b2"]);
    app.click("inbox-filter-Blocking");
    assert_eq!(app.read(|s| s.center.inbox_filter), InboxFilter::Blocking);
    assert_agrees(&mut app, &["m-blocks", "z-blocks"]);
    app.click(&format!("home-filter-{PROJECT_ATLAS}"));
    assert_agrees(&mut app, &["z-blocks"]);
    app.click("inbox-filter-All");
    assert_agrees(&mut app, &["z-blocks", "a1", "a2"]);

    app.act(|s, cx| {
        s.open_management(None, cx);
        s.set_tab(akort_gpui::session::PanelTab::NeedsYou, cx);
    });
    assert_agrees(&mut app, &["z-blocks", "a1", "a2"]);
}

#[gpui::test]
fn a_banner_shows_on_overview_while_its_card_is_scrolled_out_of_the_list(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.resize(1200.0, 600.0);
    app.edit(|next| {
        for n in 0..40 {
            let project = format!("project-{n:02}");
            let row = crate::home_support::project(&project, &format!("Project {n:02}"));
            Arc::make_mut(&mut next.projects).insert(project.clone(), row);
            put_thread(next, &format!("thread-{n:02}"), &project);
        }
        put_request(next, prompt("sign-in", v1::PromptSurface::Banner));
    });
    // Seen in an active window, its banner would end for good.
    app.vcx.deactivate_window();
    app.open_page();
    assert!(app.shows("home-review-sign-in"));
    assert!(!app.shows("action-prompt-banner"));
    app.scroll("home-pulse", -9_000.0);
    assert!(!app.shows("home-review-sign-in"));
    assert!(app.shows("action-prompt-banner"));
}

#[gpui::test]
fn a_link_that_comes_back_works_again_on_the_page(cx: &mut TestAppContext) {
    let mut app = Center::open_active(cx);
    app.edit(|next| put_event(next, event(1, v1::ActivityKind::ThreadFinished)));
    app.open_page();
    app.click("cc-seg-recent");
    let row = event_row(1);
    app.click(&row);
    // The same failure again raises `times` of its one entry.
    let reports =
        |app: &Center| -> u32 { app.read(|s| s.center.log.iter().map(|e| e.times).sum()) };
    assert_eq!(reports(&app), 1, "the thread is gone");
    app.click(&row);
    assert_eq!(reports(&app), 1, "the row has no link any more");

    app.edit(|next| put_thread(next, "journal-1", PROJECT_ATLAS));
    app.click(&row);
    app.read(|s| {
        assert_eq!(s.center.log[0].times, 1);
        assert_eq!(s.active_mission_id, "journal-1");
        assert!(s.visible_management().is_none());
    });
    assert!(app.read(|s| s.snapshot.activity.rows.contains_key(&event_id(1))));
}

fn import(app: &Center, id: &str, label: &str) -> WorkspaceImportOp {
    let manifest = app.read(|s| s.store.snapshot().import_manifests[id].clone());
    WorkspaceImportOp::StageAndCommit {
        label: label.to_owned(),
        manifest_ref: manifest.r#ref.expect("a ref"),
        selected_item_ids: Vec::new(),
        policy: v1::DuplicatePolicy::Skip,
    }
}

fn phase(app: &Center, id: &str) -> Option<HistoryImportPhase> {
    app.read(|s| s.history_import.source(id).map(|source| source.phase))
}

#[gpui::test]
fn an_import_goes_from_ongoing_to_recent_and_the_trigger_follows(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.set_active();
    let (claude, codex) = (IMPORT_SHADOW_CLAUDE, IMPORT_SHADOW_CODEX);
    app.shadow().seed_onboarding_imports();
    app.act(|s, cx| s.refresh_imports(cx));
    app.wait(move |s| s.snapshot.import_manifests.contains_key(codex));
    let running = |id: &str| format!("cc-job-import-{id}");
    app.open_page();
    app.click("cc-seg-ongoing");
    let history = vec![import(&app, claude, "Claude"), import(&app, codex, "Codex")];
    app.act(|s, cx| {
        let open = Vec::new();
        s.run_workspace_import_plan(WorkspaceImportPlan { open, history }, None, cx);
    });
    assert_eq!(phase(&app, claude), Some(HistoryImportPhase::Running));
    assert_eq!(phase(&app, codex), Some(HistoryImportPhase::Queued));
    assert!(app.shows(&running(claude)) && app.shows(&running(codex)));
    assert!(app.shows(&format!("{}-cancel-import", running(codex))));
    assert!(!app.shows(&format!("{}-cancel-import", running(claude))));
    assert!(app.shows("cc-trigger-headline"));

    app.wait(move |s| {
        let source = s.history_import.source(claude);
        source.is_some_and(|source| source.phase == HistoryImportPhase::Succeeded)
    });
    assert!(!app.shows(&running(claude)));
    app.wait(|s| !s.is_workspace_import_busy());
    assert!(!app.shows(&running(codex)) && !app.shows("cc-trigger-headline"));

    // The shadow host writes no journal row for a commit, so the test writes what the daemon does.
    let finished = |id: &str| v1::ActivityEvent {
        kind: Some(v1::ActivityKind::ImportCommitted as i32),
        severity: Some(v1::ActivitySeverity::Success as i32),
        audience: Some(v1::ActivityAudience::HostReaders as i32),
        subject: super::row_ref("imports", id),
        ..Default::default()
    };
    let ids = app.record([finished(claude), finished(codex)]);
    app.click("cc-seg-recent");
    for id in ids {
        assert!(app.shows(&format!("cc-event-host-{id}")));
    }
}

#[gpui::test]
fn a_failed_import_is_an_unread_failure_until_its_row_is_seen(cx: &mut TestAppContext) {
    let mut app = Center::open(cx);
    app.set_active();
    app.open_page();
    app.click("cc-seg-ongoing");
    let before = app.unread_failures();
    let gone = WorkspaceImportOp::CommitStaged {
        label: "Codex".to_owned(),
        manifest_ref: super::row_ref("imports", "no-such-manifest").expect("a ref"),
    };
    app.act(|s, cx| {
        let plan = WorkspaceImportPlan {
            open: Vec::new(),
            history: vec![gone],
        };
        s.run_workspace_import_plan(plan, None, cx);
    });
    assert!(app.shows("cc-job-import-no-such-manifest"));
    app.wait(|s| !s.is_workspace_import_busy());
    assert!(!app.shows("cc-job-import-no-such-manifest"));
    assert_eq!(app.unread_failures(), before + 1);
    assert_eq!(app.toast_titles().len(), 1);

    app.click("cc-seg-recent");
    let (row, unread) = app.newest_log_row();
    assert!(app.is_painted_in(&row, "home-recent") && !unread);
    app.hover(&row);
    assert!(app.shows(&format!("{row}-retry-import")));
    assert!(app.shows(&format!("{row}-dismiss")));
}
