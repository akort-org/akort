//! Spec 5.1: `run_ready` wakes a node's owner and leaves its state alone; `Running` starts with the turn.

use crate::common;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use common::*;

fn state_of(daemon: &AkortDaemon, agent: &str) -> Option<i32> {
    daemon.read(|s| s.get::<v1::Agent>(agent).and_then(|a| a.state))
}

/// The texts of the launch notices in the owner's inbox that begin with `node`.
fn launch_notices(daemon: &AkortDaemon, owner: &str, node: &str) -> Vec<String> {
    let key = format!("run_ready:{owner}:{node}:");
    daemon.read(|s| {
        let inbox = s.internal.agents[owner].system_inbox.iter();
        let launches = inbox.filter(|wake| wake.key.starts_with(&key));
        launches.map(|wake| wake.text.clone()).collect()
    })
}

#[tokio::test]
async fn run_ready_wakes_the_owner_without_calling_it_running() {
    let dir = TestDir::new("run-ready-owner");
    let daemon = open_seeded(&dir, clock());
    let (id, owner_id) = ("rr-a", ids::AGENT_CLIENT);
    let before = v1::AgentState::Waiting;
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: id.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                requires_pr: Some(false),
                owner: owner_id.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add node");
    assert_eq!(state_of(&daemon, owner_id), Some(before as i32));
    let launched = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: id.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run ready");
    assert_eq!(launched.revision, 1, "{id}");
    assert!(daemon.read(|s| s.internal.nodes[id].running), "{id}");
    assert_eq!(state_of(&daemon, owner_id), Some(before as i32), "{id}");
    let notices = launch_notices(&daemon, owner_id, id);
    assert_eq!(notices.len(), 1, "{id}: {notices:?}");
    assert!(notices[0].contains(id), "{notices:?}");
    shutdown(daemon);
}
