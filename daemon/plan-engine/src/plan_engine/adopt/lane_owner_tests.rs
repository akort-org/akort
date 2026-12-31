use akort_proto::v1;
use chrono::{TimeZone, Utc};

use super::{AdoptEvidence, AdoptRequest, adopt_agent};
use crate::daemon::Actor;
use crate::process;
use crate::state::{AgentMeta, DaemonState};
use crate::storage::run_detached;

/// Lead `lead` adopts lane `n`, owned by `owner` and holding a lease; whether that lease then counts as moved.
fn moved_after_adoption(owner: &str) -> bool {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        tx.put(v1::Project {
            r#ref: Some(tx.make_ref("projects", "p1", 1)),
            workspace_ref: Some(tx.make_ref("workspaces", "ws", 1)),
            ..Default::default()
        });
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", "m1", 1)),
            project_id: "p1".into(),
            root_id: "root".into(),
            ..Default::default()
        });
        for (id, parent, role) in [
            ("root", None, "root"),
            ("lead", Some("root".to_owned()), "lead"),
        ] {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", id, 1)),
                parent_id: parent,
                role_key: role.into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            let meta = AgentMeta {
                mission_id: "m1".into(),
                ..Default::default()
            };
            tx.internal().agents.insert(id.into(), meta);
        }
        tx.put(v1::PlanNode {
            id: "n".into(),
            owner: owner.into(),
            ..Default::default()
        });
        let mut meta = tx.internal().nodes.entry("n".into()).or_default();
        meta.mission_id = "m1".into();
        drop(meta);
        let lease = v1::AcquireLeaseRequest {
            resource_key: "gpu".into(),
            holder_id: "n".into(),
            slots: 1,
            phase: Some(v1::LeasePhase::Verify as i32),
            ..Default::default()
        };
        process::acquire_lease(tx, &lease)?;

        let request = AdoptRequest {
            agent_id: "lead",
            node_id: "n",
            mission_id: "m1",
        };
        let evidence = AdoptEvidence {
            head_sha: "a".repeat(40),
            dirty_paths: Vec::new(),
            workspace_id: Some("ws".into()),
            workspace_path: None,
            git_dir: None,
            snapshot_fingerprint: None,
            tree_fingerprint: None,
            observed_node_revision: None,
            observed_agent_stamp: None,
            fence_required: false,
        };
        adopt_agent(tx, &Actor::owner(), &request, &evidence)?;
        assert_eq!(tx.get::<v1::PlanNode>("n").expect("node").owner, "lead");
        let mut scopes = tx.internal_ref().lease_scopes.values();
        Ok(scopes.next().expect("scope").moved)
    })
    .expect("ledger")
    .expect("adopt")
}

#[test]
fn an_adoption_moves_the_lanes_leases_only_when_the_owner_changes() {
    assert!(moved_after_adoption("other"), "another owner before");
    assert!(moved_after_adoption(""), "no owner before");
    assert!(!moved_after_adoption("lead"), "the same owner again");
}
