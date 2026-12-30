//! Approve needs the decoded picture of exactly the design and artboard on screen.

use std::sync::Arc;

use akort_client::shadow::atlas::NODE_MAP_VIEW;
use akort_client::v1;
use akort_gpui::views::design_inspector::loader::DesignLoadError;
use akort_gpui::views::design_inspector::picture_canvas::show_design;
use akort_gpui::views::design_inspector::{
    AkDesignSource, ArtifactFetchState, DesignProblem, GateFeedbackMode, approve_block,
    close_akdesign_source, open_akdesign_source, retry_artifact_fetch, trigger_approve,
};
use akort_gpui::views::details::open_design_inspector;
use gpui::TestAppContext;

use super::bench::{
    Bench, CANVAS, FEEDBACK_INPUT, Surface, blank_design, first_design, key_of, second_design,
    version,
};

const NOT_DRAWN: &str = "Wait for the design to be drawn";

/// What approving `artifact` without the button would do.
fn approve(bench: &mut Bench<'_>, artifact: &v1::DesignArtifact) -> Result<(), &'static str> {
    let key = key_of(artifact);
    bench.on_session(|s, cx| trigger_approve(s, &key, cx))
}

#[gpui::test]
fn approve_needs_the_loaded_preview_and_waits_for_the_backend(cx: &mut TestAppContext) {
    let design = first_design();
    let reviewed = version(1, &design);
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.arrive(reviewed.clone());
    bench.click("design-approve");
    bench.click("design-revise");
    assert_eq!(bench.approvals(), [], "the preview is still loading");
    assert_eq!(bench.ui(|ui| ui.feedback_mode), None);

    bench.until_failed();
    assert!(!bench.has(CANVAS), "the fetch failed");
    bench.click("design-approve");
    bench.click("design-revise");
    assert_eq!(bench.approvals(), [], "the preview failed");
    assert_eq!(bench.ui(|ui| ui.feedback_mode), None);
    assert_eq!(
        approve(&mut bench, &reviewed),
        Err("The preview did not open. Refresh to try again")
    );

    bench.client.serve(&design);
    bench.on_session(|s, cx| retry_artifact_fetch(s, NODE_MAP_VIEW, cx));
    bench.until_drawn();
    bench.click("design-approve");
    assert_eq!(bench.status(), "Sending your approval");
    bench.click("design-approve");
    bench.until("the approval to be answered", |bench| {
        bench.ui(|ui| ui.pending_decisions.is_empty())
    });
    assert_eq!(bench.approvals(), [(1, design.digest())], "sent once");
    // The shadow backend holds no such design, so it refuses the decision.
    let status = bench.status();
    assert!(
        !status.is_empty() && !status.contains("approved"),
        "{status}"
    );
}

#[gpui::test]
fn a_loaded_design_cannot_be_approved_before_its_picture_is_decoded(cx: &mut TestAppContext) {
    let design = first_design();
    let reviewed = version(1, &design);
    let key = key_of(&reviewed);
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.arrive(reviewed);
    let loaded = Arc::new(bench.load(&design));
    bench.set_fetch_state(ArtifactFetchState::Loaded {
        key: key.clone(),
        design: Arc::clone(&loaded),
    });

    // One frame puts the design on the canvas, and nothing can decode its picture meanwhile.
    let session = bench.session.clone();
    let (before, during) = bench.vcx.update(|window, cx| {
        let before = session.update(cx, |s, cx| trigger_approve(s, &key, cx));
        window.draw(cx).clear(cx);
        (
            before,
            session.update(cx, |s, cx| trigger_approve(s, &key, cx)),
        )
    });
    assert_eq!((before, during), (Err(NOT_DRAWN), Err(NOT_DRAWN)));
    assert!(bench.canvas(|canvas| canvas.is_showing(&loaded)));
    assert_eq!(bench.approvals(), []);

    bench.until_drawn();
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(1, design.digest())]);
}

#[gpui::test]
fn a_picture_of_another_design_does_not_unlock_approve(cx: &mut TestAppContext) {
    let mut bench = Bench::reviewing(cx, &first_design());
    let reviewed = version(1, &first_design());
    let other = Arc::new(bench.load(&second_design()));

    bench.show(Surface::Nothing);
    bench.on_session(|s, cx| show_design(s, Arc::clone(&other), "home", cx));
    bench.until("the other picture", |bench| bench.is_picture_of(&other));
    assert_eq!(approve(&mut bench, &reviewed), Err(NOT_DRAWN));
    assert_eq!(bench.approvals(), []);

    bench.show(Surface::Inspector);
    bench.until_drawn();
    assert_eq!(approve(&mut bench, &reviewed), Ok(()));
}

#[gpui::test]
fn the_picture_of_a_preview_does_not_unlock_approve(cx: &mut TestAppContext) {
    let design = first_design();
    let mut bench = Bench::reviewing(cx, &design);
    let reviewed = version(1, &design);
    // Even the very same bytes were not looked at as the design under review.
    bench.client.push_preview(v1::RenderDesignPreviewResponse {
        bundle_artifact_id: "bundle-1".to_owned(),
        content_sha256: design.digest(),
        check_passed: true,
        ..Default::default()
    });
    let source = AkDesignSource::Inline {
        title: "Map view".to_owned(),
        source: "design \"Map view\" version=1 {}".to_owned(),
        pill: ".akd",
    };
    bench.on_session(|s, cx| open_akdesign_source(s, source, cx));
    bench.until_previewed();
    assert!(!bench.has("design-approve"));
    assert_eq!(approve(&mut bench, &reviewed), Err(NOT_DRAWN));

    bench.on_session(|_, cx| close_akdesign_source(cx));
    bench.until_drawn();
    assert_eq!(approve(&mut bench, &reviewed), Ok(()));
}

#[gpui::test]
fn switching_the_artboard_blocks_approve_until_that_one_is_drawn(cx: &mut TestAppContext) {
    let design = first_design();
    let mut bench = Bench::reviewing(cx, &design);
    bench.click("design-artboard-detail");
    assert_eq!(
        bench.ui(|ui| ui.selected_artboard_id.clone()).as_deref(),
        Some("detail")
    );
    assert!(!bench.has(CANVAS), "the picture of Home is gone");
    bench.click("design-approve");
    assert_eq!(bench.approvals(), []);
    assert_eq!(approve(&mut bench, &version(1, &design)), Err(NOT_DRAWN));

    bench.until_drawn();
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(1, design.digest())]);
}

#[gpui::test]
fn an_artboard_that_could_not_be_drawn_blocks_approve_until_a_retry_draws_it(
    cx: &mut TestAppContext,
) {
    let design = first_design();
    let reviewed = version(1, &design);
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.arrive(reviewed.clone());
    let mut loaded = bench.load(&design);
    loaded.first.as_mut().expect("a first artboard").result =
        Err(DesignLoadError::Picture("no pixels".to_owned()));
    bench.set_fetch_state(ArtifactFetchState::Loaded {
        key: key_of(&reviewed),
        design: Arc::new(loaded),
    });
    bench.draw();
    assert!(bench.has("design-picture-retry") && !bench.has(CANVAS));
    assert_eq!(
        approve(&mut bench, &reviewed),
        Err("This artboard could not be drawn. Refresh to try again")
    );
    bench.click("design-approve");
    assert_eq!(bench.approvals(), []);

    bench.click("design-picture-retry");
    bench.until_drawn();
    assert_eq!(approve(&mut bench, &reviewed), Ok(()));
}

#[gpui::test]
fn a_very_wide_artboard_can_be_shown_and_approved(cx: &mut TestAppContext) {
    let design = blank_design(9_000, 100);
    let mut bench = Bench::reviewing(cx, &design);
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(1, design.digest())]);
}

#[gpui::test]
fn closing_details_blocks_approve_until_the_design_is_painted_again(cx: &mut TestAppContext) {
    let design = first_design();
    let reviewed = version(1, &design);
    let mut bench = Bench::start(cx, Surface::Details);
    bench.on_session(|s, cx| open_design_inspector(s, None, cx));
    bench.client.serve(&design);
    bench.arrive(reviewed.clone());
    bench.until_drawn();
    let key = key_of(&reviewed);
    let blocked = bench.on_session(|s, cx| approve_block(s, &key, cx));
    assert_eq!(blocked, None);

    bench.show(Surface::Nothing);
    assert!(
        approve(&mut bench, &reviewed).is_err(),
        "the design is not on screen"
    );
    assert_eq!(bench.approvals(), []);

    bench.show(Surface::Details);
    bench.until_drawn();
    bench.click("design-approve");
    bench.settle();
    assert_eq!(bench.approvals(), [(1, design.digest())]);
}

#[gpui::test]
fn a_design_this_platform_cannot_draw_can_be_revised_and_waived_but_not_approved(
    cx: &mut TestAppContext,
) {
    let reviewed = version(1, &first_design());
    let key = key_of(&reviewed);
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.arrive(reviewed);
    let refused = DesignLoadError::UnsupportedPlatform {
        message: "no jail here".to_owned(),
    };
    let problem = DesignProblem::from(&refused);
    assert_eq!(problem.code, "UNSUPPORTED_PLATFORM_JAIL");
    bench.set_fetch_state(ArtifactFetchState::Error {
        key: key.clone(),
        problem,
    });
    bench.draw();
    assert!(bench.has("design-problem"));
    assert!(
        !bench.has("design-open-retry"),
        "trying again never helps here"
    );
    let blocked = bench.on_session(|s, cx| approve_block(s, &key, cx));
    assert_eq!(blocked, Some("Designs can't be shown on Windows yet"));
    bench.click("design-approve");
    assert_eq!(bench.approvals(), []);

    bench.click("design-revise");
    assert_eq!(
        bench.ui(|ui| ui.feedback_mode),
        Some(GateFeedbackMode::Revise)
    );
    bench.write(FEEDBACK_INPUT, "Tighten the padding");
    bench.click("design-gate-submit");
    bench.until("the request to be answered", |bench| {
        bench.ui(|ui| ui.pending_decisions.is_empty())
    });
    assert_eq!(bench.revisions(), [(1, "Tighten the padding".to_owned())]);

    bench.click("design-waive");
    bench.write(FEEDBACK_INPUT, "Backend-only change");
    bench.click("design-gate-submit");
    bench.settle();
    let waivers = bench.client.state.waivers.lock();
    let reasons: Vec<_> = waivers.iter().map(|sent| sent.reason.as_str()).collect();
    assert_eq!(reasons, ["Backend-only change"]);
}
