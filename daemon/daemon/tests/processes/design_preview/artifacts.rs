use akort_daemon_runtime::fixture::ids;
use tonic::Code;

use super::support::*;

#[tokio::test]
async fn a_cache_hit_from_another_mission_gets_rows_of_its_own() {
    let env = Env::new("preview-missions");
    let first = Agent::mint(&env, ids::AGENT_EVENTS, ids::MISSION_LIVE).await;
    let second = Agent::mint(&env, "agent-ai-root", ids::MISSION_IMPORT).await;
    let request = || inline(board("#3b82f6"));

    let drawn = first.preview(&env, request()).await.expect("first mission");
    let cached = second.preview(&env, request()).await.expect("second");
    assert_drawn(&drawn);
    assert_drawn(&cached);
    assert!(!drawn.cache_hit && cached.cache_hit);
    assert_eq!(drawn.png_sha256, cached.png_sha256);
    assert_eq!(drawn.content_sha256, cached.content_sha256);
    assert_ne!(drawn.png_artifact_id, cached.png_artifact_id);
    assert_ne!(drawn.bundle_artifact_id, cached.bundle_artifact_id);

    for (agent, own, foreign) in [(&first, &drawn, &cached), (&second, &cached, &drawn)] {
        let png = agent.fetch(&env, &own.png_artifact_id, &own.png_sha256);
        assert_png(&png.await.expect("own picture"), own);
        let bundle = agent.fetch(&env, &own.bundle_artifact_id, &own.content_sha256);
        let bundle = decode_bundle(&bundle.await.expect("own bundle"), own);
        assert_eq!(bundle_paths(&bundle), ["inline.akd"]);

        for (id, sha256) in [
            (&foreign.png_artifact_id, &foreign.png_sha256),
            (&foreign.bundle_artifact_id, &foreign.content_sha256),
        ] {
            let denied = agent.fetch(&env, id, sha256).await;
            let denied = denied.expect_err("a row of another mission");
            assert_eq!(denied.code(), Code::PermissionDenied, "{denied}");
        }
    }

    let again = first.preview(&env, request()).await.expect("again");
    assert!(again.cache_hit);
    assert_eq!(again.png_artifact_id, drawn.png_artifact_id);
    assert_eq!(again.bundle_artifact_id, drawn.bundle_artifact_id);
}

#[tokio::test]
async fn a_design_that_does_not_parse_or_link_has_a_reason_and_no_artifacts() {
    let env = Env::new("preview-broken");
    let workspace = Workspace::new("preview-broken-ws");
    let unlinked = board("#3b82f6").replace("rect \"Card\"", "instance \"Nope\"");
    workspace.write("parse.akd", "artboard \"Home\" id=\"home\" {\n");
    workspace.write("missing.akd", themed_board());
    workspace.write("unlinked.akd", unlinked.replace(" fill=#3b82f6", ""));
    env.bind(ids::PROJECT_ATLAS, workspace.root()).await;

    for (path, reason) in [
        ("parse.akd", "PARSE_ERROR: "),
        ("missing.akd", "NOT_FOUND: "),
        ("unlinked.akd", "LINK_ERROR: "),
    ] {
        let failed = env.preview(at_path(ids::PROJECT_ATLAS, path)).await;
        let failed = failed.expect("an answer, not an error");
        assert!(failed.unavailable_reason.starts_with(reason), "{failed:?}");
        assert_not_captured(&failed, reason);
    }
}

#[tokio::test]
async fn a_captured_design_that_cannot_be_drawn_keeps_its_bundle() {
    let env = Env::new("preview-undrawn");
    let mut no_such_node = inline(board("#3b82f6"));
    no_such_node.node_id = "nope".to_owned();
    // Inline sources are bundled without being linked first.
    let unparsable = inline("artboard \"Home\" id=\"home\" {\n");
    for (request, reason) in [(no_such_node, "NOT_FOUND: "), (unparsable, "PARSE_ERROR: ")] {
        let failed = env.preview(request).await.expect("an answer");
        assert!(failed.unavailable_reason.starts_with(reason), "{failed:?}");
        assert_no_picture(&failed);
        let bundle = env.fetch_bundle(&failed).await;
        assert_eq!(bundle_paths(&bundle), ["inline.akd"]);
    }
}
