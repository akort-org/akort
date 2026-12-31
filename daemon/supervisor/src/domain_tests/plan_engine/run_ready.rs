//! `run_ready` gives nodes only to owners that can take them, and wakes each of those once.

use std::sync::Arc;

use akort_daemon_mission::mission::completion::{self, Cause};
use akort_proto::v1::{self, AgentState};

use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::fixture::ids;
use crate::plan_engine;
use crate::state::{AgentMeta, NodeMeta};
use crate::storage::{Accepted, Tx};
use crate::test_support::TempDir;

/// A seeded daemon whose own plan is finished, so a run sees only the nodes of the test.
async fn open(label: &str) -> (Arc<AkortDaemon>, TempDir) {
    let dir = TempDir::new(label);
    let config = DaemonConfig::new(dir.0.join("state")).with_atlas_seed();
    let daemon = crate::domain_tests::open(config).expect("open daemon");
    host(&daemon, |tx| {
        let seeded: Vec<String> = tx.rows::<v1::PlanNode>().keys().cloned().collect();
        for id in seeded {
            tx.internal().nodes.entry(id).or_default().done = true;
        }
    })
    .await;
    (daemon, dir)
}

async fn host<R: Send + 'static>(
    daemon: &AkortDaemon,
    body: impl FnOnce(&mut Tx) -> R + Send + 'static,
) -> R {
    let done = daemon.host(move |tx| Ok(body(tx))).await.expect("host");
    done.expect("host tx")
}

fn put_owner(tx: &mut Tx, id: &str, state: AgentState) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        parent_id: Some(ids::AGENT_COORDINATOR.into()),
        thread_id: format!("thread-{id}"),
        role_key: "lead".into(),
        state: Some(state as i32),
        execution_environment_id: tx.env.to_owned(),
        ..Default::default()
    });
    let meta = AgentMeta {
        mission_id: ids::MISSION_LIVE.into(),
        turn_id: format!("turn-{id}-1"),
        turn_settled: true,
        ..Default::default()
    };
    tx.internal().agents.insert(id.into(), meta);
}

fn put_pin(tx: &mut Tx, id: &str) {
    let seeded = tx.get::<v1::Pin>(ids::AGENT_COORDINATOR).cloned();
    tx.put(v1::Pin {
        r#ref: Some(tx.make_ref("pins", id, 1)),
        agent_id: id.into(),
        ..seeded.expect("coordinator pin")
    });
}

fn put_node(tx: &mut Tx, id: &str, owner: &str) {
    let meta = NodeMeta {
        mission_id: ids::MISSION_LIVE.into(),
        repo_id: "atlas-app".into(),
        ..Default::default()
    };
    tx.internal().nodes.insert(id.into(), meta);
    tx.put(v1::PlanNode {
        id: id.into(),
        revision: 1,
        requires_pr: Some(false),
        owner: owner.into(),
        ..Default::default()
    });
}

async fn run(daemon: &AkortDaemon) -> Accepted {
    let ran = daemon.host(|tx| {
        let request = v1::RunReadyRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                target: Some(v1::Target {
                    environment_id: ids::ENV_LOCAL.into(),
                    mission_id: Some(ids::MISSION_LIVE.into()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            selection_ref: None,
        };
        plan_engine::run_ready(tx, &request)
    });
    ran.await.expect("host").expect("run ready")
}

fn running(daemon: &AkortDaemon, node: &str) -> bool {
    daemon.read(|s| s.internal.nodes[node].running)
}

async fn sends_to(daemon: &AkortDaemon, agent: &'static str) -> i64 {
    let count = "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_id = ?1";
    daemon
        .query_ledger(move |conn| Ok(conn.query_row(count, [agent], |row| row.get(0))?))
        .await
        .expect("count")
}

/// T5.
#[tokio::test]
async fn each_owner_gets_one_wake_that_names_all_its_nodes() {
    let (daemon, _dir) = open("run-ready-wakes").await;
    host(&daemon, |tx| {
        for (owner, state) in [
            ("own-idle", AgentState::Waiting),
            ("own-done", AgentState::Done),
        ] {
            put_owner(tx, owner, state);
            put_pin(tx, owner);
        }
        put_node(tx, "n1", "own-idle");
        put_node(tx, "n2", "own-idle");
        put_node(tx, "n3", "own-done");
        put_node(tx, "n4", "");
    })
    .await;
    let ran = run(&daemon).await;
    assert_eq!((ran.revision, ran.issue), (4, None));
    for node in ["n1", "n2", "n3", "n4"] {
        assert!(running(&daemon, node), "{node}");
    }
    for (owner, named, other) in [
        ("own-idle", &["n1", "n2"][..], "n3"),
        ("own-done", &["n3"][..], "n1"),
    ] {
        assert_eq!(sends_to(&daemon, owner).await, 1, "{owner}");
        let inbox = daemon.read(|s| s.internal.agents[owner].system_inbox.clone());
        assert_eq!(inbox.len(), 1, "{owner}");
        assert_eq!(inbox[0].key, format!("run_ready:{owner}:{}:1", named[0]));
        for node in named {
            assert!(inbox[0].text.contains(&format!("- {node}")), "{node}");
        }
        assert!(!inbox[0].text.contains(other), "{owner}");
    }
    let again = run(&daemon).await;
    assert_eq!((again.revision, again.issue), (0, None));
    assert_eq!(sends_to(&daemon, "own-idle").await, 1);
    daemon.shutdown();
}

/// T36.
#[tokio::test]
async fn nodes_of_unavailable_owners_stay_ready_and_are_named() {
    let (daemon, _dir) = open("run-ready-unavailable").await;
    host(&daemon, |tx| {
        let keys: Vec<String> = tx.rows::<v1::Harness>().keys().cloned().collect();
        for key in keys {
            let mut harness = tx.get::<v1::Harness>(&key).cloned().expect("harness");
            harness.connection = Some(v1::HarnessConnection::Available as i32);
            tx.put(harness);
        }
        for owner in ["own-stopped", "own-failed", "own-unpinned"] {
            put_owner(tx, owner, AgentState::Waiting);
        }
        put_pin(tx, "own-stopped");
        put_pin(tx, "own-failed");
        let stopped = tx.internal().agents.get_mut("own-stopped").expect("meta");
        stopped.explicit_stop = true;
        for (owner, state) in [
            ("own-stopped", AgentState::Stopped),
            ("own-failed", AgentState::Failed),
        ] {
            completion::finish(tx, owner, state, Some("test".into())).expect("finish");
        }
        put_node(tx, "n1", "own-stopped");
        put_node(tx, "n2", "own-failed");
        put_node(tx, "n3", "own-missing");
        put_node(tx, "n4", "own-unpinned");
    })
    .await;
    let nodes = ["n1", "n2", "n3", "n4"];
    let ran = run(&daemon).await;
    assert_eq!(ran.revision, 0);
    let issue = ran.issue.expect("the nodes left alone");
    assert_eq!(issue.blocker_count, Some(4));
    let blockers = issue.blockers.expect("blockers");
    assert_eq!(blockers.kind, plan_engine::RUN_READY_OWNER_UNAVAILABLE);
    let named = plan_engine::decode_node_ids(&blockers.id).expect("ids");
    assert_eq!(named, nodes);
    for node in nodes {
        assert!(!running(&daemon, node), "{node}");
    }

    let resume = v1::ResumeAgentRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            device_id: "desktop-local".into(),
            target: Some(v1::Target {
                environment_id: ids::ENV_LOCAL.into(),
                entity_id: Some("own-stopped".into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let resumed = daemon.submit(&Actor::owner(), resume).await;
    assert_eq!(resumed.expect("resume").issue, None);
    host(&daemon, |tx| {
        completion::reopen(tx, "own-failed", Cause::Message).expect("reopen");
        put_owner(tx, "own-missing", AgentState::Waiting);
        put_pin(tx, "own-missing");
        put_pin(tx, "own-unpinned");
    })
    .await;
    let ran = run(&daemon).await;
    assert_eq!((ran.revision, ran.issue), (4, None));
    for node in nodes {
        assert!(running(&daemon, node), "{node}");
    }
    daemon.shutdown();
}
