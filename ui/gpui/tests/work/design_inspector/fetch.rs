//! The authorized fetch of a design bundle, what is refused, and the retry.

use akort_client::shadow::atlas::{ENV_LOCAL, NODE_MAP_VIEW};
use akort_client::{ClientError, v1};
use akort_design_host::MAX_BUNDLE_BYTES;
use akort_gpui::session::build_design_artifact_target;
use akort_gpui::views::design_inspector::scene::TokenValue;
use akort_gpui::views::design_inspector::{ArtifactFetchState, ProblemKind};
use gpui::TestAppContext;

use super::bench::{Bench, CANVAS, Surface, first_design, second_design, version};
use super::client::{ArtifactReply, chunk};

/// SHA-256 of no bytes, which are no valid bundle either.
const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// The one fetch so far asked for exactly this version, on behalf of its plan node.
fn assert_one_request(bench: &Bench<'_>, sha256: &str) {
    let fetches = bench.client.state.fetches.lock();
    assert_eq!(fetches.len(), 1);
    let target = build_design_artifact_target(
        &bench.store.snapshot(),
        ENV_LOCAL,
        &bench.mission_id,
        NODE_MAP_VIEW,
    );
    assert_eq!(fetches[0].target.as_ref(), Some(&target));
    assert_eq!(fetches[0].artifact_id, format!("{NODE_MAP_VIEW}@1"));
    assert_eq!(fetches[0].expected_sha256, sha256);
    assert_eq!(fetches[0].offset, 0);
}

#[gpui::test]
fn authorized_fetch_streams_a_valid_design(cx: &mut TestAppContext) {
    let design = first_design();
    let mut attached = version(1, &design);
    attached.content_digest = format!("sha256:{}", design.digest());
    let mut bench = Bench::start(cx, Surface::Inspector);
    let bytes = design.encode();
    let (split, total) = (bytes.len() / 2, bytes.len() as u64);
    bench.client.respond(ArtifactReply::Chunks(vec![
        chunk(0, &bytes[..split], total, false),
        chunk(split as u64, &bytes[split..], total, true),
    ]));
    bench.arrive(attached.clone());
    bench.until_drawn();
    assert_one_request(&bench, &design.digest());

    let ArtifactFetchState::Loaded {
        key,
        design: loaded,
    } = bench.ui(|ui| ui.fetch_state.clone())
    else {
        panic!("the design is not loaded");
    };
    assert_eq!(key.node_id, NODE_MAP_VIEW);
    assert_eq!(key.artifact_id, format!("{NODE_MAP_VIEW}@1"));
    assert_eq!(loaded.sha256(), design.digest());
    let boards: Vec<_> = loaded.scene.artboards.iter().map(|b| &b.id).collect();
    assert_eq!(boards, ["home", "detail"]);
    let tokens = &loaded.scene.tokens;
    let is_brand = tokens
        .iter()
        .any(|token| token.name.ends_with("brand") && matches!(token.value, TokenValue::Color(_)));
    assert!(is_brand, "the second file counts too: {tokens:?}");
    // The snapshot carries only metadata; the design lives in UI state.
    bench.session.read_with(bench.vcx, |s, _| {
        assert_eq!(s.last_error, None);
        assert_eq!(s.snapshot.design_artifacts.len(), 1);
        let known = s.snapshot.design_artifact(&format!("{NODE_MAP_VIEW}@1"));
        assert_eq!(known, Some(&attached));
    });
    assert!(bench.has("design-findings-card"));
    assert!(bench.has("design-tokens-card"));
}

fn assert_refused(
    cx: &mut TestAppContext,
    sha256: &str,
    reply: ArtifactReply,
    code: &str,
    message: &str,
) {
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.client.respond(reply);
    let mut attached = version(1, &first_design());
    attached.content_digest = sha256.to_owned();
    bench.arrive(attached);
    bench.until_failed();
    assert_one_request(&bench, sha256);
    let ArtifactFetchState::Error { problem, .. } = bench.ui(|ui| ui.fetch_state.clone()) else {
        panic!("the fetch did not fail");
    };
    assert_eq!((problem.kind, problem.code), (ProblemKind::Failed, code));
    assert!(problem.message.contains(message), "{}", problem.message);
    assert!(bench.has("design-problem") && bench.has("design-open-retry"));
    assert!(!bench.has(CANVAS));
    bench.click("design-approve");
    assert_eq!(bench.approvals(), []);
}

#[gpui::test]
fn bytes_that_are_no_bundle_are_refused(cx: &mut TestAppContext) {
    let reply = ArtifactReply::Chunks(vec![chunk(0, b"", 0, true)]);
    assert_refused(cx, EMPTY_SHA256, reply, "INVALID_BUNDLE", "version 0");
}

#[gpui::test]
fn a_valid_design_under_another_digest_is_refused(cx: &mut TestAppContext) {
    let bytes = second_design().encode();
    let reply = ArtifactReply::Chunks(vec![chunk(0, &bytes, bytes.len() as u64, true)]);
    let expected = first_design().digest();
    let served = second_design().digest();
    assert_refused(cx, &expected, reply, "DIGEST_MISMATCH", &served);
}

#[gpui::test]
fn an_oversized_stream_is_refused(cx: &mut TestAppContext) {
    let total = MAX_BUNDLE_BYTES as u64 + 1;
    let reply = ArtifactReply::Chunks(vec![chunk(0, b"{}", total, true)]);
    let message = format!("cap is {MAX_BUNDLE_BYTES}");
    let sha256 = first_design().digest();
    assert_refused(cx, &sha256, reply, "FETCH_FAILED", &message);
}

#[gpui::test]
fn a_stream_that_breaks_off_is_refused(cx: &mut TestAppContext) {
    let bytes = first_design().encode();
    let reply = ArtifactReply::Chunks(vec![chunk(0, &bytes, bytes.len() as u64, false)]);
    let sha256 = first_design().digest();
    assert_refused(cx, &sha256, reply, "FETCH_FAILED", "without final_chunk");
}

#[gpui::test]
fn a_refused_fetch_says_why(cx: &mut TestAppContext) {
    let reply = ArtifactReply::Error(ClientError::Transport("reset".to_owned()));
    let sha256 = first_design().digest();
    assert_refused(cx, &sha256, reply, "FETCH_FAILED", "transport: reset");
}

#[gpui::test]
fn trying_again_recovers_from_a_failed_fetch(cx: &mut TestAppContext) {
    let design = first_design();
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.arrive(version(1, &design));
    bench.until_failed();
    bench.settle();
    let count = |bench: &Bench<'_>| bench.client.state.fetches.lock().len();
    assert_eq!(count(&bench), 1, "a failed fetch is not repeated by itself");

    bench.client.serve(&design);
    bench.click("design-open-retry");
    bench.until_drawn();
    assert_eq!(count(&bench), 2);
    assert!(!bench.has("design-problem"));
}

#[gpui::test]
fn a_fig_file_in_the_workspace_is_fetched_like_any_design(cx: &mut TestAppContext) {
    let design = first_design();
    let mut attached = version(1, &design);
    attached.source = Some(v1::design_artifact::Source::Path("mock.fig".to_owned()));
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.arrive(attached);
    assert!(!bench.has("design-external-fig-card"));
    assert_one_request(&bench, &design.digest());
}
