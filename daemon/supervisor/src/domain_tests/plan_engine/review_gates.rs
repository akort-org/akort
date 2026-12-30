use akort_proto::v1::{self, IssueCode, PlanNodeKind};

use crate::error::GuardrailKind;
use crate::plan_engine::review_gates::*;

#[tokio::test]
async fn untriaged_mark_done_rejection_carries_the_guardrail() {
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::{at, ids};
    use crate::state::NodeMeta;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("akort-gates-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open daemon");
    let rejection = daemon
        .host(|tx| {
            tx.internal().nodes.insert(
                "guarded".into(),
                NodeMeta {
                    mission_id: ids::MISSION_LIVE.into(),
                    repo_id: "atlas-app".into(),
                    ..Default::default()
                },
            );
            tx.put(v1::PlanNode {
                id: "guarded".into(),
                kind: Some(PlanNodeKind::Build as i32),
                owner: ids::AGENT_EVENTS.into(),
                revision: 1,
                ..Default::default()
            });
            let r#ref = Some(tx.make_ref("findings", "f-guarded", 1));
            tx.put(v1::Finding {
                r#ref,
                lane_id: "guarded".into(),
                state: Some(v1::FindingState::Open as i32),
                ..Default::default()
            });
            let request = v1::MarkDoneRequest {
                meta: Some(v1::CommandMeta {
                    target: Some(v1::Target {
                        node_id: Some("guarded".into()),
                        ..Default::default()
                    }),
                    expected_revision: 1,
                    ..Default::default()
                }),
                attestation: None,
            };
            Ok(mark_done(tx, &request).expect_err("untriaged blocks"))
        })
        .await
        .expect("host")
        .expect("decide");
    assert_eq!(rejection.code(), Some(IssueCode::GateBlocked));
    assert_eq!(
        rejection.issue().blockers.as_ref().map(|b| b.kind.as_str()),
        Some("lane_triage")
    );
    let guardrail = rejection.guardrail.expect("guardrail");
    assert_eq!(guardrail.kind, GuardrailKind::UntriagedFindingBlocked);
    assert_eq!(guardrail.mission_id, ids::MISSION_LIVE);
    assert_eq!(guardrail.plan_node_id.as_deref(), Some("guarded"));
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
