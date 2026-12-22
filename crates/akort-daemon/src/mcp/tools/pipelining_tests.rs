use std::collections::BTreeMap;
use std::sync::Arc;

use super::super::tests::{TempDir, open_seeded};
use super::super::wave3c::scope::tests::live_agent;
use super::*;
use crate::fixture::ids;
use crate::plan_engine::pipelining::store;
use crate::plan_engine::pipelining::{CodeReady, Move, PipeliningState, Plan, Proof};
use crate::state::{Attestation, NodeMeta};

const N: &str = "lane-n";
const P: &str = "lane-p";

fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

fn dep(state: ReconcileState, final_sha: Option<String>) -> SpeculativeDep {
    SpeculativeDep {
        base_sha: sha('1'),
        consumed_contracts: BTreeMap::from([("api".to_owned(), 1)]),
        final_sha,
        proof: None,
        bump: None,
        state,
    }
}

fn needs(reason: ReconcileReason, paths: &[&str]) -> ReconcileState {
    ReconcileState::NeedsReconcile(NeedsReconcile {
        reason,
        detail: "detail".into(),
        paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        paths_total: paths.len() as u64,
        bumped_contracts: vec![ContractBump {
            name: "api".into(),
            consumed: 1,
            published: 2,
        }],
    })
}

fn state_with(node_id: &str, deps: Vec<(&str, SpeculativeDep)>) -> DaemonState {
    let mut state = DaemonState::default();
    let meta = NodeMeta {
        mission_id: "m".into(),
        running: true,
        ..Default::default()
    };
    state.internal.nodes.insert(node_id.into(), meta);
    let rows = deps
        .into_iter()
        .map(|(id, dep)| (id.to_owned(), Upstream::Speculative(dep)))
        .collect();
    pipelining(&mut state)
        .upstreams
        .insert(node_id.into(), rows);
    state
}

fn pipelining(state: &mut DaemonState) -> &mut PipeliningState {
    Arc::make_mut(&mut state.internal.pipelining)
}

fn hint(state: &DaemonState) -> String {
    let (hint, args) = lane_step(state, N).expect("a step");
    let rerun = json!({ "action": "reconcile_upstream", "node_id": N });
    assert_eq!(args, rerun);
    hint
}

#[test]
fn both_actions_reach_exactly_the_roles_that_see_mark_done() {
    for role in CanonicalRole::ALL {
        let tools = list_tools_for_role(role);
        println!(
            "{} schema tokens = {}",
            role.as_str(),
            estimate_schema_tokens(&tools)
        );
    }
    let mut holders = Vec::new();
    for role in CanonicalRole::ALL {
        let tools = list_tools_for_role(role);
        let listed = tools.iter().find(|tool| tool.name == "akort.lane_complete");
        let Some(lane_complete) = listed else {
            continue;
        };
        holders.push(role);
        let schema = &lane_complete.input_schema["properties"];
        let actions = json!([
            "mark_done",
            "land_lane",
            "retry_landing",
            "mark_code_ready",
            "reconcile_upstream"
        ]);
        assert_eq!(schema["action"]["enum"], actions, "{}", role.as_str());
        assert!(schema.get("branch").is_some());
        let plan = tools.iter().find(|tool| tool.name == "akort.plan_manage");
        let edge = &plan.expect("plan_manage").input_schema["properties"]["edges"]["items"];
        let unlock_on = &edge["properties"]["unlock_on"]["enum"];
        assert_eq!(unlock_on, &json!(["verified", "code_ready"]));
    }
    let expected = [
        CanonicalRole::Root,
        CanonicalRole::SubCoordinator,
        CanonicalRole::Lead,
    ];
    assert_eq!(holders, expected);
}

#[test]
fn a_node_without_pipelining_state_adds_nothing() {
    let state = DaemonState::default();
    assert_eq!(node_json(&state, N), None);
    assert_eq!(lane_step(&state, N), None);
    assert_eq!(verify_baseline(&state, N), None);
    assert!(speculative_lanes(&state, "m", None).is_empty());
}

#[test]
fn node_json_reports_marks_and_every_upstream() {
    let conflict = needs(ReconcileReason::Conflict, &["src/a.rs"]);
    let mut state = state_with(N, vec![(P, dep(conflict, Some(sha('2'))))]);
    let after_done = ("lane-q".to_owned(), Upstream::AfterDone);
    let rows = pipelining(&mut state).upstreams.get_mut(N).expect("rows");
    rows.extend([after_done]);
    let expected = json!({
        "code_ready": null,
        "reconcile_state": "needs_reconcile",
        "move_in_progress": false,
        "verify_baseline": { "sha": sha('1'), "conflicts": [] },
        "upstreams": [
            {
                "prerequisite_id": P,
                "disposition": "speculative",
                "base_sha": sha('1'),
                "final_sha": sha('2'),
                "consumed_contracts": { "api": 1 },
                "proof": null,
                "state": "needs_reconcile",
                "reason": "conflict",
                "detail": "detail",
                "paths": ["src/a.rs"],
                "paths_total": 1,
                "bumped_contracts": [{ "name": "api", "consumed": 1, "published": 2 }],
                "observed_tip": null,
                "reconciled_sha": null,
            },
            { "prerequisite_id": "lane-q", "disposition": "after_done" },
        ],
    });
    assert_eq!(node_json(&state, N), Some(expected));

    let mark = CodeReady {
        code_ready: true,
        sha: sha('3'),
        branch: Some("p".into()),
        final_sha: None,
    };
    pipelining(&mut state).nodes.insert(P.into(), mark);
    let marked = node_json(&state, P).expect("marked node");
    let code_ready = json!({ "sha": sha('3'), "branch": "p", "final_sha": null });
    assert_eq!(marked["code_ready"], code_ready);
    assert_eq!(marked["reconcile_state"], "none");
    assert_eq!(marked["upstreams"], json!([]));
}

#[test]
fn hints_name_exact_paths_commits_and_versions() {
    let final_sha = Some(sha('2'));
    let blocked = |reason, paths: &[&str]| {
        hint(&state_with(
            N,
            vec![(P, dep(needs(reason, paths), final_sha.clone()))],
        ))
    };
    let conflict = blocked(ReconcileReason::Conflict, &["src/a.rs", "d ir/b.rs"]);
    assert!(conflict.contains(r#"src/a.rs, "d ir/b.rs""#), "{conflict}");
    assert!(conflict.contains(&format!("git merge {}", sha('2'))));
    let bumped = blocked(ReconcileReason::ContractBumped, &[]);
    assert!(bumped.starts_with("contract api v1->v2: adapt lane lane-n"));
    let unsafe_base = blocked(ReconcileReason::NoSafeBase, &[]);
    assert!(unsafe_base.contains("silently restore files upstream deleted"));
    assert!(unsafe_base.contains("git diff 222222222222 HEAD"));

    let pending = state_with(N, vec![(P, dep(ReconcileState::None, final_sha.clone()))]);
    assert!(hint(&pending).starts_with("lane-p finished at 2222"));
    let waiting = state_with(N, vec![(P, dep(ReconcileState::None, None))]);
    assert_eq!(lane_step(&waiting, N), None);
}

#[test]
fn a_reconciled_lane_is_sent_to_verification_until_it_has_evidence() {
    let reconciled_sha = sha('4');
    let mut settled = dep(
        ReconcileState::Reconciled { reconciled_sha },
        Some(sha('2')),
    );
    settled.proof = Some(Proof {
        upstream_sha: sha('2'),
        tip: sha('5'),
    });
    let mut state = state_with(N, vec![(P, settled)]);
    let need = first_need(&state, N).expect("need");
    assert!(!need.rerun);
    assert!(
        need.hint.contains(&sha('5')) && need.hint.contains("lane_verify"),
        "{}",
        need.hint
    );
    assert_eq!(lane_step(&state, N), None, "the rail must not loop back");
    let mut meta = state.internal.nodes.get(N).expect("meta").clone();
    meta.attestation = Some(Attestation::default());
    state.internal.nodes.insert(N.into(), meta);
    assert_eq!(lane_step(&state, N), None);

    let open = Move {
        repo_root: "/r".into(),
        worktree_path: "/w".into(),
        branch: "n".into(),
        old_tip: sha('4'),
        new_tip: sha('5'),
        plan: Plan {
            updates: Vec::new(),
            baseline: None,
        },
    };
    pipelining(&mut state).moves.insert(N.into(), open);
    assert!(hint(&state).contains("unfinished reconcile move"));
}

#[test]
fn every_hint_fits_and_never_cuts_a_path() {
    use ReconcileReason as R;
    let node_id = "0198c0de-0000-7000-8000-00000000000n";
    let upstream = "0198c0de-0000-7000-8000-00000000000p";
    let long = format!("src/{}/end.rs", "deep".repeat(40));
    let paths = ["src/first.rs", &long, "src/c.rs", "d.rs", "e.rs", "f.rs"];
    for reason in [
        R::Conflict,
        R::ContractBumped,
        R::UpstreamNotContained,
        R::NoSafeBase,
        R::FinalShaUnavailable,
        R::WorktreeUnresolved,
        R::WorktreeDirty,
        R::WorktreeDetached,
        R::WorktreeCollision,
        R::MoveInterrupted,
        R::RemoteWorktree,
        R::ContentFilter,
        R::GitUnsupported,
        R::GitFailed,
    ] {
        let state = needs(reason, &paths);
        let ReconcileState::NeedsReconcile(record) = &state else {
            unreachable!()
        };
        let dep = dep(state.clone(), Some("a".repeat(64)));
        let hint = needs_hint(node_id, upstream, &dep, record);
        assert!(
            hint.len() < MAX_HINT_BYTES,
            "{reason:?} {}: {hint}",
            hint.len()
        );
        assert!(!hint.contains("deepdeep") || hint.contains(&long), "{hint}");
    }
    let names: Vec<String> = (0..9).map(|n| format!("api-{n} v1->v2")).collect();
    let listed = fit(&names, 9, |names| names.to_owned());
    assert!(listed.ends_with("api-4 v1->v2 (+4 more)"), "{listed}");
}

#[test]
fn the_default_baseline_prefers_the_stored_one() {
    let mut state = state_with(N, vec![(P, dep(ReconcileState::None, None))]);
    let sha_of = |state: &DaemonState| verify_baseline(state, N).map(|baseline| baseline.sha);
    assert_eq!(sha_of(&state), Some(sha('1')));
    let second = Upstream::Speculative(dep(ReconcileState::None, None));
    let rows = pipelining(&mut state).upstreams.get_mut(N).expect("rows");
    rows.insert("lane-q".into(), second);
    assert_eq!(sha_of(&state), None, "two bases have no single default");
    let stored = ReconcileBaseline {
        sha: sha('7'),
        conflicts: vec!["a.rs".into()],
    };
    let baselines = &mut pipelining(&mut state).baselines;
    baselines.insert(N.into(), stored.clone());
    assert_eq!(verify_baseline(&state, N), Some(stored));
}

#[test]
fn speculative_lanes_tell_where_a_launched_lane_starts() {
    let mut state = state_with(N, vec![(P, dep(ReconcileState::None, None))]);
    let mark = CodeReady {
        code_ready: true,
        sha: sha('1'),
        branch: Some("p".into()),
        final_sha: None,
    };
    pipelining(&mut state).nodes.insert(P.into(), mark);
    let lane = json!({
        "node_id": N,
        "prerequisite_id": P,
        "base_sha": sha('1'),
        "branch": "p",
        "contracts": { "api": 1 },
        "locks_pending": [],
    });
    for selected in [None, Some(N)] {
        let lanes = speculative_lanes(&state, "m", selected);
        assert_eq!(lanes, std::slice::from_ref(&lane));
    }
    assert!(speculative_lanes(&state, "m", Some(P)).is_empty());
    assert!(speculative_lanes(&state, "other", None).is_empty());
}

/// An unbound mission whose `N` owes `P`; `owner` holds both.
async fn seed(daemon: &AkortDaemon, owner: &'static str) {
    let seeded = daemon.host(move |tx| {
        for id in [N, P] {
            let meta = NodeMeta {
                mission_id: ids::MISSION_LIVE.into(),
                repo_id: "atlas-app".into(),
                ..Default::default()
            };
            tx.internal().nodes.insert(id.into(), meta);
            tx.put(v1::PlanNode {
                id: id.into(),
                revision: 1,
                owner: owner.into(),
                requires_pr: Some(false),
                ..Default::default()
            });
        }
        let row = Upstream::Speculative(dep(ReconcileState::None, None));
        store::put_upstream(tx, N, P, row)
    });
    seeded.await.expect("host").expect("seed");
}

async fn call(daemon: &AkortDaemon, actor: &Actor, args: Value) -> Result<Value, McpError> {
    dispatch_mcp_tool(daemon, actor, McpTool::LaneComplete, Access::Full, &args).await
}

#[tokio::test]
async fn calls_are_scoped_and_their_arguments_checked() {
    let dir = TempDir::new("pipelining-args");
    let daemon = open_seeded(&dir);
    seed(&daemon, ids::AGENT_COORDINATOR).await;
    let owner = Actor::owner();
    let head = sha('a');
    for args in [
        json!({ "action": "mark_done", "node_id": N, "branch": "n" }),
        json!({ "action": "reconcile_upstream", "node_id": N, "branch": "n" }),
        json!({ "action": "mark_code_ready", "node_id": N, "head_sha": "abc" }),
        json!({ "action": "mark_code_ready", "node_id": N }),
        json!({ "action": "reconcile_upstream" }),
    ] {
        let refused = call(&daemon, &owner, args.clone()).await;
        let code = refused.expect_err("invalid").code();
        assert_eq!(code, "INVALID_ARGUMENT", "{args}");
    }

    let mark = json!({ "action": "mark_code_ready", "node_id": P, "head_sha": head });
    let refused = call(&daemon, &owner, mark.clone()).await.expect("receipt");
    assert_eq!(refused["phase"], "rejected", "{refused}");
    assert_eq!(refused["issue"]["blockers"]["kind"], COMMIT_MISSING);
    let hint = refused["next_step"]["hint"].as_str().expect("hint");
    assert!(hint.starts_with(COMMIT_MISSING), "{hint}");
    assert_eq!(refused.get("pipelining"), None);

    let lead = live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
    let reconcile = json!({ "action": "reconcile_upstream", "node_id": N });
    for args in [mark, reconcile] {
        let denied = call(&daemon, &lead, args).await.expect_err("not its lane");
        assert_eq!(denied.code(), "PERMISSION_DENIED");
    }
    daemon.shutdown();
}

async fn reconcile_briefly(daemon: &AkortDaemon, request_id: &str) -> Value {
    let args = json!({ "action": "reconcile_upstream", "node_id": N });
    let args = args.as_object().expect("object");
    let limit = Duration::from_millis(50);
    let answered = reconcile_within(daemon, &Actor::owner(), args, request_id, limit).await;
    let (payload, is_error) = answered.expect("answer");
    assert!(!is_error, "{payload}");
    payload
}

#[tokio::test]
async fn an_unfinished_wait_is_reported_as_running() {
    let dir = TempDir::new("pipelining-wait");
    let daemon = open_seeded(&dir);
    seed(&daemon, "").await;
    let request_id = akort_proto::new_request_id();
    let payload = reconcile_briefly(&daemon, &request_id).await;
    assert_eq!(payload["phase"], "accepted");
    assert_eq!(payload["reconcile"], "running");
    assert_eq!(payload["pipelining"]["upstreams"][0]["prerequisite_id"], P);
    let args = &payload["next_step"]["recommended_args"];
    assert_eq!(args["client_request_id"], json!(request_id));
    daemon.shutdown();
}

#[tokio::test]
async fn a_wait_that_times_out_leaves_the_intent_intact() {
    let dir = TempDir::new("pipelining-intent");
    let daemon = open_seeded(&dir);
    seed(&daemon, "").await;
    let request_id = akort_proto::new_request_id();
    let first = reconcile_briefly(&daemon, &request_id).await;
    let replay = reconcile_briefly(&daemon, &request_id).await;
    assert_eq!(first["result"], replay["result"]);
    let rows = daemon.store.read_sql(|sql| {
        let mut rows =
            sql.prepare("SELECT intent_key, state FROM outbox WHERE kind = 'plan_reconcile'")?;
        let rows = rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<Vec<(String, String)>, _>>()?)
    });
    let key = first["result"]["id"].as_str().expect("key").to_owned();
    assert_eq!(rows.await.expect("read"), [(key, "pending".to_owned())]);
    assert_eq!(first.get("wait_error"), None);
    daemon.shutdown();
}

#[tokio::test]
async fn an_omitted_baseline_is_the_upstream_not_the_lanes_own_head() {
    let dir = TempDir::new("pipelining-baseline");
    let daemon = open_seeded(&dir);
    seed(&daemon, ids::AGENT_LOCATION_STREAM).await;
    let attested = daemon.host(|tx| {
        let mut meta = tx.internal().nodes.entry(N.into()).or_default();
        meta.attestation = Some(Attestation {
            head_sha: sha('8'),
            passed: Some(true),
            ..Default::default()
        });
        Ok(())
    });
    attested.await.expect("host").expect("attest");
    let lead = live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
    let verify = |baseline: Option<String>| {
        let mut args = json!({ "action": "verify", "node_id": N });
        if let Some(id) = baseline {
            args["baseline_ref"] = json!({ "kind": "refs", "id": id });
        }
        let (daemon, lead) = (&daemon, &lead);
        async move {
            let tool = McpTool::LaneVerify;
            let sent = dispatch_mcp_tool(daemon, lead, tool, Access::Full, &args).await;
            let payload = sent.expect("receipt");
            assert_eq!(payload["phase"], "accepted", "{payload}");
            daemon.read(|state| {
                let meta = state.internal.nodes.get(N).expect("node");
                let attempt = meta.attestation.as_ref().expect("attempt");
                (attempt.baseline_id.clone(), attempt.head_sha.clone())
            })
        }
    };
    assert_eq!(verify(Some(sha('9'))).await, (sha('9'), sha('8')));
    assert_eq!(verify(None).await, (sha('1'), sha('8')));

    let stored = daemon.host(|tx| {
        let baseline = ReconcileBaseline {
            sha: sha('7'),
            conflicts: Vec::new(),
        };
        store::put_baseline(tx, N, baseline)
    });
    stored.await.expect("host").expect("baseline");
    assert_eq!(verify(None).await, (sha('7'), sha('8')));
    daemon.shutdown();
}
