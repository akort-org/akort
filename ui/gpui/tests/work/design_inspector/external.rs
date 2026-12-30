//! Linked Figma files: shown as a reference, never fetched, and what the header offers for them.

use akort_client::shadow::atlas::NODE_MAP_VIEW;
use akort_gpui::v1::DesignGateState;
use akort_gpui::views::design_inspector::{
    ArtifactFetchState, GateFeedbackMode, approve_block, review_newer_design,
};
use akort_gpui::views::details::open_design_inspector;
use gpui::TestAppContext;

use super::bench::{Bench, CANVAS, Surface, key_of, linked};

const FILE_KEY: &str = "figma://file/abc";
const PAGE_URL: &str = "https://www.figma.com/design/AbC/x";

fn assert_reference_only(bench: &mut Bench<'_>) {
    assert!(bench.has("design-external-fig-card"));
    assert!(!bench.has(CANVAS));
    assert!(bench.has("design-approve"));
}

#[gpui::test]
fn a_linked_figma_file_is_shown_but_never_fetched(cx: &mut TestAppContext) {
    let mut bench = Bench::start(cx, Surface::Details);
    bench.on_session(|s, cx| {
        open_design_inspector(s, None, cx);
    });
    bench.arrive(linked(FILE_KEY));
    assert_reference_only(&mut bench);
    bench.show(Surface::Inspector);
    assert_reference_only(&mut bench);
    bench.settle();
    assert!(bench.client.state.fetches.lock().is_empty());
    assert!(bench.ui(|ui| matches!(ui.fetch_state, ArtifactFetchState::Idle)));

    // It never has a picture, so approving it does not wait for one.
    let key = key_of(&linked(FILE_KEY));
    let blocked = bench.on_session(|s, cx| approve_block(s, &key, cx));
    assert_eq!(blocked, None);
}

#[gpui::test]
fn only_a_figma_page_can_be_opened(cx: &mut TestAppContext) {
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.arrive(linked(FILE_KEY));
    assert!(!bench.has("design-open-figma"));
    bench.arrive(linked(PAGE_URL));
    bench.on_session(|s, cx| {
        review_newer_design(s, NODE_MAP_VIEW, cx);
    });
    bench.draw();
    assert!(bench.has("design-open-figma"));
}

#[gpui::test]
fn a_waived_gate_offers_to_bring_the_review_back(cx: &mut TestAppContext) {
    let mut bench = Bench::start(cx, Surface::Details);
    bench.on_session(|s, cx| {
        open_design_inspector(s, None, cx);
    });
    bench.arrive_as(linked(FILE_KEY), DesignGateState::Waived);
    for surface in [Surface::Details, Surface::Inspector] {
        bench.show(surface);
        assert!(bench.has("design-revoke-waiver"));
        assert!(!bench.has("design-revise"));
        assert!(!bench.has("design-waive"));
        assert!(bench.has("design-approve"));
    }

    bench.click("design-revoke-waiver");
    assert_eq!(
        bench.ui(|ui| ui.feedback_mode),
        Some(GateFeedbackMode::RevokeWaiver)
    );
    assert!(bench.has("design-gate-submit"));
    bench.click("design-gate-cancel");
    assert!(!bench.has("design-gate-submit"));
}
