use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use tonic::Code;

use super::support::*;
use crate::common::local;

const SCREEN: &str = "screen.akd";

fn in_mission(mission_id: &str) -> v1::Target {
    v1::Target {
        mission_id: Some(mission_id.to_owned()),
        ..local()
    }
}

fn in_project(project_id: &str) -> v1::Target {
    v1::Target {
        project_id: Some(project_id.to_owned()),
        ..local()
    }
}

#[tokio::test]
async fn an_agent_previews_only_the_project_of_its_mission() {
    let env = Env::new("preview-authz");
    let (atlas, beacon) = (Workspace::new("preview-a"), Workspace::new("preview-b"));
    atlas.write(SCREEN, board("#3b82f6"));
    beacon.write(SCREEN, board("#ef4444"));
    env.bind(ids::PROJECT_ATLAS, atlas.root()).await;
    env.bind(ids::PROJECT_BEACON, beacon.root()).await;
    let agent = Agent::mint(&env, ids::AGENT_EVENTS, ids::MISSION_LIVE).await;

    let request = |target: v1::Target, project_id: &str| v1::RenderDesignPreviewRequest {
        target: Some(target),
        ..at_path(project_id, SCREEN)
    };
    for foreign in [
        request(local(), ids::PROJECT_BEACON),
        request(in_mission(ids::MISSION_LIVE), ids::PROJECT_BEACON),
        request(in_project(ids::PROJECT_BEACON), ids::PROJECT_ATLAS),
    ] {
        let denied = agent.preview(&env, foreign).await;
        let denied = denied.expect_err("another project");
        assert_eq!(denied.code(), Code::PermissionDenied, "{denied}");
    }

    let own = agent.preview(&env, request(local(), "")).await;
    let own = own.expect("own project");
    assert_drawn(&own);
    let png = agent.fetch(&env, &own.png_artifact_id, &own.png_sha256);
    assert_png(&png.await.expect("own picture"), &own);
    let expected = env.picture(request(local(), ids::PROJECT_ATLAS)).await;
    assert_eq!(own.content_sha256, expected.content_sha256);
}

#[tokio::test]
async fn an_owner_request_that_contradicts_itself_is_refused() {
    let env = Env::new("preview-conflict");
    for (target, code) in [
        (in_project(ids::PROJECT_ATLAS), Code::InvalidArgument),
        (in_mission(ids::MISSION_LIVE), Code::PermissionDenied),
        (in_mission("no-such-mission"), Code::NotFound),
    ] {
        let request = v1::RenderDesignPreviewRequest {
            target: Some(target.clone()),
            ..at_path(ids::PROJECT_BEACON, SCREEN)
        };
        let refused = env.preview(request).await.expect_err("a contradiction");
        assert_eq!(refused.code(), code, "{target:?}: {refused}");
    }
}

/// Asks the daemon itself: the policy of the service already stops a bridge before the previewer.
#[tokio::test]
async fn a_bridge_actor_is_denied() {
    let env = Env::new("preview-bridge");
    let bridge = Actor::bridge("token", "default");
    let answer = env
        .daemon
        .render_design_preview(&bridge, inline(board("#3b82f6")))
        .await;
    let denied = answer.expect_err("a bridge");
    assert_eq!(denied.code(), Code::PermissionDenied, "{denied}");
    assert!(denied.message().contains("bridge"), "{denied}");
}
