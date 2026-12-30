#![allow(unused_imports)]

use akort_daemon_authz::mcp::catalog::McpTool;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::state::NodeMeta;
use akort_daemon_mcp::mcp::catalog::compute_next_step;
use akort_daemon_plan_engine::plan_engine::node_launchable;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1::{self, IssueCode};

use crate::common::*;

const REPO: &str = "atlas-app";

async fn add_lane(daemon: &AkortDaemon, id: &str) {
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            REPO,
            v1::PlanNode {
                id: id.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                requires_pr: Some(false),
                owner: ids::AGENT_CLIENT.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add node");
}

async fn grant(
    daemon: &AkortDaemon,
    lane: &str,
    repo: &str,
    version: u64,
    paths: &[&str],
    batch_ref: Option<v1::Ref>,
) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::GrantFilesRequest {
                meta: meta(node(lane), 0),
                repo_id: repo.into(),
                ownership_version: version,
                paths: paths.iter().map(|p| (*p).to_owned()).collect(),
                batch_ref,
            },
        )
        .await
        .expect("grant submit")
}

async fn stage(
    daemon: &AkortDaemon,
    lane: &str,
    purpose: v1::StagePurpose,
    body: Vec<u8>,
) -> v1::Ref {
    let receipt = daemon
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(node(lane), 0),
                batch_id: rid(),
                purpose: Some(purpose as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(&body),
                chunk: body,
                final_chunk: true,
            },
        )
        .await
        .expect("stage submit");
    assert_accepted(&receipt);
    receipt.result.expect("sealed batch ref")
}

fn ownership(daemon: &AkortDaemon, lane: &str) -> (u64, u64) {
    daemon.read(|s| {
        let node = s.get::<v1::PlanNode>(lane).expect("node");
        let meta_version = s.internal.nodes[lane].ownership_version;
        assert_eq!(
            node.ownership_version, meta_version,
            "PlanNode and NodeMeta stay in lock-step"
        );
        (meta_version, node.evidence_revision)
    })
}

#[tokio::test]
async fn grant_ownership_version_is_a_cas_and_every_scope_change_bumps_it() {
    let dir = TestDir::new("grant-cas");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "cas-a").await;
    assert_eq!(ownership(&daemon, "cas-a"), (0, 0));

    let stale = grant(&daemon, "cas-a", REPO, 1, &["src/a.rs"], None).await;
    assert_rejected(&stale, IssueCode::RevisionConflict);
    assert_eq!(
        stale.issue.as_ref().and_then(|i| i.current_revision),
        Some(0)
    );
    assert_eq!(ownership(&daemon, "cas-a"), (0, 0));

    let first = grant(&daemon, "cas-a", REPO, 0, &["src/a.rs"], None).await;
    assert_accepted(&first);
    assert_eq!(ownership(&daemon, "cas-a"), (1, 1));
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::FileLock>("atlas-app:src/a.rs")
            .map(|l| l.ownership_version)),
        Some(1)
    );

    assert_rejected(
        &grant(&daemon, "cas-a", REPO, 0, &["src/b.rs"], None).await,
        IssueCode::RevisionConflict,
    );
    assert_accepted(&grant(&daemon, "cas-a", REPO, 1, &["src/b.rs"], None).await);
    assert_eq!(ownership(&daemon, "cas-a"), (2, 2));

    // Re-granting only held paths changes no scope.
    assert_accepted(&grant(&daemon, "cas-a", REPO, 2, &["src/b.rs"], None).await);
    assert_eq!(ownership(&daemon, "cas-a"), (2, 2));

    let released = daemon
        .submit(
            &owner(),
            v1::ReleaseFilesRequest {
                meta: meta(node("cas-a"), 0),
                grant_ref: first.result.clone(),
                repo_id: String::new(),
                ownership_version: 0,
            },
        )
        .await
        .expect("release");
    assert_accepted(&released);
    assert_eq!(ownership(&daemon, "cas-a"), (3, 3));
}

#[tokio::test]
async fn grant_rejects_repo_mismatch_and_paths_with_batch_ref() {
    let dir = TestDir::new("grant-shape");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "shape-a").await;

    assert_rejected(
        &grant(&daemon, "shape-a", "other-repo", 0, &["src/a.rs"], None).await,
        IssueCode::InvalidArgument,
    );
    let held = |daemon: &AkortDaemon| {
        daemon.read(|s| {
            s.rows::<v1::FileLock>()
                .values()
                .filter(|l| l.holder_lane_id == "shape-a")
                .count()
        })
    };
    assert_eq!(held(&daemon), 0);

    let batch = stage(
        &daemon,
        "shape-a",
        v1::StagePurpose::FileGrantPaths,
        b"src/a.rs\n".to_vec(),
    )
    .await;
    assert_rejected(
        &grant(&daemon, "shape-a", REPO, 0, &["src/b.rs"], Some(batch)).await,
        IssueCode::InvalidArgument,
    );
    assert_eq!(held(&daemon), 0);
    assert_eq!(ownership(&daemon, "shape-a"), (0, 0));
}

#[tokio::test]
async fn grant_accepts_a_sealed_file_grant_paths_batch_and_bounds_it() {
    let dir = TestDir::new("grant-batch");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "batch-a").await;

    let batch = stage(
        &daemon,
        "batch-a",
        v1::StagePurpose::FileGrantPaths,
        b"./src//x.rs\nsrc/y.rs\n\n".to_vec(),
    )
    .await;
    let granted = grant(&daemon, "batch-a", REPO, 0, &[], Some(batch)).await;
    assert_accepted(&granted);
    for path in ["src/x.rs", "src/y.rs"] {
        assert_eq!(
            daemon.read(|s| s
                .get::<v1::FileLock>(&format!("atlas-app:{path}"))
                .map(|l| l.holder_lane_id.clone())),
            Some("batch-a".to_owned())
        );
    }
    assert_eq!(ownership(&daemon, "batch-a"), (1, 1));

    let wrong_purpose = stage(
        &daemon,
        "batch-a",
        v1::StagePurpose::MessageBody,
        b"src/z.rs\n".to_vec(),
    )
    .await;
    assert_rejected(
        &grant(&daemon, "batch-a", REPO, 1, &[], Some(wrong_purpose)).await,
        IssueCode::InvalidArgument,
    );

    let too_many: String = (0..4097).map(|i| format!("src/f{i}.rs\n")).collect();
    let oversize = stage(
        &daemon,
        "batch-a",
        v1::StagePurpose::FileGrantPaths,
        too_many.into_bytes(),
    )
    .await;
    assert_rejected(
        &grant(&daemon, "batch-a", REPO, 1, &[], Some(oversize)).await,
        IssueCode::InvalidArgument,
    );

    let at_cap: String = (0..4096).map(|i| format!("src/g{i}.rs\n")).collect();
    let capped = stage(
        &daemon,
        "batch-a",
        v1::StagePurpose::FileGrantPaths,
        at_cap.into_bytes(),
    )
    .await;
    assert_accepted(&grant(&daemon, "batch-a", REPO, 1, &[], Some(capped)).await);
    assert_eq!(
        daemon.read(|s| s
            .rows::<v1::FileLock>()
            .values()
            .filter(|l| l.holder_lane_id == "batch-a")
            .count()),
        4098
    );
}

#[tokio::test]
async fn grant_conflict_is_all_or_none_and_gate_blocked() {
    let dir = TestDir::new("grant-conflict");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "conf-a").await;
    add_lane(&daemon, "conf-b").await;
    assert_accepted(&grant(&daemon, "conf-a", REPO, 0, &["src/held.rs"], None).await);
    let rejected = grant(
        &daemon,
        "conf-b",
        REPO,
        0,
        &["src/free.rs", "src/held.rs"],
        None,
    )
    .await;
    assert_rejected(&rejected, IssueCode::GateBlocked);
    assert!(daemon.read(|s| s.get::<v1::FileLock>("atlas-app:src/free.rs").is_none()));
    assert_eq!(ownership(&daemon, "conf-b"), (0, 0));
}

async fn publish(
    daemon: &AkortDaemon,
    lane: &str,
    name: &str,
    expected_version: u64,
) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::PublishContractRequest {
                meta: meta(node(lane), 0),
                signature_ref: Some(v1::Ref {
                    kind: "artifacts".into(),
                    id: "sig".into(),
                    ..Default::default()
                }),
                name: name.into(),
                expected_version,
            },
        )
        .await
        .expect("publish submit")
}

fn contract_version(daemon: &AkortDaemon, name: &str) -> Option<u64> {
    daemon.read(|s| {
        s.get::<v1::Contract>(&format!("{}:{name}", ids::MISSION_LIVE))
            .map(|c| c.version)
    })
}

#[tokio::test]
async fn publish_contract_is_cas_checked_and_monotonic_per_mission_and_name() {
    let dir = TestDir::new("contract-cas");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "pub-a").await;

    let stale = publish(&daemon, "pub-a", "EtaApi", 3).await;
    assert_rejected(&stale, IssueCode::RevisionConflict);
    assert_eq!(contract_version(&daemon, "EtaApi"), None);

    let first = publish(&daemon, "pub-a", "EtaApi", 0).await;
    assert_accepted(&first);
    assert_eq!(contract_version(&daemon, "EtaApi"), Some(1));
    assert_eq!(first.result.as_ref().map(|r| r.revision), Some(1));

    // Replaying the same expected version loses the CAS.
    let replay = publish(&daemon, "pub-a", "EtaApi", 0).await;
    assert_rejected(&replay, IssueCode::RevisionConflict);
    assert_eq!(
        replay.issue.as_ref().and_then(|i| i.current_revision),
        Some(1)
    );
    assert_eq!(contract_version(&daemon, "EtaApi"), Some(1));

    assert_accepted(&publish(&daemon, "pub-a", "EtaApi", 1).await);
    assert_eq!(contract_version(&daemon, "EtaApi"), Some(2));

    // Names version independently; malformed names are rejected.
    assert_accepted(&publish(&daemon, "pub-a", "MapApi", 0).await);
    assert_eq!(contract_version(&daemon, "MapApi"), Some(1));
    assert_rejected(
        &publish(&daemon, "pub-a", "bad@name", 0).await,
        IssueCode::InvalidArgument,
    );
}

async fn require_contract(daemon: &AkortDaemon, prerequisite: &str, dependent: &str, output: &str) {
    let (from, to, output) = (
        prerequisite.to_owned(),
        dependent.to_owned(),
        output.to_owned(),
    );
    daemon
        .host(move |tx| {
            tx.put(v1::Edge {
                r#ref: Some(tx.make_ref("edges", &format!("edge-{from}-{to}"), 1)),
                prerequisite_id: from,
                dependent_id: to,
                required_output: output,
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("put edge");
}

async fn run_ready_launched(daemon: &AkortDaemon, lane: &str) -> u64 {
    let receipt = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: lane.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run ready");
    assert_accepted(&receipt);
    receipt.revision
}

async fn mark_done(daemon: &AkortDaemon, lane: &str) {
    let done = daemon
        .submit(
            &owner(),
            v1::MarkDoneRequest {
                meta: meta(node(lane), node_revision(daemon, lane)),
                attestation: None,
            },
        )
        .await
        .expect("mark done");
    assert_accepted(&done);
}

fn launchable(daemon: &AkortDaemon, lane: &str) -> bool {
    daemon.read(|s| {
        let node = s.get::<v1::PlanNode>(lane).expect("lane").clone();
        node_launchable(s, ids::MISSION_LIVE, &node)
    })
}

#[tokio::test]
async fn unmet_contract_output_blocks_run_ready_until_published() {
    let dir = TestDir::new("contract-run-ready");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "prov").await;
    add_lane(&daemon, "cons").await;
    require_contract(&daemon, "prov", "cons", "contract:EtaApi@>=2").await;
    mark_done(&daemon, "prov").await;

    assert!(!launchable(&daemon, "cons"));
    assert_eq!(run_ready_launched(&daemon, "cons").await, 0);

    assert_accepted(&publish(&daemon, "prov", "EtaApi", 0).await);
    assert!(!launchable(&daemon, "cons"), "v1 < required v2");
    assert_eq!(run_ready_launched(&daemon, "cons").await, 0);

    assert_accepted(&publish(&daemon, "prov", "EtaApi", 1).await);
    assert!(launchable(&daemon, "cons"));
    assert_eq!(run_ready_launched(&daemon, "cons").await, 1);
}

const LEAD: &str = "agent-gc-lead";
const WORKER: &str = "agent-gc-worker";

async fn next_step_hint(daemon: &AkortDaemon) -> String {
    let actor = Actor::agent("tok-gc-lead", LEAD, "lead", ids::MISSION_LIVE, 1, 1);
    compute_next_step(
        daemon,
        &actor,
        McpTool::StageUpdate,
        Ok(&serde_json::json!({})),
    )
    .await
    .expect("next step")
    .hint
}

#[tokio::test]
async fn unmet_contract_output_hides_the_lane_from_next_step_ready_list_until_published() {
    let dir = TestDir::new("contract-next-step");
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock());
    daemon
        .host(|tx| {
            for (id, parent, role, state) in [
                (
                    LEAD,
                    ids::AGENT_COORDINATOR,
                    "lead",
                    v1::AgentState::Running,
                ),
                (WORKER, LEAD, "implementer", v1::AgentState::Queued),
            ] {
                let agent = v1::Agent {
                    r#ref: Some(tx.make_ref("agents", id, 1)),
                    parent_id: Some(parent.into()),
                    thread_id: format!("thread-{id}"),
                    role_key: role.into(),
                    state: Some(state as i32),
                    ..Default::default()
                };
                tx.internal()
                    .agents
                    .entry(id.into())
                    .or_default()
                    .mission_id = ids::MISSION_LIVE.into();
                tx.put(agent);
            }
            for (id, done) in [("prov", true), ("cons", false)] {
                tx.internal().nodes.insert(
                    id.into(),
                    NodeMeta {
                        mission_id: ids::MISSION_LIVE.into(),
                        done,
                        ..Default::default()
                    },
                );
                tx.put(v1::PlanNode {
                    id: id.into(),
                    revision: 1,
                    owner: WORKER.into(),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
    require_contract(&daemon, "prov", "cons", "contract:EtaApi@>=1").await;

    assert!(!launchable(&daemon, "cons"));
    let hint = next_step_hint(&daemon).await;
    assert!(!hint.contains("ready plan_node_ids"), "{hint}");

    assert_accepted(&publish(&daemon, "prov", "EtaApi", 0).await);
    assert!(launchable(&daemon, "cons"));
    let hint = next_step_hint(&daemon).await;
    assert!(hint.contains("ready plan_node_ids: cons"), "{hint}");
}

fn structural(daemon: &AkortDaemon, lane: &str) -> u64 {
    daemon.read(|s| {
        s.get::<v1::PlanNode>(lane)
            .expect("node")
            .structural_revision
    })
}

async fn edit(daemon: &AkortDaemon, lane: &str, kind: &str, id: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::EditNodeRequest {
                meta: meta(node(lane), node_revision(daemon, lane)),
                patch_ref: Some(v1::Ref {
                    kind: kind.into(),
                    id: id.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("edit submit")
}

async fn stage_chunked(
    daemon: &AkortDaemon,
    actor: &Actor,
    lane: &str,
    purpose: v1::StagePurpose,
    body: &[u8],
) -> v1::Ref {
    let digest = akort_daemon_kernel::staging::digest(body);
    let batch = rid();
    let chunks: Vec<&[u8]> = body
        .chunks(akort_daemon_kernel::staging::MAX_CHUNK)
        .collect();
    let mut sealed = None;
    for (ordinal, chunk) in chunks.iter().enumerate() {
        let receipt = daemon
            .submit(
                actor,
                v1::StageBatchRequest {
                    meta: meta(node(lane), 0),
                    batch_id: batch.clone(),
                    purpose: Some(purpose as i32),
                    ordinal: ordinal as u64,
                    digest: digest.clone(),
                    chunk: chunk.to_vec(),
                    final_chunk: ordinal + 1 == chunks.len(),
                },
            )
            .await
            .expect("stage chunk");
        assert_accepted(&receipt);
        sealed = receipt.result;
    }
    sealed.expect("sealed batch ref")
}

#[tokio::test]
async fn stale_ownership_cas_wins_over_a_conflicting_path() {
    let dir = TestDir::new("grant-cas-vs-conflict");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "both-a").await;
    add_lane(&daemon, "both-b").await;
    assert_accepted(&grant(&daemon, "both-a", REPO, 0, &["src/held.rs"], None).await);
    let rejected = grant(&daemon, "both-b", REPO, 9, &["src/held.rs"], None).await;
    assert_rejected(&rejected, IssueCode::RevisionConflict);
}

#[tokio::test]
async fn grant_rejects_an_unbound_repo() {
    let dir = TestDir::new("grant-unbound-repo");
    let daemon = open_seeded(&dir, clock());
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "",
            v1::PlanNode {
                id: "unbound".into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                ..Default::default()
            },
        )
        .await
        .expect("add unbound node");
    assert_rejected(
        &grant(&daemon, "unbound", REPO, 0, &["src/a.rs"], None).await,
        IssueCode::InvalidArgument,
    );
    assert_rejected(
        &grant(&daemon, "unbound", "", 0, &["src/a.rs"], None).await,
        IssueCode::InvalidArgument,
    );
    assert!(daemon.read(|s| s.get::<v1::FileLock>("atlas-app:src/a.rs").is_none()));
}

#[tokio::test]
async fn grant_batch_over_the_byte_limit_or_bound_to_another_principal_is_rejected() {
    let dir = TestDir::new("grant-batch-binding");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "bind-a").await;

    let oversize = vec![b'a'; (4 << 20) + 1];
    let too_big = stage_chunked(
        &daemon,
        &owner(),
        "bind-a",
        v1::StagePurpose::FileGrantPaths,
        &oversize,
    )
    .await;
    assert_rejected(
        &grant(&daemon, "bind-a", REPO, 0, &[], Some(too_big)).await,
        IssueCode::InvalidArgument,
    );

    let principal_b = Actor::new("principal-b", owner().device);
    let foreign = stage_chunked(
        &daemon,
        &principal_b,
        "bind-a",
        v1::StagePurpose::FileGrantPaths,
        b"src/a.rs\n",
    )
    .await;
    assert_rejected(
        &grant(&daemon, "bind-a", REPO, 0, &[], Some(foreign)).await,
        IssueCode::PermissionDenied,
    );

    let other_target = stage_chunked(
        &daemon,
        &owner(),
        "bind-b",
        v1::StagePurpose::FileGrantPaths,
        b"src/a.rs\n",
    )
    .await;
    assert_rejected(
        &grant(&daemon, "bind-a", REPO, 0, &[], Some(other_target)).await,
        IssueCode::PermissionDenied,
    );
    assert_eq!(ownership(&daemon, "bind-a"), (0, 0));
}

#[tokio::test]
async fn malformed_contract_requirements_block_and_gte_zero_still_needs_a_published_row() {
    let dir = TestDir::new("contract-malformed");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "prov").await;
    mark_done(&daemon, "prov").await;
    let cases = [
        "contract:@>=0",
        "contract:",
        "contract:@>=1",
        "contract:Eta@>=x",
        "contract:bad name@>=1",
        "contract:Eta@>=",
    ];
    for (index, output) in cases.iter().enumerate() {
        let lane = format!("cons-{index}");
        add_lane(&daemon, &lane).await;
        require_contract(&daemon, "prov", &lane, output).await;
        assert!(!launchable(&daemon, &lane), "{output} must block");
        let blockers = daemon.read(|s| {
            akort_daemon_plan_engine::plan_engine::contracts::required_outputs_blockers(
                s, "env", &lane,
            )
        });
        assert_eq!(blockers.len(), 1, "{output}");
        assert_eq!(blockers[0].reason_code, "contract_requirement_invalid");
    }

    add_lane(&daemon, "cons-zero").await;
    require_contract(&daemon, "prov", "cons-zero", "contract:EtaApi@>=0").await;
    assert!(!launchable(&daemon, "cons-zero"), "no published row yet");
    assert_accepted(&publish(&daemon, "prov", "EtaApi", 0).await);
    assert!(launchable(&daemon, "cons-zero"));
}

#[tokio::test]
async fn structural_revision_moves_with_scope_and_structure_changes_only() {
    let dir = TestDir::new("structural-revision");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "str-a").await;
    assert_eq!(structural(&daemon, "str-a"), 0);

    let first = grant(&daemon, "str-a", REPO, 0, &["src/a.rs"], None).await;
    assert_accepted(&first);
    assert_eq!(structural(&daemon, "str-a"), 1);

    assert_accepted(&grant(&daemon, "str-a", REPO, 1, &["src/a.rs"], None).await);
    assert_eq!(structural(&daemon, "str-a"), 1, "no-op re-grant");

    let released = daemon
        .submit(
            &owner(),
            v1::ReleaseFilesRequest {
                meta: meta(node("str-a"), 0),
                grant_ref: first.result.clone(),
                repo_id: String::new(),
                ownership_version: 0,
            },
        )
        .await
        .expect("release");
    assert_accepted(&released);
    assert_eq!(structural(&daemon, "str-a"), 2);

    assert_accepted(&edit(&daemon, "str-a", "owner", ids::AGENT_EVENTS).await);
    assert_eq!(structural(&daemon, "str-a"), 3);
    assert_accepted(&edit(&daemon, "str-a", "owner", ids::AGENT_EVENTS).await);
    assert_eq!(
        structural(&daemon, "str-a"),
        3,
        "same owner changes nothing"
    );
    assert_accepted(&edit(&daemon, "str-a", "exclusive_resource", "ios-01").await);
    assert_eq!(structural(&daemon, "str-a"), 4);
    assert_accepted(&edit(&daemon, "str-a", "worktree", "wt-str-a").await);
    assert_eq!(structural(&daemon, "str-a"), 5);
    assert_accepted(&edit(&daemon, "str-a", "review_round_override", "extra round").await);
    assert_eq!(
        structural(&daemon, "str-a"),
        5,
        "review override is not structure"
    );

    for lane in ["edge-p", "edge-q", "edge-r"] {
        add_lane(&daemon, lane).await;
    }
    daemon
        .plan_add_edge("edge-p", "edge-q")
        .await
        .expect("edge p-q");
    assert_eq!(
        ["edge-p", "edge-q", "edge-r"].map(|lane| structural(&daemon, lane)),
        [1, 1, 0],
        "an added edge bumps both endpoints"
    );
    daemon
        .plan_add_edge("edge-q", "edge-r")
        .await
        .expect("edge q-r");
    assert_eq!(
        ["edge-p", "edge-q", "edge-r"].map(|lane| structural(&daemon, lane)),
        [1, 2, 1]
    );
    assert!(daemon.plan_add_edge("edge-r", "edge-p").await.is_err());
    assert_eq!(
        ["edge-p", "edge-q", "edge-r"].map(|lane| structural(&daemon, lane)),
        [1, 2, 1],
        "a rejected edge changes nothing"
    );

    mark_done(&daemon, "edge-p").await;
    mark_done(&daemon, "edge-q").await;
    let folded = daemon
        .submit(
            &owner(),
            v1::CompactPlanRequest {
                meta: meta(entity("ms-edge"), 0),
                milestone_id: "ms-edge".into(),
                selection: vec![v1::NodeRevisionPrecondition {
                    node_id: "edge-q".into(),
                    expected_revision: node_revision(&daemon, "edge-q"),
                }],
                selection_ref: None,
            },
        )
        .await
        .expect("compact");
    assert_accepted(&folded);
    assert_eq!(
        (structural(&daemon, "edge-p"), structural(&daemon, "edge-r")),
        (2, 2),
        "edges rewired to the milestone bump the surviving endpoints"
    );
}

#[tokio::test]
async fn grant_conflicts_use_segment_prefix_overlap_in_both_directions() {
    let dir = TestDir::new("grant-prefix");
    let daemon = open_seeded(&dir, clock());
    for lane in ["pre-a", "pre-b"] {
        add_lane(&daemon, lane).await;
    }

    // Directory lock first, then a file beneath it.
    assert_accepted(&grant(&daemon, "pre-a", REPO, 0, &["src/a/"], None).await);
    assert!(daemon.read(|s| s.get::<v1::FileLock>("atlas-app:src/a/").is_some()));
    assert_rejected(
        &grant(&daemon, "pre-b", REPO, 0, &["src/a/b.rs"], None).await,
        IssueCode::GateBlocked,
    );
    assert_rejected(
        &grant(
            &daemon,
            "pre-b",
            REPO,
            0,
            &["src/a/deep/er/c.rs", "src/free.rs"],
            None,
        )
        .await,
        IssueCode::GateBlocked,
    );
    assert!(daemon.read(|s| s.get::<v1::FileLock>("atlas-app:src/free.rs").is_none()));

    // File lock first, then its directory or an ancestor.
    assert_accepted(&grant(&daemon, "pre-a", REPO, 1, &["src/c/d.rs"], None).await);
    assert_rejected(
        &grant(&daemon, "pre-b", REPO, 0, &["src/c/"], None).await,
        IssueCode::GateBlocked,
    );
    assert_rejected(
        &grant(&daemon, "pre-b", REPO, 0, &["src"], None).await,
        IssueCode::GateBlocked,
    );

    // Segment boundaries: siblings sharing a name prefix do not overlap.
    assert_accepted(
        &grant(
            &daemon,
            "pre-b",
            REPO,
            0,
            &["src/ab.rs", "src/cd/e.rs"],
            None,
        )
        .await,
    );
    // The holder itself may nest inside its own directory lock.
    assert_accepted(&grant(&daemon, "pre-a", REPO, 2, &["src/a/b.rs"], None).await);
}

#[tokio::test]
async fn grant_overlap_check_stays_fast_for_a_full_batch_against_many_locks() {
    let dir = TestDir::new("grant-prefix-scale");
    let daemon = open_seeded(&dir, clock());
    for lane in ["big-a", "big-b"] {
        add_lane(&daemon, lane).await;
    }
    let owned: String = (0..4096)
        .map(|i| format!("pkg{}/m{}/f.rs\n", i % 64, i))
        .collect();
    let owned = stage(
        &daemon,
        "big-a",
        v1::StagePurpose::FileGrantPaths,
        owned.into_bytes(),
    )
    .await;
    assert_accepted(&grant(&daemon, "big-a", REPO, 0, &[], Some(owned)).await);

    let disjoint: String = (0..4096)
        .map(|i| format!("lib{}/m{}/g.rs\n", i % 64, i))
        .collect();
    let disjoint = stage(
        &daemon,
        "big-b",
        v1::StagePurpose::FileGrantPaths,
        disjoint.into_bytes(),
    )
    .await;
    let started = std::time::Instant::now();
    assert_accepted(&grant(&daemon, "big-b", REPO, 0, &[], Some(disjoint)).await);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "4096 paths against ~4100 locks took {:?}",
        started.elapsed()
    );

    let clashing: String = (0..4096)
        .map(|i| format!("pkg{}/m{}/f.rs/x{}\n", i % 64, i, i))
        .collect();
    let clashing = stage(
        &daemon,
        "big-b",
        v1::StagePurpose::FileGrantPaths,
        clashing.into_bytes(),
    )
    .await;
    let started = std::time::Instant::now();
    let rejected = grant(&daemon, "big-b", REPO, 1, &[], Some(clashing)).await;
    assert_rejected(&rejected, IssueCode::GateBlocked);
    assert_eq!(blocker_count(&rejected), 4096);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn grant_paths_over_64_segments_or_4096_bytes_are_rejected_inline_and_batched() {
    let dir = TestDir::new("grant-path-bounds");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "bound-a").await;
    let deep = |segments: usize| vec!["d"; segments].join("/");
    let long = |bytes: usize| "x".repeat(bytes);
    let locks = |daemon: &AkortDaemon| daemon.read(|s| s.rows::<v1::FileLock>().len());
    let before = locks(&daemon);

    for over in [deep(65), long(4097)] {
        assert_rejected(
            &grant(&daemon, "bound-a", REPO, 0, &[over.as_str(), "ok.rs"], None).await,
            IssueCode::InvalidArgument,
        );
        let batch = stage(
            &daemon,
            "bound-a",
            v1::StagePurpose::FileGrantPaths,
            format!("ok.rs\n{over}\n").into_bytes(),
        )
        .await;
        assert_rejected(
            &grant(&daemon, "bound-a", REPO, 0, &[], Some(batch)).await,
            IssueCode::InvalidArgument,
        );
    }
    assert_eq!(locks(&daemon), before, "a rejected bound writes no lock");
    assert_eq!(ownership(&daemon, "bound-a"), (0, 0));

    let (at_depth, at_length) = (deep(64), long(4096));
    assert_accepted(
        &grant(
            &daemon,
            "bound-a",
            REPO,
            0,
            &[at_depth.as_str(), at_length.as_str()],
            None,
        )
        .await,
    );
}
