//! Standalone previews of `.akd`, `.akdesign` and `.fig` files in the Design Inspector.

use std::sync::Arc;

use akort_client::shadow::atlas::{ENV_LOCAL, NODE_MAP_VIEW, PROJECT_ATLAS};
use akort_client::{StoreSnapshot, v1};
use akort_design_host::DesignBundle;
use akort_gpui::session::{DesktopSession, PanelTab};
use akort_gpui::views::design_inspector::akdesign::AkDesignScopeKey;
use akort_gpui::views::design_inspector::loader::DesignLoadError;
use akort_gpui::views::design_inspector::{
    AkDesignPreviewState, AkDesignSource, DesignProblem, close_akdesign_source,
    refresh_akdesign_source, select_node,
};
use akort_gpui::views::details::{
    open_design_inspector_akdesign, open_design_inspector_akdesign_with_target,
};
use gpui::TestAppContext;

use super::design_inspector::bench::{
    Bench, PREVIEW_CANVAS, Surface, first_design, linked, second_design,
};

/// What the host answers for `design`; the viewer must not need the picture it also names.
fn preview_of(title: &str, design: &DesignBundle) -> v1::RenderDesignPreviewResponse {
    v1::RenderDesignPreviewResponse {
        title: title.to_owned(),
        content_sha256: design.digest(),
        bundle_artifact_id: "bundle-1".to_owned(),
        png_artifact_id: "png-1".to_owned(),
        png_sha256: "a".repeat(64),
        check_passed: true,
        ..Default::default()
    }
}

fn file(project_id: &str, rel_path: &str) -> AkDesignSource {
    AkDesignSource::WorkspaceFile {
        project_id: project_id.to_owned(),
        rel_path: rel_path.to_owned(),
    }
}

fn inline(title: &str, pill: &'static str) -> AkDesignSource {
    AkDesignSource::Inline {
        title: title.to_owned(),
        source: "design \"Card\" version=1 {}".to_owned(),
        pill,
    }
}

fn open(bench: &mut Bench<'_>, source: &AkDesignSource) {
    bench.on_session(|s, cx| open_design_inspector_akdesign(s, source.clone(), cx));
}

/// Opens `source`, for which the host answers `reply`, and waits for what comes of it.
fn open_answered(
    bench: &mut Bench<'_>,
    source: &AkDesignSource,
    reply: v1::RenderDesignPreviewResponse,
) {
    bench.client.push_preview(reply);
    open(bench, source);
    bench.until_previewed();
}

fn state(bench: &mut Bench<'_>) -> AkDesignPreviewState {
    bench.ui(|ui| ui.akdesign_state.clone())
}

fn problem_code(bench: &mut Bench<'_>) -> Option<&'static str> {
    match state(bench) {
        AkDesignPreviewState::Ready { design, .. } => design.err().map(|problem| problem.code),
        other => panic!("expected Ready, got {other:?}"),
    }
}

fn preview_requests(bench: &Bench<'_>) -> usize {
    bench.client.state.preview_requests.lock().len()
}

fn fetches(bench: &Bench<'_>) -> usize {
    bench.client.state.fetches.lock().len()
}

#[gpui::test]
fn a_workspace_design_is_drawn_from_its_bundle_even_without_gates(cx: &mut TestAppContext) {
    let design = first_design();
    let source = file(PROJECT_ATLAS, "designs/hero.akd");
    let mut bench = Bench::start(cx, Surface::Details);
    bench.client.serve(&design);
    bench
        .client
        .push_preview(preview_of("Hero screen", &design));
    bench.on_session(|s, cx| {
        assert!(s.snapshot.design_gates.is_empty());
        assert_eq!(s.active_project_id().as_deref(), Some(PROJECT_ATLAS));
        open_design_inspector_akdesign(s, source.clone(), cx);
        assert_eq!(s.active_tab, PanelTab::Details);
    });
    assert!(matches!(
        state(&mut bench),
        AkDesignPreviewState::Loading { .. }
    ));
    bench.until_previewed();

    {
        let requests = bench.client.state.preview_requests.lock();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].project_id, PROJECT_ATLAS);
        let path =
            v1::render_design_preview_request::Source::WorkspacePath("designs/hero.akd".to_owned());
        assert_eq!(requests[0].source, Some(path));
        let fetches = bench.client.state.fetches.lock();
        assert_eq!(fetches.len(), 1, "the picture of the host is not fetched");
        assert_eq!(fetches[0].artifact_id, "bundle-1");
        assert_eq!(fetches[0].expected_sha256, design.digest());
    }
    let AkDesignPreviewState::Ready {
        source: shown,
        design: Ok(loaded),
        ..
    } = state(&mut bench)
    else {
        panic!("the preview is not ready");
    };
    assert_eq!(shown, source);
    assert_eq!(loaded.sha256(), design.digest());
    for selector in [
        "akdesign-header",
        "akdesign-pill-.akd",
        "akdesign-diagnostics-card",
        "design-tokens-card",
    ] {
        assert!(bench.has(selector), "{selector}");
    }
    assert!(!bench.has("akdesign-pill-.akdesign"));
}

#[gpui::test]
fn an_inline_design_shows_the_findings_of_the_host(cx: &mut TestAppContext) {
    let design = first_design();
    let reply = v1::RenderDesignPreviewResponse {
        check_passed: false,
        warning_count: 1,
        diagnostics: vec![v1::DesignDiagnosticItem {
            rule: "contrast-aa".to_owned(),
            severity: "warning".to_owned(),
            message: "Muted label contrast is 3.8:1".to_owned(),
            node_id: "title".to_owned(),
        }],
        ..preview_of("Inline Card", &design)
    };
    let source = inline("Inline Card", ".akd");
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.client.serve(&design);
    open_answered(&mut bench, &source, reply);
    let AkDesignPreviewState::Ready {
        source: shown,
        response,
        ..
    } = state(&mut bench)
    else {
        panic!("the preview is not ready");
    };
    assert_eq!(shown, source);
    assert_eq!(response.diagnostics.len(), 1);
    assert!(bench.has(PREVIEW_CANVAS) && bench.has("akdesign-diagnostics-card"));
    assert!(bench.has("akdesign-pill-.akd") && !bench.has("akdesign-pill-.akdesign"));
}

#[gpui::test]
fn a_design_the_host_cannot_draw_is_still_drawn_here(cx: &mut TestAppContext) {
    let design = first_design();
    let reply = v1::RenderDesignPreviewResponse {
        unavailable_reason: "the host runs on Windows".to_owned(),
        check_passed: false,
        ..preview_of("Hero", &design)
    };
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.client.serve(&design);
    open_answered(&mut bench, &file(PROJECT_ATLAS, "hero.akd"), reply);
    assert_eq!(problem_code(&mut bench), None);
    assert!(bench.has(PREVIEW_CANVAS) && bench.has("akdesign-diagnostics-card"));
}

#[gpui::test]
fn an_unavailable_preview_says_why_and_offers_a_retry(cx: &mut TestAppContext) {
    let source = file(PROJECT_ATLAS, "ui/mock.fig");
    let mut bench = Bench::start(cx, Surface::Details);
    let reply = v1::RenderDesignPreviewResponse {
        unavailable_reason: "the project has no folder on this host".to_owned(),
        ..Default::default()
    };
    open_answered(&mut bench, &source, reply);
    assert_eq!(fetches(&bench), 0);
    let AkDesignPreviewState::Unavailable {
        source: shown,
        reason,
        ..
    } = state(&mut bench)
    else {
        panic!("the preview is not unavailable");
    };
    assert_eq!(shown, source);
    assert_eq!(reason, "the project has no folder on this host");
    assert!(bench.has("akdesign-unavailable-card") && bench.has("akdesign-retry"));
}

#[gpui::test]
fn a_preview_without_its_bundle_says_so_and_can_be_tried_again(cx: &mut TestAppContext) {
    let design = first_design();
    let without_id = v1::RenderDesignPreviewResponse {
        bundle_artifact_id: String::new(),
        ..preview_of("Hero", &design)
    };
    let without_digest = v1::RenderDesignPreviewResponse {
        content_sha256: String::new(),
        ..preview_of("Hero", &design)
    };
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.client.serve(&design);
    for reply in [without_id, without_digest] {
        open_answered(&mut bench, &file(PROJECT_ATLAS, "hero.akd"), reply);
        assert_eq!(problem_code(&mut bench), Some("BUNDLE_MISSING"));
        assert_eq!(fetches(&bench), 0);
        assert!(bench.has("akdesign-error-card") && !bench.has(PREVIEW_CANVAS));
    }

    bench.client.push_preview(preview_of("Hero", &design));
    bench.click("akdesign-retry");
    bench.until_previewed();
    assert_eq!(problem_code(&mut bench), None);
    assert!(!bench.has("akdesign-error-card"));
}

#[gpui::test]
fn a_preview_with_the_bytes_of_another_design_is_refused(cx: &mut TestAppContext) {
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.client.respond_with(&second_design());
    let reply = preview_of("Hero", &first_design());
    open_answered(&mut bench, &file(PROJECT_ATLAS, "hero.akd"), reply);
    assert_eq!(problem_code(&mut bench), Some("DIGEST_MISMATCH"));
    assert!(bench.has("akdesign-error-card") && !bench.has(PREVIEW_CANVAS));
}

#[gpui::test]
fn a_platform_that_cannot_draw_offers_no_retry(cx: &mut TestAppContext) {
    let refused = DesignLoadError::UnsupportedPlatform {
        message: "no jail here".to_owned(),
    };
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.ui(|ui| {
        ui.akdesign_state = AkDesignPreviewState::Ready {
            scope: AkDesignScopeKey::default(),
            source: inline("Hero", ".akd"),
            response: Box::new(preview_of("Hero", &first_design())),
            design: Err(DesignProblem::from(&refused)),
        };
    });
    bench.draw();
    assert!(bench.has("akdesign-error-card") && bench.has("akdesign-diagnostics-card"));
    assert!(!bench.has("akdesign-retry") && !bench.has(PREVIEW_CANVAS));
}

#[gpui::test]
fn a_preview_closed_and_reopened_is_requested_again(cx: &mut TestAppContext) {
    let design = first_design();
    let hero = file(PROJECT_ATLAS, "designs/hero.akd");
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.client.serve(&design);
    open_answered(&mut bench, &hero, preview_of("Hero 1", &design));

    bench.show(Surface::Nothing);
    let AkDesignPreviewState::Released { source, .. } = state(&mut bench) else {
        panic!("the closed preview is still held");
    };
    assert_eq!(source, hero);
    assert!(!bench.canvas(|canvas| canvas.has_picture()));
    bench.settle();
    assert_eq!(preview_requests(&bench), 1, "nothing is asked while closed");

    bench.client.push_preview(preview_of("Hero 2", &design));
    bench.show(Surface::Inspector);
    bench.until_previewed();
    let AkDesignPreviewState::Ready {
        source,
        response,
        design: Ok(_),
        ..
    } = state(&mut bench)
    else {
        panic!("the preview is not ready");
    };
    assert_eq!((source, response.title.as_str()), (hero, "Hero 2"));
    assert_eq!((preview_requests(&bench), fetches(&bench)), (2, 2));
}

#[gpui::test]
fn select_node_clears_akdesign_mode_and_restores_gate_view(cx: &mut TestAppContext) {
    let mut bench = Bench::start(cx, Surface::Details);
    bench.arrive(linked("figma://file/abc"));
    let reply = v1::RenderDesignPreviewResponse {
        unavailable_reason: "no preview".to_owned(),
        ..Default::default()
    };
    open_answered(&mut bench, &inline("Scratch", ".akdesign"), reply);
    assert!(bench.has("akdesign-unavailable-card"));
    assert!(!bench.has("design-external-fig-card"));

    bench.on_session(|_, cx| select_node(Some(NODE_MAP_VIEW.to_owned()), cx));
    bench.draw();
    assert!(bench.ui(|ui| ui.akdesign_source().is_none()));
    assert!(!bench.has("akdesign-unavailable-card"));
    assert!(bench.has("design-external-fig-card") && bench.has("design-approve"));
}

/// Gives the session a second mission, in a project of its own.
fn add_mission_beta(session: &mut DesktopSession) {
    session.detach_store_feed();
    let mut missions = (*session.snapshot.missions).clone();
    let beta = v1::Mission {
        r#ref: Some(v1::Ref {
            kind: "missions".to_owned(),
            id: "mission-beta".to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        project_id: "project-beta".to_owned(),
        ..Default::default()
    };
    missions.insert("mission-beta".to_owned(), beta);
    session.snapshot = Arc::new(StoreSnapshot {
        missions: Arc::new(missions),
        ..(*session.snapshot).clone()
    });
}

#[gpui::test]
fn workspace_file_refreshes_on_reopen_and_inline_reloads_across_scope_change(
    cx: &mut TestAppContext,
) {
    let design = first_design();
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.client.serve(&design);
    let hero = file(PROJECT_ATLAS, "designs/hero.akdesign");
    open_answered(&mut bench, &hero, preview_of("Hero 1", &design));
    assert_eq!(preview_requests(&bench), 1);
    // The file may have changed on disk, so opening it again asks again.
    open_answered(&mut bench, &hero, preview_of("Hero 2", &design));
    assert_eq!(preview_requests(&bench), 2);

    // An inline source cannot change, so it is asked for once in each scope.
    let card = inline("Card", ".akdesign");
    open_answered(&mut bench, &card, preview_of("Scoped A", &design));
    assert_eq!(preview_requests(&bench), 3);
    open(&mut bench, &card);
    assert_eq!(preview_requests(&bench), 3);

    bench.on_session(|s, _| {
        add_mission_beta(s);
        s.active_mission_id = "mission-beta".to_owned();
    });
    open_answered(&mut bench, &card, preview_of("Scoped B", &design));
    let requests = bench.client.state.preview_requests.lock();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[3].project_id, "project-beta");
    let target = requests[3].target.as_ref().expect("a target");
    assert_eq!(target.mission_id.as_deref(), Some("mission-beta"));
}

#[gpui::test]
fn inspector_preserves_explicit_non_foreground_target_across_open_and_refresh(
    cx: &mut TestAppContext,
) {
    let design = first_design();
    let explicit = v1::Target {
        environment_id: ENV_LOCAL.to_owned(),
        project_id: Some("project-beta".to_owned()),
        mission_id: Some("mission-beta".to_owned()),
        entity_id: Some("agent-beta".to_owned()),
        thread_id: Some("thread-beta".to_owned()),
        ..Default::default()
    };
    let source = file("project-beta", "screens/beta.akdesign");
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.client.serve(&design);
    bench.client.push_preview(preview_of("Beta 1", &design));
    bench.on_session(|s, cx| {
        add_mission_beta(s);
        assert_ne!(s.active_mission_id, "mission-beta");
        assert_eq!(s.active_project_id().as_deref(), Some(PROJECT_ATLAS));
        let target = Some(explicit.clone());
        open_design_inspector_akdesign_with_target(s, source, target, cx);
    });
    assert_eq!(
        bench.ui(|ui| ui.akdesign_target.clone()).as_ref(),
        Some(&explicit)
    );
    bench.until_previewed();
    bench.client.push_preview(preview_of("Beta 2", &design));
    bench.on_session(|s, cx| refresh_akdesign_source(s, cx));
    bench.until_previewed();

    {
        let previews = bench.client.state.preview_requests.lock();
        assert_eq!(previews.len(), 2);
        assert!(
            previews
                .iter()
                .all(|sent| sent.project_id == "project-beta")
        );
        let fetches = bench.client.state.fetches.lock();
        assert_eq!(fetches.len(), 2);
        let previews = previews.iter().map(|sent| &sent.target);
        for target in previews.chain(fetches.iter().map(|sent| &sent.target)) {
            let target = target.as_ref().expect("a target");
            assert_eq!(target.mission_id.as_deref(), Some("mission-beta"));
            assert_eq!(target.project_id.as_deref(), Some("project-beta"));
            assert_eq!(target.entity_id.as_deref(), Some("agent-beta"));
            assert_eq!(target.thread_id.as_deref(), Some("thread-beta"));
        }
    }

    bench.on_session(|_, cx| close_akdesign_source(cx));
    assert_eq!(bench.ui(|ui| ui.akdesign_target.clone()), None);
}

#[test]
fn akd_source_pill_labels_match_extension() {
    for (rel_path, expected) in [
        ("designs/hero.akd", ".akd"),
        ("designs/HERO.AKD", ".akd"),
        ("designs/hero.akdesign", ".akdesign"),
        ("designs/HERO.AKDESIGN", ".akdesign"),
        ("designs/hero.fig", ".fig"),
    ] {
        let src = AkDesignSource::WorkspaceFile {
            project_id: PROJECT_ATLAS.into(),
            rel_path: rel_path.into(),
        };
        assert_eq!(src.pill_label(), expected, "rel_path={rel_path}");
    }
    let inline = AkDesignSource::Inline {
        title: "Inline".into(),
        source: "rect {}".into(),
        pill: ".akdesign",
    };
    assert_eq!(inline.pill_label(), ".akdesign");
    let inline_akd = AkDesignSource::Inline {
        title: "Compact Modal".into(),
        source: "rect {}".into(),
        pill: ".akd",
    };
    assert_eq!(inline_akd.pill_label(), ".akd");
}
