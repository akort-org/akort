// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end integration regression tests for `commit_dag` hardening (R1 P1 #1-#6 and P2 #5).

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::common;
use akort_daemon_authz::mcp_error::McpError;
use akort_daemon_authz::role_config::ROLE_CONFIG_META_PREFIX;
use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_kernel::state::{AgentMeta, MissionMeta};
use akort_daemon_mcp::mcp::{
    McpTokenAuthority, MintTokenSpec, ToolCallResult, dispatch_builtin_tool,
};
use akort_daemon_plan_engine::plan_engine::shape::validate_plan;
use akort_daemon_plan_engine::pr_sync::github::GithubClient;
use akort_daemon_plan_engine::pr_sync::{GITHUB, OUTBOX_KIND_LAND_LANE, token_key, vault_record};
use akort_daemon_runtime::bound::forge_outbox::drain_forge_outbox;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_proto::v1;
use common::mesh::MemoryVault;
use common::{TestDir, assert_accepted, clock, count, meta, open_plain, rid, shutdown, target};
use serde_json::{Value, json};

const ENV: &str = "local";
const MISSION_A: &str = "mission-hardening-a";
const MISSION_B: &str = "mission-hardening-b";
const REPO: &str = "repo-hardening";
const MAX_MCP_BYTES: usize = 32 * 1024;

fn open_clean(dir: &TestDir, clk: Arc<ManualClock>) -> Arc<AkortDaemon> {
    open_plain(dir, ENV, clk)
}
async fn seed_missions(d: &AkortDaemon, ids: &[&str]) {
    let mids: Vec<String> = ids.iter().map(|m| (*m).to_owned()).collect();
    d.host(move |tx| {
        for mid in mids {
            let mm = MissionMeta {
                owner_epoch: 1,
                owner_environment_id: ENV.into(),
                ..Default::default()
            };
            tx.internal().missions.insert(mid.clone(), mm);
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", &mid, 1)),
                project_id: format!("proj-{mid}"),
                root_id: format!("root-{mid}"),
                title: format!("Mission {mid}"),
                owner_epoch: 1,
                pause_phase: Some(v1::PausePhase::Live as i32),
                ..Default::default()
            });
        }
        Ok(())
    })
    .await
    .expect("host")
    .expect("seed missions");
}
async fn setup(name: &str) -> (TestDir, Arc<ManualClock>, Arc<AkortDaemon>) {
    let (dir, clk) = (TestDir::new(name), clock());
    let d = open_clean(&dir, clk.clone());
    seed_missions(&d, &[MISSION_A]).await;
    (dir, clk, d)
}
async fn mint_agent(d: &AkortDaemon, id: &str, role: &str, mid: &str) -> Actor {
    let (aid, rk, m) = (id.to_owned(), role.to_owned(), mid.to_owned());
    d.host(move |tx| {
        let am = AgentMeta {
            mission_id: m,
            turn_id: format!("turn-{aid}-1"),
            turn_settled: true,
            ..Default::default()
        };
        tx.internal().agents.insert(aid.clone(), am);
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", &aid, 1)),
            thread_id: format!("thread-{aid}"),
            title: aid.clone(),
            role_key: rk,
            state: Some(v1::AgentState::Waiting as i32),
            execution_environment_id: ENV.into(),
            ..Default::default()
        });
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", &aid, 1)),
            agent_id: aid,
            generation: 1,
            account_key: "acct-test".into(),
            route: Some(v1::RouteTarget {
                environment_id: ENV.into(),
                harness_key: "claude".into(),
                model_key: "claude-opus".into(),
                pool_key: "pool-test".into(),
                effort_key: None,
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            }),
            ..Default::default()
        });
        Ok(())
    })
    .await
    .expect("host")
    .expect("seed agent");
    let spec = MintTokenSpec {
        agent_id: id.into(),
        role_key: role.into(),
        mission_id: mid.into(),
        owner_epoch: 1,
        pin_generation: 1,
    };
    let minted = McpTokenAuthority::new()
        .expect("auth")
        .mint_agent_token(d, spec)
        .await
        .expect("mint");
    Actor::agent(minted.token_id, id, role, mid, 1, 1)
}
fn counts(d: &AkortDaemon, mid: &str) -> (usize, usize, usize, usize, u64) {
    d.read(|s| {
        let rev = s.internal.missions.get(mid).map_or(0, |m| m.plan_revision);
        (
            s.tables.plan_nodes.len(),
            s.tables.edges.len(),
            s.tables.file_locks.len(),
            s.tables.contracts.len(),
            rev,
        )
    })
}
fn n(id: &str, kind: &str, files: &[&str]) -> Value {
    json!({ "id": id, "title": id, "kind": kind, "owned_files": files })
}
fn e(from: &str, to: &str, out: &str) -> Value {
    json!({ "prerequisite_id": from, "dependent_id": to, "required_output": out })
}
fn c(name: &str, publisher: &str, version: u64) -> Value {
    json!({ "name": name, "publisher_node_id": publisher, "version": version })
}
fn dag(
    mid: &str,
    rev: u64,
    req: &str,
    dry: bool,
    nodes: Value,
    edges: Value,
    contracts: Value,
) -> Value {
    json!({
        "action": "commit_dag", "mission_id": mid, "repo_id": REPO,
        "expected_revision": rev, "client_request_id": req,
        "dry_run": dry, "nodes": nodes, "edges": edges, "contracts": contracts,
    })
}
fn nodes_only(mid: &str, rev: u64, dry: bool, nodes: Value) -> Value {
    dag(mid, rev, &rid(), dry, nodes, json!([]), json!([]))
}
async fn call(d: &AkortDaemon, actor: &Actor, args: Value) -> Result<ToolCallResult, McpError> {
    dispatch_builtin_tool(d, actor, "akort.plan_manage", args).await
}
fn assert_diag(payload: &Value, code: &str) {
    assert_eq!(payload["phase"], "rejected", "{payload}");
    let diags = payload["diagnostics"].as_array().expect("diags");
    assert!(
        diags.iter().any(|d| d["code"] == code),
        "expected {code} in {payload}"
    );
    assert!(
        !payload["next_step"]["hint"]
            .as_str()
            .expect("hint")
            .trim()
            .is_empty()
    );
}
async fn release_grant(d: &AkortDaemon, actor: &Actor, grant_ref: v1::Ref) {
    let req = v1::ReleaseFilesRequest {
        meta: meta(target(ENV), 0),
        grant_ref: Some(grant_ref),
        ..Default::default()
    };
    assert_accepted(&d.submit(actor, req).await.expect("release_files"));
}
async fn exec_sql(d: &AkortDaemon, sql: &'static str, p: Vec<rusqlite::types::Value>) {
    d.host(move |tx| {
        tx.sql
            .execute(sql, rusqlite::params_from_iter(p))
            .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
        Ok(())
    })
    .await
    .expect("host")
    .expect("sql");
}

#[tokio::test]
async fn p1_1_incremental_append_uses_complete_combined_graph() {
    let (dir, clk, d) = setup("dag-h-p1-1").await;
    let owner = Actor::owner();
    let ns = json!([
        n("seam", "seam", &["crates/alpha/src/lib.rs"]),
        n("lane_a", "lane", &["crates/alpha/src/a.rs"]),
        n("lane_b", "lane", &["crates/beta/src/b.rs"]),
        n("wire_up", "lane", &["crates/alpha/src/wire.rs"]),
    ]);
    let es = json!([
        e("seam", "lane_a", "contract:alpha_seam@>=1"),
        e("seam", "lane_b", "contract:alpha_seam@>=1"),
        e("lane_a", "wire_up", "contract:lane_a_out@>=1"),
        e("lane_b", "wire_up", "contract:lane_b_out@>=1"),
    ]);
    let cs = json!([
        c("alpha_seam", "seam", 1),
        c("lane_a_out", "lane_a", 1),
        c("lane_b_out", "lane_b", 1)
    ]);
    let first = call(&d, &owner, dag(MISSION_A, 0, &rid(), false, ns, es, cs))
        .await
        .expect("init");
    assert!(!first.is_error && first.payload["metrics"]["critical_path"] == 3);

    let app_args = dag(
        MISSION_A,
        1,
        &rid(),
        false,
        json!([n("build", "build", &[]), n("review", "review", &[])]),
        json!([e("wire_up", "build", ""), e("build", "review", "")]),
        json!([]),
    );
    let app = call(&d, &owner, app_args).await.expect("append");
    assert!(!app.is_error && app.payload["revision"] == 2);
    let val = d.read(|s| validate_plan(s, MISSION_A).expect("validate_plan"));
    assert_eq!(val["metrics"]["critical_path"], 5);
    assert_eq!(
        app.payload["metrics"]["critical_path"],
        val["metrics"]["critical_path"]
    );

    let cyc_args = dag(
        MISSION_A,
        2,
        &rid(),
        false,
        json!([n("back", "lane", &["crates/gamma/src/back.rs"])]),
        json!([
            e("review", "back", "contract:rev_out@>=1"),
            e("back", "seam", "contract:back_out@>=1")
        ]),
        json!([c("rev_out", "review", 1), c("back_out", "back", 1)]),
    );
    let cyc = call(&d, &owner, cyc_args).await.expect("cycle");
    assert!(cyc.is_error);
    assert_diag(&cyc.payload, "cycle");
    assert_eq!(counts(&d, MISSION_A), (6, 6, 4, 3, 2));
    shutdown(d);
    let reopened = open_clean(&dir, clk);
    assert_eq!(counts(&reopened, MISSION_A), (6, 6, 4, 3, 2));
    assert!(reopened.read(|s| s.get::<v1::PlanNode>("back").is_none()));
    shutdown(reopened);
}

#[tokio::test]
async fn p1_2_hyphenated_node_ids_do_not_collide_on_edge_keys() {
    let (dir, clk, d) = setup("dag-h-p1-2").await;
    let ns = json!([
        n("a", "lane", &["crates/alpha/src/a.rs"]),
        n("b-c", "lane", &["crates/beta/src/bc.rs"]),
        n("a-b", "lane", &["crates/alpha/src/ab.rs"]),
        n("c", "lane", &["crates/beta/src/c.rs"]),
    ]);
    let es = json!([
        e("a", "b-c", "contract:a_out@>=1"),
        e("a-b", "c", "contract:ab_out@>=1")
    ]);
    let cs = json!([c("a_out", "a", 1), c("ab_out", "a-b", 1)]);
    assert!(
        !call(
            &d,
            &Actor::owner(),
            dag(MISSION_A, 0, &rid(), false, ns, es, cs)
        )
        .await
        .expect("ok")
        .is_error
    );
    let check = |daemon: &AkortDaemon| {
        daemon.read(|s| {
            let pairs: BTreeSet<(&str, &str)> = s
                .tables
                .edges
                .values()
                .map(|x| (x.prerequisite_id.as_str(), x.dependent_id.as_str()))
                .collect();
            assert_eq!(s.tables.edges.len(), 2);
            assert_eq!(pairs, BTreeSet::from([("a", "b-c"), ("a-b", "c")]));
        });
    };
    check(&d);
    shutdown(d);
    let reopened = open_clean(&dir, clk);
    check(&reopened);
    shutdown(reopened);
}

#[tokio::test]
async fn p1_3_subtree_authz_and_foreign_lock_redaction() {
    let dir = TestDir::new("dag-h-p1-3");
    let d = open_clean(&dir, clock());
    seed_missions(&d, &[MISSION_A, MISSION_B]).await;
    let (l1, l2, lf) = (
        mint_agent(&d, "lead_1", "lead", MISSION_A).await,
        mint_agent(&d, "lead_2", "lead", MISSION_A).await,
        mint_agent(&d, "lead_foreign", "lead", MISSION_B).await,
    );
    let s1 = call(
        &d,
        &l1,
        nodes_only(
            MISSION_A,
            0,
            false,
            json!([n("n_lead1", "lane", &["crates/one/src/a.rs"])]),
        ),
    )
    .await
    .expect("s1");
    let sf = call(
        &d,
        &lf,
        nodes_only(
            MISSION_B,
            0,
            false,
            json!([n("n_foreign", "lane", &["crates/secret/src/private.rs"])]),
        ),
    )
    .await
    .expect("sf");
    assert!(!s1.is_error && !sf.is_error);
    let before = counts(&d, MISSION_A);

    let bad_e_args = dag(
        MISSION_A,
        1,
        &rid(),
        false,
        json!([n("l2e", "lane", &["crates/two/src/e.rs"])]),
        json!([e("n_lead1", "l2e", "contract:c@>=1")]),
        json!([]),
    );
    let bad_c_args = dag(
        MISSION_A,
        1,
        &rid(),
        false,
        json!([n("l2c", "lane", &["crates/two/src/c.rs"])]),
        json!([]),
        json!([c("hijack", "n_lead1", 1)]),
    );
    assert!(matches!(
        call(&d, &l2, bad_e_args).await.expect_err("edge"),
        McpError::PermissionDenied(_)
    ));
    assert!(matches!(
        call(&d, &l2, bad_c_args).await.expect_err("contract"),
        McpError::PermissionDenied(_)
    ));
    assert_eq!(counts(&d, MISSION_A), before);

    for dry_run in [true, false] {
        let out = call(
            &d,
            &l2,
            nodes_only(
                MISSION_A,
                1,
                dry_run,
                json!([n("probe", "seam", &["crates/secret/"])]),
            ),
        )
        .await
        .expect("overlap");
        assert!(out.is_error, "dry_run={dry_run}");
        assert_diag(&out.payload, "concurrent_file_overlap");
        let diag = out.payload["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["code"] == "concurrent_file_overlap")
            .unwrap();
        assert!(diag["node_b"] == "<redacted>" && diag["path_b"] == "<redacted>");
        let raw = serde_json::to_string(&out.payload).unwrap();
        assert!(
            !raw.contains("n_lead1")
                && !raw.contains("n_foreign")
                && !raw.contains("crates/secret/src/private.rs"),
            "dry_run={dry_run}: {raw}"
        );
        assert_eq!(counts(&d, MISSION_A), before);
    }
    shutdown(d);
}

#[tokio::test]
async fn p1_4_canonical_repo_exclusive_locks_and_automatic_handoff() {
    let (_dir, _clk, d) = setup("dag-h-p1-4").await;
    let owner = Actor::owner();
    let spoof_args = json!({
        "action": "commit_dag", "mission_id": MISSION_A, "repo_id": "repo-a",
        "expected_revision": 0, "client_request_id": rid(),
        "nodes": [
            { "id": "ra", "title": "ra", "kind": "lane", "repo_id": "repo-a", "owned_files": ["crates/sub/src/shared.rs"] },
            { "id": "rb", "title": "rb", "kind": "lane", "repo_id": "repo-b", "owned_files": ["crates/sub/src/shared.rs"] }
        ],
    });
    let spoof = call(&d, &owner, spoof_args).await.expect("spoof");
    assert!(spoof.is_error && spoof.payload["issue"]["code"] == "ISSUE_CODE_INVALID_ARGUMENT");
    assert_eq!(counts(&d, MISSION_A), (0, 0, 0, 0, 0));

    let ns = json!([
        n("lane_a", "lane", &["crates/sub/src/a.rs"]),
        n("lane_b", "lane", &["crates/sub/src/a.rs"]),
        n("seam", "seam", &["crates/pkg/src/"]),
        n("lane_c", "lane", &["crates/pkg/src/item.rs"]),
    ]);
    let es = json!([
        e("lane_a", "lane_b", "contract:la_out@>=1"),
        e("seam", "lane_c", "contract:pkg_out@>=1")
    ]);
    let cs = json!([c("la_out", "lane_a", 1), c("pkg_out", "seam", 1)]);
    assert!(
        !call(&d, &owner, dag(MISSION_A, 0, &rid(), false, ns, es, cs))
            .await
            .expect("ordered")
            .is_error
    );

    let (ga, gs) = d.read(|s| {
        assert_eq!(s.tables.file_locks.len(), 2);
        let la = s
            .get::<v1::FileLock>(&format!("{REPO}:crates/sub/src/a.rs"))
            .expect("la");
        let sm = s
            .get::<v1::FileLock>(&format!("{REPO}:crates/pkg/src/"))
            .expect("sm");
        assert!(la.holder_lane_id == "lane_a" && sm.holder_lane_id == "seam");
        assert!(
            s.get::<v1::FileLock>(&format!("{REPO}:crates/pkg/src/item.rs"))
                .is_none()
        );
        (la.grant_ref.clone().unwrap(), sm.grant_ref.clone().unwrap())
    });
    assert_eq!(
        d.read(|s| validate_plan(s, MISSION_A).expect("val"))["metrics"]["ownership_entries"],
        4
    );

    release_grant(&d, &owner, ga).await;
    assert_eq!(
        d.read(|s| s
            .get::<v1::FileLock>(&format!("{REPO}:crates/sub/src/a.rs"))
            .unwrap()
            .holder_lane_id
            .clone()),
        "lane_b"
    );
    release_grant(&d, &owner, gs).await;
    d.read(|s| {
        assert!(
            s.get::<v1::FileLock>(&format!("{REPO}:crates/pkg/src/"))
                .is_none()
        );
        assert_eq!(
            s.get::<v1::FileLock>(&format!("{REPO}:crates/pkg/src/item.rs"))
                .unwrap()
                .holder_lane_id,
            "lane_c"
        );
    });
    shutdown(d);
}

#[tokio::test]
async fn p1_5_large_dry_run_never_spills_and_oversized_rejection_keeps_next_step() {
    let (_dir, _clk, d) = setup("dag-h-p1-5").await;
    let owner = Actor::owner();
    let sql = "SELECT COUNT(*) FROM entities WHERE kind = 'artifacts'";
    let (mem0, sql0) = (d.read(|s| s.tables.artifacts.len()), count(&d, sql));

    let valid: Vec<Value> = (0..150)
        .map(|i| {
            n(
                &format!("large-{i:03}"),
                "lane",
                &[&format!("crates/m{}/src/f{i}.rs", i / 10)],
            )
        })
        .collect();
    let dry = call(
        &d,
        &owner,
        nodes_only(MISSION_A, 0, true, Value::Array(valid)),
    )
    .await
    .expect("dry");
    assert!(!dry.is_error && !dry.spilled && dry.artifact_ref.is_none());
    assert!(serde_json::to_string(&dry.payload).unwrap().len() <= MAX_MCP_BYTES);
    assert_eq!(
        (d.read(|s| s.tables.artifacts.len()), count(&d, sql)),
        (mem0, sql0)
    );

    let shared = format!("crates/alpha/src/{}.rs", "p".repeat(90));
    let invalid: Vec<Value> = (0..60)
        .map(|i| n(&format!("ov-{i:03}"), "lane", &[&shared]))
        .collect();
    let bad = call(
        &d,
        &owner,
        nodes_only(MISSION_A, 0, false, Value::Array(invalid)),
    )
    .await
    .expect("bad");
    assert!(bad.is_error && !bad.spilled && bad.payload["diagnostics_truncated"] == true);
    assert!(serde_json::to_string(&bad.payload).unwrap().len() < MAX_MCP_BYTES);
    assert!(
        !bad.payload["next_step"]["hint"]
            .as_str()
            .unwrap()
            .trim()
            .is_empty()
    );
    shutdown(d);
}

#[tokio::test]
async fn p1_6_durable_rejected_replay_and_accepted_replay_past_256_commits() {
    let (dir, clk, d) = setup("dag-h-p1-6").await;
    let owner = Actor::owner();
    let fill_mids: Vec<String> = (0..13).map(|i| format!("mission-fill-{i:02}")).collect();
    let fill_refs: Vec<&str> = fill_mids.iter().map(String::as_str).collect();
    seed_missions(&d, &fill_refs).await;

    let ok_args = dag(
        MISSION_A,
        0,
        &rid(),
        false,
        json!([
            n("ok-a", "seam", &["crates/alpha/src/lib.rs"]),
            n("ok-b", "lane", &["crates/alpha/src/b.rs"])
        ]),
        json!([e("ok-a", "ok-b", "contract:ok_seam@>=1")]),
        json!([c("ok_seam", "ok-a", 1)]),
    );
    let first_ok = call(&d, &owner, ok_args.clone()).await.expect("ok");
    assert!(!first_ok.is_error && first_ok.payload["replayed"] == false);

    let nine: Vec<String> = (1..=9)
        .map(|i| format!("crates/alpha/src/f{i}.rs"))
        .collect();
    let rej_args = nodes_only(
        MISSION_A,
        1,
        false,
        json!([{ "id": "too-many", "title": "too-many", "kind": "lane", "owned_files": nine }]),
    );
    let first_rej = call(&d, &owner, rej_args.clone()).await.expect("rej");
    assert!(first_rej.is_error);
    assert_diag(&first_rej.payload, "lane_too_many_files");

    for (m, mid) in fill_mids.iter().enumerate() {
        for rev in 0..20u64 {
            let node = n(
                &format!("f-{m:02}-{rev:02}"),
                "lane",
                &[&format!("crates/fill/m{m}/f{rev}.rs")],
            );
            assert!(
                !call(&d, &owner, nodes_only(mid, rev, false, json!([node])))
                    .await
                    .expect("fill")
                    .is_error
            );
        }
    }

    shutdown(d);
    let reopened = open_clean(&dir, clk);
    let rep_rej = call(&reopened, &owner, rej_args).await.expect("rep_rej");
    assert!(rep_rej.is_error);
    for key in ["diagnostics", "metrics"] {
        assert_eq!(rep_rej.payload[key], first_rej.payload[key]);
    }
    assert_eq!(
        rep_rej.payload["next_step"]["hint"],
        first_rej.payload["next_step"]["hint"]
    );

    let rep_ok = call(&reopened, &owner, ok_args).await.expect("rep_ok");
    assert!(!rep_ok.is_error && rep_ok.payload["replayed"] == true);
    for key in ["revision", "metrics", "ready_node_ids"] {
        assert_eq!(rep_ok.payload[key], first_ok.payload[key]);
    }
    shutdown(reopened);
}

#[tokio::test]
async fn p2_5_cross_mission_allowlist_tombstone_and_simultaneous_cas() {
    let (dir, clk) = (TestDir::new("dag-h-p2-5"), clock());
    let d = open_clean(&dir, clk.clone());
    seed_missions(&d, &[MISSION_A, MISSION_B]).await;
    let lead_a = mint_agent(&d, "lead_a", "lead", MISSION_A).await;

    let one = |mid, rev, id, p| nodes_only(mid, rev, false, json!([n(id, "lane", &[p])]));
    let cross = call(&d, &lead_a, one(MISSION_B, 0, "xm", "crates/x/src/a.rs"))
        .await
        .expect_err("cross");
    assert!(matches!(cross, McpError::PermissionDenied(_)));
    assert_eq!(counts(&d, MISSION_B), (0, 0, 0, 0, 0));

    let lead_args = one(MISSION_A, 0, "la-ok", "crates/a/src/ok.rs");
    assert!(
        !call(&d, &lead_a, lead_args.clone())
            .await
            .expect("lead ok")
            .is_error
    );

    let narrowed = json!({ "allowed_builtin_tools": ["plan_read"] }).to_string();
    exec_sql(&d, "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value", vec![format!("{ROLE_CONFIG_META_PREFIX}lead").into(), narrowed.into()]).await;
    assert!(matches!(
        call(&d, &lead_a, lead_args)
            .await
            .expect_err("narrowed replay"),
        McpError::PermissionDenied(_)
    ));

    exec_sql(&d, "INSERT INTO archived_plan_nodes (mission_id, node_id, milestone_id, range_ordinal, final_revision, body, archived_cursor) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)", vec![MISSION_A.to_owned().into(), "archived-node".to_owned().into(), "ms-1".to_owned().into(), 1i64.into(), 1i64.into(), b"{}".to_vec().into(), 1i64.into()]).await;
    shutdown(d);

    let (reopened, owner) = (open_clean(&dir, clk), Actor::owner());
    let tomb_args = one(MISSION_A, 1, "archived-node", "crates/a/src/re.rs");
    let tomb = call(&reopened, &owner, tomb_args).await.expect("tomb");
    assert!(tomb.is_error && tomb.payload["issue"]["code"] == "ISSUE_CODE_REVISION_CONFLICT");
    assert_eq!(counts(&reopened, MISSION_A), (1, 0, 1, 0, 1));

    let a1 = one(MISSION_B, 0, "cas-1", "crates/b/src/c1.rs");
    let a2 = one(MISSION_B, 0, "cas-2", "crates/b/src/c2.rs");
    let (r1, r2) = tokio::join!(call(&reopened, &owner, a1), call(&reopened, &owner, a2));
    let (o1, o2) = (r1.expect("cas1"), r2.expect("cas2"));
    let (ok, err) = match (o1.is_error, o2.is_error) {
        (false, true) => (o1, o2),
        (true, false) => (o2, o1),
        other => panic!("expected one success and one conflict, got {other:?}"),
    };
    assert_eq!(ok.payload["revision"], 1);
    assert!(
        err.payload["issue"]["code"] == "ISSUE_CODE_REVISION_CONFLICT"
            && err.payload["issue"]["current_revision"] == 1
    );
    shutdown(reopened);
}

fn lock_holder(d: &AkortDaemon, path: &str) -> Option<String> {
    d.read(|s| {
        s.get::<v1::FileLock>(&format!("{REPO}:{path}"))
            .map(|l| l.holder_lane_id.clone())
    })
}
fn grant_for(d: &AkortDaemon, path: &str) -> v1::Ref {
    d.read(|s| {
        s.get::<v1::FileLock>(&format!("{REPO}:{path}"))
            .and_then(|l| l.grant_ref.clone())
            .expect("grant_ref")
    })
}

#[tokio::test]
async fn r2_append_cannot_acquire_lock_ahead_of_deferred_predecessor() {
    let (_dir, _clk, d) = setup("dag-h-r2-deferred").await;
    let owner = Actor::owner();
    let (a, a2, sub, b) = (
        "crates/x/src/sub/a.rs",
        "crates/x/src/sub/a2.rs",
        "crates/x/src/sub/",
        "crates/x/src/sub/b.rs",
    );

    // Reverse-alphabetical IDs (`append_c` < `lane_b` < `seam_a*`) prove topological order drives locking and handoff.
    let commit1 = dag(
        MISSION_A,
        0,
        &rid(),
        false,
        json!([
            n("seam_a", "seam", &[a]),
            n("seam_a2", "seam", &[a2]),
            n("lane_b", "lane", &[sub])
        ]),
        json!([
            e("seam_a", "lane_b", "contract:c_a@>=1"),
            e("seam_a2", "lane_b", "contract:c_a2@>=1")
        ]),
        json!([
            c("c_a", "seam_a", 1),
            c("c_a2", "seam_a2", 1),
            c("c_b", "lane_b", 1)
        ]),
    );
    assert!(!call(&d, &owner, commit1).await.expect("commit1").is_error);
    assert_eq!(lock_holder(&d, a).as_deref(), Some("seam_a"));
    assert_eq!(lock_holder(&d, a2).as_deref(), Some("seam_a2"));
    assert_eq!(lock_holder(&d, sub), None);

    let commit2 = dag(
        MISSION_A,
        1,
        &rid(),
        false,
        json!([n("append_c", "lane", &[b])]),
        json!([e("lane_b", "append_c", "contract:c_b@>=1")]),
        json!([c("c_c", "append_c", 1)]),
    );
    assert!(!call(&d, &owner, commit2).await.expect("commit2").is_error);
    assert_eq!(lock_holder(&d, b), None);

    release_grant(&d, &owner, grant_for(&d, a)).await;
    assert_eq!((lock_holder(&d, sub), lock_holder(&d, b)), (None, None));

    release_grant(&d, &owner, grant_for(&d, a2)).await;
    assert_eq!(lock_holder(&d, sub).as_deref(), Some("lane_b"));
    assert_eq!(lock_holder(&d, b), None);

    release_grant(&d, &owner, grant_for(&d, sub)).await;
    assert_eq!(lock_holder(&d, sub), None);
    assert_eq!(lock_holder(&d, b).as_deref(), Some("append_c"));

    // Released paths on seam_a and lane_b must not falsely block later appends on sub/a.rs.
    let commit3 = dag(
        MISSION_A,
        2,
        &rid(),
        false,
        json!([n("append_d", "lane", &[a])]),
        json!([e("append_c", "append_d", "contract:c_c@>=1")]),
        json!([]),
    );
    assert!(!call(&d, &owner, commit3).await.expect("commit3").is_error);
    assert_eq!(lock_holder(&d, a).as_deref(), Some("append_d"));
    shutdown(d);
}

#[tokio::test]
async fn r2_p1_2_plan_add_edge_and_commit_dag_share_collision_safe_edge_keys() {
    let (_dir, _clk, d) = setup("dag-h-r2-edge-key").await;
    let owner = Actor::owner();
    let ns = json!([
        n("a", "lane", &["crates/x/src/a.rs"]),
        n("b", "lane", &["crates/x/src/b.rs"]),
        n("1:a", "lane", &["crates/x/src/one_a.rs"]),
    ]);
    let init = dag(
        MISSION_A,
        0,
        &rid(),
        false,
        ns,
        json!([e("a", "b", "contract:a_out@>=1")]),
        json!([c("a_out", "a", 1)]),
    );
    assert!(!call(&d, &owner, init).await.unwrap().is_error);
    let orig_id = d.read(|s| {
        s.tables
            .edges
            .values()
            .find(|x| x.prerequisite_id == "a" && x.dependent_id == "b")
            .and_then(|x| x.r#ref.as_ref())
            .unwrap()
            .id
            .clone()
    });
    let re = d.plan_add_edge("a", "b").await.unwrap();
    assert_eq!(
        (
            re.r#ref.as_ref().map(|r| r.id.as_str()),
            re.required_output.as_str()
        ),
        (Some(&*orig_id), "contract:a_out@>=1")
    );
    let pre = d
        .host(|tx| {
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", "f-ab", 1)),
                lane_id: "b".into(),
                severity: Some(v1::Severity::P1 as i32),
                state: Some(v1::FindingState::Open as i32),
                ..Default::default()
            });
            Ok(tx.make_ref("plan_nodes", "a", 1))
        })
        .await
        .unwrap()
        .unwrap();
    let t = v1::Target {
        environment_id: ENV.into(),
        mission_id: Some(MISSION_A.into()),
        node_id: Some("b".into()),
        entity_id: Some("f-ab".into()),
        ..Default::default()
    };
    let tr = v1::TriageFindingRequest {
        meta: meta(t, 1),
        disposition: Some(v1::TriageDisposition::BoundLane as i32),
        prerequisite: Some(pre),
        ..Default::default()
    };
    assert_accepted(&d.submit(&owner, tr).await.unwrap());
    d.read(|s| {
        assert_eq!(
            s.tables.edges.get(&orig_id).unwrap().required_output,
            "contract:a_out@>=1"
        );
        assert_eq!(
            validate_plan(s, MISSION_A).unwrap()["diagnostics"],
            json!([])
        );
    });
    assert!(
        !call(
            &d,
            &owner,
            nodes_only(
                MISSION_A,
                1,
                false,
                json!([n("ok", "lane", &["crates/x/src/c.rs"])])
            )
        )
        .await
        .unwrap()
        .is_error
    );
    d.plan_add_edge("1:a", "b").await.unwrap();
    d.read(|s| {
        let p: BTreeSet<_> = s
            .tables
            .edges
            .values()
            .map(|x| (x.prerequisite_id.as_str(), x.dependent_id.as_str()))
            .collect();
        assert_eq!(
            (s.tables.edges.len(), p),
            (2, BTreeSet::from([("a", "b"), ("1:a", "b")]))
        );
        assert_eq!(
            s.tables.edges.get(&orig_id).unwrap().required_output,
            "contract:a_out@>=1"
        );
    });
    shutdown(d);
}

#[tokio::test]
async fn r2_p1_4_directory_release_marks_covered_planned_files_and_hands_off() {
    let (_dir, _clk, d) = setup("dag-h-r2-dir-cover").await;
    let owner = Actor::owner();
    let (sub, file) = ("crates/x/src/sub/", "crates/x/src/sub/file.rs");
    let ns = json!([
        n("seam", "seam", &[sub, file]),
        n("lane_dep", "lane", &[file])
    ]);
    let init = dag(
        MISSION_A,
        0,
        &rid(),
        false,
        ns,
        json!([e("seam", "lane_dep", "contract:seam_sub@>=1")]),
        json!([c("seam_sub", "seam", 1)]),
    );
    assert!(!call(&d, &owner, init).await.expect("init").is_error);
    assert_eq!(lock_holder(&d, sub).as_deref(), Some("seam"));
    assert_eq!(lock_holder(&d, file), None);
    release_grant(&d, &owner, grant_for(&d, sub)).await;
    assert_eq!(
        d.read(|s| s.tables.file_locks.lock_keys_for_holder("seam").count()),
        0
    );
    assert_eq!(lock_holder(&d, sub), None);
    assert_eq!(lock_holder(&d, file).as_deref(), Some("lane_dep"));
    shutdown(d);
}

#[tokio::test]
async fn r2_p1_4_pr_landing_cleanup_hands_off_planned_locks_to_dependent() {
    let (_dir, _clk, d) = setup("dag-h-r2-pr-land").await;
    let owner = Actor::owner();
    let (sub, file) = ("crates/x/src/sub/", "crates/x/src/sub/land.rs");
    let ns = json!([
        n("seam_pr", "seam", &[sub, file]),
        n("lane_next", "lane", &[file])
    ]);
    let init = dag(
        MISSION_A,
        0,
        &rid(),
        false,
        ns,
        json!([e("seam_pr", "lane_next", "contract:seam_land@>=1")]),
        json!([c("seam_land", "seam_pr", 1)]),
    );
    assert!(!call(&d, &owner, init).await.expect("init").is_error);
    let head = "deadbeef1234";
    let key = format!("land:{REPO}:7:{head}");
    d.host(move |tx| {
        tx.put(v1::PullRequest {
            r#ref: Some(tx.make_ref("prs", "pr-seam-7", 1)),
            repo_id: REPO.into(),
            number: 7,
            lane_id: "seam_pr".into(),
            head_sha: head.into(),
            queue_state: Some(v1::MergeQueueState::Merged as i32),
            ..Default::default()
        });
        let kinds = [
            v1::LandingStageKind::Verify,
            v1::LandingStageKind::Merge,
            v1::LandingStageKind::Cleanup,
        ];
        for (ord, kind) in kinds.into_iter().enumerate() {
            let sid = format!("{key}:{ord}");
            tx.put(v1::LandingStage {
                r#ref: Some(tx.make_ref("landing_stages", &sid, 1)),
                lane_id: "seam_pr".into(),
                repo_id: REPO.into(),
                kind: Some(kind as i32),
                state: Some(v1::LandingStageState::Pending as i32),
                head_sha: head.into(),
                receipt_ref: None,
            });
        }
        tx.enqueue(
            key,
            OUTBOX_KIND_LAND_LANE,
            ("plan_nodes", "seam_pr"),
            head.as_bytes().to_vec(),
        );
        Ok(())
    })
    .await
    .expect("host")
    .expect("seed landing");
    let vault = MemoryVault::new();
    vault
        .put(
            &token_key(GITHUB),
            vault_record("env:GH_TOKEN", "tok-test").as_bytes(),
        )
        .await
        .expect("vault put");
    let report = drain_forge_outbox(&d, &GithubClient::new(), vault.as_ref())
        .await
        .expect("drain");
    assert_eq!(report.completed, 1);
    assert!(d.read(|s| s.internal.nodes.get("seam_pr").is_some_and(|m| m.done)));
    assert_eq!(
        d.read(|s| s.tables.file_locks.lock_keys_for_holder("seam_pr").count()),
        0
    );
    assert_eq!(lock_holder(&d, sub), None);
    assert_eq!(lock_holder(&d, file).as_deref(), Some("lane_next"));
    shutdown(d);
}
