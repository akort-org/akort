//! What an agent sees: `reconcile_upstream` against the live worker, and the cost of the new schema.

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_mcp::mcp::{estimate_schema_tokens, list_tools_for_role};
use akort_daemon_supervisor::plan_engine::pipelining::worker::spawn_reconcile_worker;
use serde_json::{Value, json};

use super::support::*;
use crate::common::rid;

async fn reconcile_upstream(world: &World, request_id: &str) -> Value {
    let args = json!({
        "action": "reconcile_upstream", "node_id": N, "client_request_id": request_id,
    });
    world.mcp("akort.lane_complete", args).await
}

/// `reconcile_upstream` end to end: the live worker runs the intent and the answer names the way out.
#[tokio::test]
async fn reconcile_upstream_through_mcp() {
    let (world, _) = World::stacked("pipe-mcp", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(P_FILE, "one\nlane\nthree\n"), (N_FILE, "n\n")]);
    let worker = spawn_reconcile_worker(world.daemon.clone());
    let early = reconcile_upstream(&world, &rid()).await;
    assert_eq!(early["reconcile"], "none", "{early}");
    let f1 = world.commit(P, &[(P_FILE, "one\nfinal\nthree\n")]);
    world.finish(P, &f1).await;

    let refused = reconcile_upstream(&world, &rid()).await;
    assert_eq!(phase(&refused), "accepted", "{refused}");
    assert_eq!(refused["reconcile"], "needs_reconcile", "{refused}");
    let upstream = &refused["pipelining"]["upstreams"][0];
    assert_eq!(upstream["prerequisite_id"], P);
    assert_eq!(upstream["reason"], "conflict");
    assert_eq!(upstream["paths"], json!([P_FILE]));
    assert_eq!(upstream["final_sha"], f1.as_str());
    let step = &refused["next_step"];
    let hint = step["hint"].as_str().expect("hint");
    assert!(hint.contains(&format!("git merge {f1}")), "{hint}");
    assert!(hint.contains(P_FILE), "{hint}");
    assert_eq!(step["recommended_tool"], "akort.lane_complete");
    let expected = json!({ "action": "reconcile_upstream", "node_id": N });
    assert_eq!(step["recommended_args"], expected);
    assert_eq!(world.clean_tip(N), c2);

    world.git(N, &["merge", "-q", "-X", "theirs", "-m", "by hand", &f1]);
    let by_hand = world.tip(N);
    let request_id = rid();
    let settled = reconcile_upstream(&world, &request_id).await;
    assert_eq!(settled["reconcile"], "reconciled", "{settled}");
    assert_eq!(
        settled["next_step"]["recommended_tool"],
        "akort.lane_verify"
    );
    world.assert_reconciled(N, P, &f1, &by_hand);
    let inspected = world.inspect(N).await;
    assert_eq!(inspected["pipelining"], settled["pipelining"]);
    let rows = world.reconcile_rows("1");
    let replayed = reconcile_upstream(&world, &request_id).await;
    assert_eq!(replayed["result"], settled["result"]);
    assert_eq!(replayed["reconcile"], "reconciled");
    assert_eq!(world.reconcile_rows("1"), rows, "a replay queues nothing");

    world.evidence(N, &by_hand, None).await;
    let proven = reconcile_upstream(&world, &rid()).await;
    assert_eq!(proven["reconcile"], "reconciled", "{proven}");
    assert_done(&world.mark_done(N).await);
    world.daemon.shutdown();
    within(worker)
        .await
        .expect("the worker ends with the daemon");
}

/// The background run moves the lane while the call is still queued: the caller learns both.
#[tokio::test]
async fn an_overtaken_call_is_answered_with_a_note() {
    let (world, _) = World::stacked("pipe-mcp-note", seam(N, &[N_FILE])).await;
    let named = world.commit(N, &[(N_FILE, "n\n")]);
    let f1 = world.commit(P, &[(P_FILE, "one\nfinal\nthree\n")]);
    world.finish(P, &f1).await;
    let queued = world.reconcile_rows("1");
    let is_queued = async {
        while world.reconcile_rows("1") == queued {
            tokio::task::yield_now().await;
        }
    };
    let request_id = rid();
    let mut call = std::pin::pin!(reconcile_upstream(&world, &request_id));
    tokio::select! {
        answer = &mut call => panic!("answered without a worker: {answer}"),
        () = within(is_queued) => {}
    }
    let worker = spawn_reconcile_worker(world.daemon.clone());
    let answer = call.await;

    assert_eq!(answer["reconcile"], "reconciled", "{answer}");
    let moved_to = world.clean_tip(N);
    assert_ne!(moved_to, named);
    let note = answer["note"].as_str().expect("a note");
    assert!(note.contains(&named) && note.contains(&moved_to), "{note}");
    world.daemon.shutdown();
    within(worker)
        .await
        .expect("the worker ends with the daemon");
}

fn property<'a>(tool: &'a Value, name: &str) -> &'a Value {
    &tool["properties"][name]
}

/// Group 5: the new fields fit every role's budget and reach only the roles that coordinate lanes.
#[test]
fn every_role_stays_within_its_schema_budget() {
    use CanonicalRole::{Lead, Root, SubCoordinator};
    assert_eq!(CanonicalRole::ALL.len(), 11);
    for role in CanonicalRole::ALL {
        let tools = list_tools_for_role(role);
        let tokens = estimate_schema_tokens(&tools);
        let coordinates = matches!(role, Root | SubCoordinator | Lead);
        let cap = if coordinates { 2_750 } else { 1_500 };
        assert!(tokens <= cap, "{role:?}: {tokens} tokens exceed {cap}");

        let schema = |name: &str| {
            let tool = tools.iter().find(|tool| tool.name == name);
            tool.map_or(Value::Null, |tool| tool.input_schema.clone())
        };
        let complete = schema("akort.lane_complete");
        let actions = property(&complete, "action")["enum"].as_array().cloned();
        for action in ["mark_code_ready", "reconcile_upstream"] {
            let offered = actions
                .as_ref()
                .is_some_and(|all| all.contains(&json!(action)));
            assert_eq!(offered, coordinates, "{role:?}: {action}");
        }
        let plan = schema("akort.plan_manage");
        let unlock_on = &property(&plan, "edges")["items"]["properties"]["unlock_on"]["enum"];
        let expected = coordinates.then(|| json!(["verified", "code_ready"]));
        assert_eq!(unlock_on, &expected.unwrap_or(Value::Null), "{role:?}");
    }
}
