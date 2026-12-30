use std::sync::Arc;

use akort_proto::v1::{self, IssueCode};

use crate::clock::ManualClock;
use crate::daemon::DaemonConfig;
use crate::error::GuardrailKind;
use crate::fixture::{at, ids};
use crate::plan_engine::grants::*;
use crate::state::NodeMeta;

fn grant_request(lane: &str) -> v1::GrantFilesRequest {
    v1::GrantFilesRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                node_id: Some(lane.into()),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: String::new(),
        }),
        repo_id: "atlas-app".into(),
        ownership_version: 0,
        paths: vec!["src/held.rs".into()],
        batch_ref: None,
    }
}

#[tokio::test]
async fn conflicting_grant_rejection_carries_the_file_lock_guardrail() {
    let dir = std::env::temp_dir().join(format!("akort-grants-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open daemon");
    let rejection = daemon
        .host(|tx| {
            for lane in ["guard-a", "guard-b"] {
                tx.internal().nodes.insert(
                    lane.into(),
                    NodeMeta {
                        mission_id: ids::MISSION_LIVE.into(),
                        repo_id: "atlas-app".into(),
                        ..Default::default()
                    },
                );
                tx.put(v1::PlanNode {
                    id: lane.into(),
                    revision: 1,
                    ..Default::default()
                });
            }
            grant_files(tx, &grant_request("guard-a")).expect("first grant");
            Ok(grant_files(tx, &grant_request("guard-b")).expect_err("conflict"))
        })
        .await
        .expect("host")
        .expect("decide");
    assert_eq!(rejection.code(), Some(IssueCode::GateBlocked));
    let guardrail = rejection.guardrail.expect("guardrail");
    assert_eq!(guardrail.kind, GuardrailKind::FileLockConflictPrevented);
    assert_eq!(guardrail.mission_id, ids::MISSION_LIVE);
    assert_eq!(guardrail.plan_node_id.as_deref(), Some("guard-b"));
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
