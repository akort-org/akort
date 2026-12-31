use std::path::PathBuf;
use std::sync::Arc;

use super::*;
use crate::clock::ManualClock;
use crate::daemon::DaemonConfig;
use crate::fixture::{at, ids};
use crate::state::{Attestation, NodeMeta};
use rails::gate_blocked_payload;

mod calls;
mod pipelining;
mod rails;

const LEAD: &str = "agent-ns-lead";
const WORKER: &str = "agent-ns-worker";

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open() -> (TempDir, Arc<AkortDaemon>) {
    let dir =
        TempDir(std::env::temp_dir().join(format!("akort-next-step-{}", uuid::Uuid::now_v7())));
    std::fs::create_dir_all(&dir.0).expect("temp dir");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open daemon");
    (dir, daemon)
}

fn agent(id: &str, parent: &str, role: &str, state: v1::AgentState) -> v1::Agent {
    v1::Agent {
        r#ref: Some(v1::Ref {
            kind: "agents".into(),
            id: id.into(),
            revision: 1,
            environment_id: String::new(),
        }),
        parent_id: Some(parent.into()),
        thread_id: format!("thread-{id}"),
        role_key: role.into(),
        state: Some(state as i32),
        ..Default::default()
    }
}

fn lane(id: &str, owner: &str) -> v1::PlanNode {
    v1::PlanNode {
        id: id.into(),
        revision: 1,
        owner: owner.into(),
        ..Default::default()
    }
}

async fn seed(
    daemon: &AkortDaemon,
    worker_state: v1::AgentState,
    lanes: Vec<(v1::PlanNode, NodeMeta)>,
) {
    daemon
        .host(move |tx| {
            for a in [
                agent(
                    LEAD,
                    ids::AGENT_COORDINATOR,
                    "lead",
                    v1::AgentState::Running,
                ),
                agent(WORKER, LEAD, "implementer", worker_state),
            ] {
                let id = ref_id(&a.r#ref);
                tx.internal().agents.entry(id).or_default().mission_id = ids::MISSION_LIVE.into();
                tx.put(a);
            }
            for (node, meta) in lanes {
                tx.internal().nodes.insert(node.id.clone(), meta);
                tx.put(node);
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
}

fn meta(done: bool, running: bool, attestation: Option<&str>) -> NodeMeta {
    NodeMeta {
        mission_id: ids::MISSION_LIVE.into(),
        done,
        running,
        attestation: attestation.map(|sha| Attestation {
            head_sha: sha.into(),
            passed: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn view(agent_id: &str, role: CanonicalRole) -> RailView<'_> {
    RailView {
        agent_id,
        role,
        allow: None,
        mission_id: ids::MISSION_LIVE,
    }
}

fn rail_for(
    daemon: &AkortDaemon,
    agent_id: &str,
    role: CanonicalRole,
    err: Option<&McpError>,
) -> NextStep {
    daemon.read(|state| {
        rail(
            state,
            &view(agent_id, role),
            Some(McpTool::StageUpdate),
            err.map_or(Ok(&json!({})), Err),
        )
    })
}

fn rail_payload(
    daemon: &AkortDaemon,
    agent_id: &str,
    role: CanonicalRole,
    payload: &Value,
) -> NextStep {
    daemon.read(|state| {
        rail(
            state,
            &view(agent_id, role),
            Some(McpTool::Implement),
            Ok(payload),
        )
    })
}
