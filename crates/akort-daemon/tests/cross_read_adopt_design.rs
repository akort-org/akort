// SPDX-License-Identifier: AGPL-3.0-only
//! Lane 4B-2: cross-mission transcript reads, `AdoptAgent` and the `DesignGate` (09 Track 4F).

mod common;

#[path = "cross_read_adopt_design/adopt_gate.rs"]
mod adopt_gate;
#[path = "cross_read_adopt_design/cross_read.rs"]
mod cross_read;
#[path = "cross_read_adopt_design/design_engine.rs"]
mod design_engine;

mod lane_inspect_adoption {
    use super::common::*;

    use akort_daemon::AkortDaemon;
    use akort_daemon::fixture::ids;
    use akort_daemon::plan_engine::{self, AdoptEvidence, AdoptRequest};
    use akort_daemon::v1;

    const NODE: &str = "f714-node";

    fn sha() -> String {
        "b".repeat(40)
    }

    async fn inspect_adoption(daemon: &AkortDaemon) -> Option<v1::PlanAdoption> {
        let env = daemon.environment_id().to_owned();
        daemon
            .host(move |tx| {
                let inspection =
                    plan_engine::scope::lane_inspect(tx.state(), tx.sql, &env, &node(NODE))
                        .expect("lane inspect")
                        .expect("known lane");
                Ok(inspection.adoption)
            })
            .await
            .expect("host tx")
            .expect("inspect")
    }

    async fn adopt(daemon: &AkortDaemon) {
        let evidence = AdoptEvidence {
            head_sha: sha(),
            dirty_paths: vec!["README.md".into()],
            workspace_id: Some("atlas-app+atlas-api".into()),
            workspace_path: None,
            git_dir: None,
            snapshot_fingerprint: None,
            tree_fingerprint: None,
            observed_node_revision: None,
            observed_agent_stamp: None,
            fence_required: false,
        };
        daemon
            .host(move |tx| {
                plan_engine::adopt_agent(
                    tx,
                    &owner(),
                    &AdoptRequest {
                        agent_id: ids::AGENT_QUALITY,
                        node_id: NODE,
                        mission_id: ids::MISSION_LIVE,
                    },
                    &evidence,
                )
            })
            .await
            .expect("host tx")
            .expect("adopt");
    }

    async fn seeded(name: &str) -> (TestDir, std::sync::Arc<AkortDaemon>) {
        let dir = TestDir::new(name);
        let daemon = open_seeded(&dir, clock());
        daemon
            .plan_add_node(
                ids::MISSION_LIVE,
                "atlas-app",
                v1::PlanNode {
                    id: NODE.into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    requires_pr: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("add node");
        (dir, daemon)
    }

    fn expected() -> v1::PlanAdoption {
        v1::PlanAdoption {
            agent_id: ids::AGENT_QUALITY.into(),
            node_id: NODE.into(),
            adopted_at_sha: sha(),
            dirty_snapshot_ref: None,
            adopted_at: None,
        }
    }

    #[tokio::test]
    async fn lane_inspect_reports_live_adoption_only() {
        let (_dir, daemon) = seeded("f714-live").await;
        assert_eq!(inspect_adoption(&daemon).await, None, "unadopted lane");
        adopt(&daemon).await;
        assert_eq!(inspect_adoption(&daemon).await, Some(expected()));

        let handoff = daemon
            .submit(
                &owner(),
                v1::EditNodeRequest {
                    meta: meta(node(NODE), node_revision(&daemon, NODE)),
                    patch_ref: Some(v1::Ref {
                        kind: "owner".into(),
                        id: ids::AGENT_CLIENT.into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect("edit owner");
        assert_accepted(&handoff);
        assert_eq!(inspect_adoption(&daemon).await, None, "reassigned owner");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn lane_inspect_fails_closed_on_missing_or_stale_owner_stamp() {
        let (_dir, daemon) = seeded("f714-stamp").await;
        adopt(&daemon).await;
        assert_eq!(inspect_adoption(&daemon).await, Some(expected()));
        let key = format!("adopt.owner_epoch.{NODE}");

        let stale_key = key.clone();
        daemon
            .host(move |tx| {
                tx.sql
                    .execute(
                        "UPDATE meta SET value = '999:stale-env' WHERE key = ?1",
                        rusqlite::params![stale_key],
                    )
                    .expect("stale stamp");
                Ok(())
            })
            .await
            .expect("host tx")
            .expect("stale");
        assert_eq!(inspect_adoption(&daemon).await, None, "stale stamp");

        daemon
            .host(move |tx| {
                tx.sql
                    .execute("DELETE FROM meta WHERE key = ?1", rusqlite::params![key])
                    .expect("drop stamp");
                Ok(())
            })
            .await
            .expect("host tx")
            .expect("drop");
        assert_eq!(inspect_adoption(&daemon).await, None, "missing stamp");
        daemon.shutdown();
    }
}
