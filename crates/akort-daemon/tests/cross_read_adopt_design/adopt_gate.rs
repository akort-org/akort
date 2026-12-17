// SPDX-License-Identifier: AGPL-3.0-only
#![allow(unused_imports)]

use super::common::*;

use akort_daemon::design::gate::{self, DesignSource};
use akort_daemon::error::Rejection;
use akort_daemon::fixture::ids;
use akort_daemon::plan_engine::{self, AdoptEvidence, AdoptRequest, Adoption};
use akort_daemon::v1::{self, IssueCode};
use akort_daemon::{Actor, ActorKind, AkortDaemon};

const REPO: &str = "atlas-app";
const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const DIGEST_V2: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const OTHER_DIGEST: &str = "1111111111111111111111111111111111111111111111111111111111111111";

fn sha() -> String {
    "a".repeat(40)
}

fn evidence(dirty: &[&str]) -> AdoptEvidence {
    AdoptEvidence {
        head_sha: sha(),
        dirty_paths: dirty.iter().map(|p| (*p).to_owned()).collect(),
    }
}

fn agent(agent_id: &str, role_key: &str) -> Actor {
    Actor {
        principal: agent_id.into(),
        device: String::new(),
        kind: ActorKind::Agent {
            token_id: format!("tok-{agent_id}"),
            agent_id: agent_id.into(),
            role_key: role_key.into(),
            mission_id: ids::MISSION_LIVE.into(),
            owner_epoch: 0,
            pin_generation: 0,
        },
    }
}

/// An active agent caller with a real token row and pin, so writer admission passes.
async fn agent_actor(daemon: &AkortDaemon, token: &str, agent: &str, role: &str) -> Actor {
    let mission = daemon
        .read(|s| s.internal.agents.get(agent).map(|m| m.mission_id.clone()))
        .expect("seeded agent");
    let pin_agent = agent.to_owned();
    let pin_generation = daemon
        .host(move |tx| {
            if let Some(pin) = tx.get::<v1::Pin>(&pin_agent) {
                return Ok(pin.generation);
            }
            let generation = akort_daemon::mcp::auth::next_pin_generation(tx, &pin_agent, 1)?;
            let pin_ref = tx.make_ref("pins", &pin_agent, generation);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: pin_agent.clone(),
                generation,
                ..Default::default()
            });
            if let Some(mut row) = tx.get::<v1::Agent>(&pin_agent).cloned() {
                row.pin_ref = Some(pin_ref);
                tx.put(row);
            }
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("pin");
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(&mission)
            .map_or(1, |m| m.owner_epoch)
    });
    let bearer = format!("akort-agent:{token}:a1b2c3d4e5f60718293a4b5c6d7e8f90");
    let digest = akort_daemon::authz::token_digest_hex(&bearer);
    let (token_id, agent_id, role_key, mission_id) = (
        token.to_owned(),
        agent.to_owned(),
        role.to_owned(),
        mission.clone(),
    );
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                    rusqlite::params![
                        token_id,
                        agent_id,
                        role_key,
                        mission_id,
                        owner_epoch as i64,
                        pin_generation as i64,
                        digest
                    ],
                )
                .expect("token row");
            Ok(())
        })
        .await
        .expect("host")
        .expect("token");
    Actor::agent(token, agent, role, mission, owner_epoch, pin_generation)
}

async fn add_node(daemon: &AkortDaemon, id: &str, kind: v1::PlanNodeKind) {
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            REPO,
            v1::PlanNode {
                id: id.into(),
                kind: Some(kind as i32),
                requires_pr: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("add node");
}

async fn try_grant(daemon: &AkortDaemon, id: &str, paths: &[&str]) -> v1::Receipt {
    let version = daemon.read(|s| {
        s.get::<v1::PlanNode>(id)
            .map(|n| n.ownership_version)
            .expect("node")
    });
    daemon
        .submit(
            &owner(),
            v1::GrantFilesRequest {
                meta: meta(node(id), node_revision(daemon, id)),
                repo_id: REPO.into(),
                ownership_version: version,
                paths: paths.iter().map(|p| (*p).to_owned()).collect(),
                batch_ref: None,
            },
        )
        .await
        .expect("grant")
}

async fn grant(daemon: &AkortDaemon, id: &str, paths: &[&str]) {
    assert_accepted(&try_grant(daemon, id, paths).await);
}

async fn ui_lane(daemon: &AkortDaemon, id: &str) {
    add_node(daemon, id, v1::PlanNodeKind::Lane).await;
    grant(daemon, id, &[&format!("web/src/{id}/Map.tsx")]).await;
}

/// Makes a second depth-1 lead running, so two eligible agents exist.
async fn run_client_lead(daemon: &AkortDaemon) {
    host(daemon, |tx| {
        let mut agent = tx
            .get::<v1::Agent>(ids::AGENT_CLIENT)
            .cloned()
            .expect("client lead");
        agent.state = Some(v1::AgentState::Running as i32);
        tx.put(agent);
        Ok(())
    })
    .await
    .expect("run client");
}

async fn host<R: Send + 'static>(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&mut akort_daemon::storage::Tx) -> Result<R, Rejection> + Send + 'static,
) -> Result<R, Rejection> {
    daemon.host(decide).await.expect("host tx")
}

async fn adopt(
    daemon: &AkortDaemon,
    agent_id: &str,
    node_id: &str,
    dirty: &[&str],
) -> Result<Adoption, Rejection> {
    adopt_as(daemon, owner(), agent_id, node_id, dirty).await
}

async fn adopt_as(
    daemon: &AkortDaemon,
    caller: Actor,
    agent_id: &str,
    node_id: &str,
    dirty: &[&str],
) -> Result<Adoption, Rejection> {
    let (agent_id, node_id) = (agent_id.to_owned(), node_id.to_owned());
    let evidence = evidence(dirty);
    host(daemon, move |tx| {
        plan_engine::adopt_agent(
            tx,
            &caller,
            &AdoptRequest {
                agent_id: &agent_id,
                node_id: &node_id,
                mission_id: ids::MISSION_LIVE,
            },
            &evidence,
        )
    })
    .await
}

async fn gate_check(daemon: &AkortDaemon, node_id: &str) -> Result<(), Rejection> {
    let node_id = node_id.to_owned();
    host(daemon, move |tx| {
        let node = tx.get::<v1::PlanNode>(&node_id).cloned().expect("node");
        gate::check_design_gate(tx, &node, &[])
    })
    .await
}

fn launchable(daemon: &AkortDaemon, node_id: &str) -> bool {
    daemon.read(|s| {
        let node = s.get::<v1::PlanNode>(node_id).expect("node");
        plan_engine::node_launchable(s, ids::MISSION_LIVE, node)
    })
}

async fn attach(daemon: &AkortDaemon, node_id: &str, digest: &str) -> u64 {
    let (node_id, digest) = (node_id.to_owned(), digest.to_owned());
    host(daemon, move |tx| {
        gate::attach_design(
            tx,
            &node_id,
            DesignSource::Path("design/map.akort.design.json"),
            &digest,
        )
    })
    .await
    .expect("attach design")
}

async fn approve(
    daemon: &AkortDaemon,
    decider: Actor,
    node_id: &str,
    revision: u64,
    digest: &str,
) -> Result<(), Rejection> {
    let (node_id, digest) = (node_id.to_owned(), digest.to_owned());
    host(daemon, move |tx| {
        let reviewed = tx
            .get::<v1::PlanNode>(&node_id)
            .map_or(0, |node| node.structural_revision);
        gate::approve_design(tx, &decider, &node_id, revision, &digest, reviewed)
    })
    .await
}

async fn waive(
    daemon: &AkortDaemon,
    decider: Actor,
    node_id: &str,
    reason: &str,
) -> Result<u64, Rejection> {
    let (node_id, reason) = (node_id.to_owned(), reason.to_owned());
    host(daemon, move |tx| {
        let reviewed = tx
            .get::<v1::PlanNode>(&node_id)
            .map_or(0, |node| node.structural_revision);
        gate::waive_design_gate(tx, &decider, &node_id, reviewed, &reason)
    })
    .await
}

fn structural_revision(daemon: &AkortDaemon, node_id: &str) -> u64 {
    daemon.read(|s| {
        s.get::<v1::PlanNode>(node_id)
            .map(|node| node.structural_revision)
            .expect("node")
    })
}

async fn set_declared_files(daemon: &AkortDaemon, agent_id: &str, files: &[&str]) {
    let (agent_id, files): (String, Vec<String>) = (
        agent_id.to_owned(),
        files.iter().map(|f| (*f).to_owned()).collect(),
    );
    host(daemon, move |tx| {
        tx.internal()
            .agents
            .entry(agent_id)
            .or_default()
            .owned_files = files;
        Ok(())
    })
    .await
    .expect("declare files");
}

fn code(rejection: &Rejection) -> Option<IssueCode> {
    rejection.code()
}

fn snapshot(daemon: &AkortDaemon, node_id: &str) -> (v1::PlanNode, bool, Option<String>) {
    daemon.read(|s| {
        let meta = s.internal.nodes.get(node_id).expect("meta");
        (
            s.get::<v1::PlanNode>(node_id).cloned().expect("node"),
            meta.running,
            s.internal
                .node_design_adoption
                .get(node_id)
                .and_then(|record| record.adopted_at_sha.clone()),
        )
    })
}

#[tokio::test]
async fn adopt_binds_owner_running_sha_and_dirty_snapshot_atomically() {
    let dir = TestDir::new("adopt-binds");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "adopt-a", v1::PlanNodeKind::Lane).await;
    let adopted = adopt(&daemon, ids::AGENT_QUALITY, "adopt-a", &["README.md"])
        .await
        .expect("adopt");
    assert_eq!(adopted.agent_id, ids::AGENT_QUALITY);
    assert_eq!(adopted.adopted_at_sha, sha());
    assert_eq!(adopted.dirty_snapshot, vec!["README.md".to_owned()]);
    let (node, running, adopted_sha) = snapshot(&daemon, "adopt-a");
    assert_eq!(node.owner, ids::AGENT_QUALITY);
    assert!(running, "adopted node is RUNNING");
    assert_eq!(adopted_sha, Some(sha()));
    daemon.shutdown();
}

#[tokio::test]
async fn adopt_retry_is_idempotent_and_a_second_agent_is_rejected() {
    let dir = TestDir::new("adopt-retry");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "adopt-b", v1::PlanNodeKind::Lane).await;
    let first = adopt(&daemon, ids::AGENT_QUALITY, "adopt-b", &[])
        .await
        .expect("adopt");
    let revision = node_revision(&daemon, "adopt-b");
    let retry = adopt(&daemon, ids::AGENT_QUALITY, "adopt-b", &["late.txt"])
        .await
        .expect("retry");
    assert_eq!(first, retry, "a retry returns the original adoption");
    assert_eq!(
        node_revision(&daemon, "adopt-b"),
        revision,
        "a retry writes nothing"
    );

    run_client_lead(&daemon).await;
    let other = adopt(&daemon, ids::AGENT_CLIENT, "adopt-b", &[])
        .await
        .expect_err("second agent");
    assert_eq!(code(&other), Some(IssueCode::RevisionConflict));
    assert_eq!(snapshot(&daemon, "adopt-b").0.owner, ids::AGENT_QUALITY);
    daemon.shutdown();
}

#[tokio::test]
async fn adopt_rejects_ineligible_agents_and_nodes_without_partial_state() {
    let dir = TestDir::new("adopt-ineligible");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "adopt-c", v1::PlanNodeKind::Lane).await;
    let before = snapshot(&daemon, "adopt-c");
    for (agent_id, why) in [
        (ids::AGENT_CLIENT, "lead is not running"),
        (ids::AGENT_EVENTS, "running lead at depth 2"),
        ("agent-ghost", "unknown agent"),
    ] {
        adopt(&daemon, agent_id, "adopt-c", &[])
            .await
            .expect_err(why);
        assert_eq!(snapshot(&daemon, "adopt-c"), before, "{why}");
    }
    add_node(&daemon, "adopt-done", v1::PlanNodeKind::Lane).await;
    let receipt = daemon
        .submit(
            &owner(),
            v1::MarkDoneRequest {
                meta: meta(node("adopt-done"), node_revision(&daemon, "adopt-done")),
                attestation: None,
            },
        )
        .await
        .expect("mark done");
    assert_accepted(&receipt);
    let done = adopt(&daemon, ids::AGENT_QUALITY, "adopt-done", &[])
        .await
        .expect_err("done node");
    assert_eq!(code(&done), Some(IssueCode::GateBlocked));
    daemon.shutdown();
}

#[tokio::test]
async fn adopt_fails_closed_on_a_conflicting_file_lock_with_state_unchanged() {
    let dir = TestDir::new("adopt-lock");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "holder", v1::PlanNodeKind::Lane).await;
    grant(&daemon, "holder", &["server/src/held.rs"]).await;
    add_node(&daemon, "adopt-d", v1::PlanNodeKind::Lane).await;
    let before = snapshot(&daemon, "adopt-d");
    let conflict = adopt(
        &daemon,
        ids::AGENT_QUALITY,
        "adopt-d",
        &["server/src/held.rs"],
    )
    .await
    .expect_err("lock conflict");
    assert_eq!(code(&conflict), Some(IssueCode::GateBlocked));
    assert_eq!(snapshot(&daemon, "adopt-d"), before);
    daemon.shutdown();
}

#[tokio::test]
async fn unmet_design_gate_blocks_adopt_and_run_ready_until_owner_approval() {
    let dir = TestDir::new("gate-unmet");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-a").await;
    assert!(
        !launchable(&daemon, "ui-a"),
        "no artifact: RunReady blocked"
    );
    let before = snapshot(&daemon, "ui-a");
    let blocked = adopt(&daemon, ids::AGENT_QUALITY, "ui-a", &[])
        .await
        .expect_err("gate");
    assert_eq!(code(&blocked), Some(IssueCode::GateBlocked));
    assert_eq!(snapshot(&daemon, "ui-a"), before);

    let revision = attach(&daemon, "ui-a", DIGEST).await;
    assert!(!launchable(&daemon, "ui-a"), "pending artifact: blocked");
    assert!(gate_check(&daemon, "ui-a").await.is_err());
    let wrong = approve(&daemon, owner(), "ui-a", revision, OTHER_DIGEST)
        .await
        .expect_err("digest mismatch");
    assert_eq!(code(&wrong), Some(IssueCode::RevisionConflict));

    approve(&daemon, owner(), "ui-a", revision, DIGEST)
        .await
        .expect("approve");
    assert!(launchable(&daemon, "ui-a"), "approved: RunReady passes");
    gate_check(&daemon, "ui-a").await.expect("approved gate");
    adopt(&daemon, ids::AGENT_QUALITY, "ui-a", &[])
        .await
        .expect("approved adopt");
    daemon.shutdown();
}

#[tokio::test]
async fn adopt_gates_on_dirty_ui_paths_the_agent_brings() {
    let dir = TestDir::new("gate-dirty");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "plain", v1::PlanNodeKind::Lane).await;
    let blocked = adopt(&daemon, ids::AGENT_QUALITY, "plain", &["web/src/App.tsx"])
        .await
        .expect_err("dirty UI path");
    assert_eq!(code(&blocked), Some(IssueCode::GateBlocked));
    daemon.shutdown();
}

#[tokio::test]
async fn only_an_owner_waiver_opens_the_gate() {
    let dir = TestDir::new("gate-waiver");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-w").await;
    let denied = waive(
        &daemon,
        agent(ids::AGENT_COORDINATOR, "coordinator"),
        "ui-w",
        "skip",
    )
    .await
    .expect_err("non-owner waiver");
    assert_eq!(code(&denied), Some(IssueCode::PermissionDenied));
    assert!(!launchable(&daemon, "ui-w"));
    waive(&daemon, owner(), "ui-w", "copy-only change")
        .await
        .expect("owner waiver");
    assert!(launchable(&daemon, "ui-w"));
    gate_check(&daemon, "ui-w").await.expect("waived gate");
    daemon.shutdown();
}

#[tokio::test]
async fn a_non_owner_cannot_approve() {
    let dir = TestDir::new("gate-approver");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-n").await;
    let revision = attach(&daemon, "ui-n", DIGEST).await;
    let denied = approve(
        &daemon,
        agent(ids::AGENT_QUALITY, "lead"),
        "ui-n",
        revision,
        DIGEST,
    )
    .await
    .expect_err("agent approval");
    assert_eq!(code(&denied), Some(IssueCode::PermissionDenied));
    assert!(!launchable(&daemon, "ui-n"));
    daemon.shutdown();
}

#[tokio::test]
async fn approval_goes_stale_when_the_node_revision_changes() {
    let dir = TestDir::new("gate-stale");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-s").await;
    let revision = attach(&daemon, "ui-s", DIGEST).await;
    approve(&daemon, owner(), "ui-s", revision, DIGEST)
        .await
        .expect("approve");
    assert!(launchable(&daemon, "ui-s"));
    grant(&daemon, "ui-s", &["web/src/ui-s/Extra.tsx"]).await;
    assert!(
        !launchable(&daemon, "ui-s"),
        "approval bound to the old node revision"
    );
    let stale = gate_check(&daemon, "ui-s").await.expect_err("stale");
    assert_eq!(code(&stale), Some(IssueCode::GateBlocked));

    let next = attach(&daemon, "ui-s", DIGEST).await;
    assert!(next > revision);
    approve(&daemon, owner(), "ui-s", next, DIGEST)
        .await
        .expect("fresh approval");
    assert!(launchable(&daemon, "ui-s"));
    daemon.shutdown();
}

#[tokio::test]
async fn a_newer_pending_revision_supersedes_an_older_approval() {
    let dir = TestDir::new("gate-latest");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-l").await;
    let revision = attach(&daemon, "ui-l", DIGEST).await;
    approve(&daemon, owner(), "ui-l", revision, DIGEST)
        .await
        .expect("approve");
    attach(&daemon, "ui-l", DIGEST_V2).await;
    assert!(!launchable(&daemon, "ui-l"), "latest revision is pending");
    let old = approve(&daemon, owner(), "ui-l", revision, DIGEST)
        .await
        .expect_err("old revision");
    assert_eq!(code(&old), Some(IssueCode::RevisionConflict));
    daemon.shutdown();
}

#[tokio::test]
async fn a_coordinator_stage_waiver_does_not_bypass_the_gate() {
    let dir = TestDir::new("gate-stage-waiver");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-c").await;
    host(&daemon, |tx| {
        tx.put(v1::StageCheck {
            r#ref: Some(v1::Ref {
                kind: "stage_checks".into(),
                id: "design-check".into(),
                revision: 1,
                ..Default::default()
            }),
            stage_id: "stage-design".into(),
            name: "design".into(),
            satisfied: true,
            required: true,
            verified_by: Some(ids::AGENT_COORDINATOR.into()),
            waiver: Some(v1::StageWaiver {
                actor_id: ids::AGENT_COORDINATOR.into(),
                reason: "skip design".into(),
                waived_at: None,
            }),
            ..Default::default()
        });
        Ok(())
    })
    .await
    .expect("stage waiver");
    assert!(!launchable(&daemon, "ui-c"));
    assert!(gate_check(&daemon, "ui-c").await.is_err());
    let blocked = adopt(&daemon, ids::AGENT_QUALITY, "ui-c", &[])
        .await
        .expect_err("gate");
    assert_eq!(code(&blocked), Some(IssueCode::GateBlocked));
    daemon.shutdown();
}

#[tokio::test]
async fn hotfix_nodes_bypass_the_gate() {
    let dir = TestDir::new("gate-hotfix");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "hotfix-ui", v1::PlanNodeKind::Hotfix).await;
    grant(&daemon, "hotfix-ui", &["web/src/Hot.tsx"]).await;
    assert!(launchable(&daemon, "hotfix-ui"));
    gate_check(&daemon, "hotfix-ui")
        .await
        .expect("hotfix bypass");
    adopt(
        &daemon,
        ids::AGENT_QUALITY,
        "hotfix-ui",
        &["web/src/Hot.tsx"],
    )
    .await
    .expect("hotfix adopt");
    daemon.shutdown();
}

#[tokio::test]
async fn the_gate_fails_closed_on_a_db_error() {
    let dir = TestDir::new("gate-db-error");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-e").await;
    let revision = attach(&daemon, "ui-e", DIGEST).await;
    approve(&daemon, owner(), "ui-e", revision, DIGEST)
        .await
        .expect("approve");
    let denied = host(&daemon, |tx| {
        tx.sql
            .execute_batch("DROP TABLE design_approvals")
            .expect("drop");
        let node = tx.get::<v1::PlanNode>("ui-e").cloned().expect("node");
        gate::check_design_gate(tx, &node, &[])
    })
    .await
    .expect_err("db error");
    assert_eq!(code(&denied), Some(IssueCode::Unsupported));
    gate_check(&daemon, "ui-e")
        .await
        .expect("rolled back; still approved");
    daemon.shutdown();
}

#[tokio::test]
async fn waiver_and_revise_receipts_keep_no_free_text() {
    let dir = TestDir::new("gate-redact");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-r").await;
    waive(&daemon, owner(), "ui-r", "token sk-waiver-secret")
        .await
        .expect("waive");
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM design_approvals WHERE waiver_reason LIKE '%sk-waiver-secret%'"
        ),
        0
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM design_approvals WHERE node_id = 'ui-r' AND gate_state = 'waived'"
        ),
        1
    );
    ui_lane(&daemon, "ui-rv").await;
    let revision = attach(&daemon, "ui-rv", DIGEST).await;
    host(&daemon, move |tx| {
        gate::revise_design(tx, &owner(), "ui-rv", revision)
    })
    .await
    .expect("revise");
    assert!(
        !launchable(&daemon, "ui-rv"),
        "a revised design keeps the gate shut"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn only_a_directory_marked_grant_is_a_ui_subtree_scope() {
    let dir = TestDir::new("gate-dir-grant");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "dir-ui", v1::PlanNodeKind::Lane).await;
    grant(&daemon, "dir-ui", &["web/client.v2/"]).await;
    assert!(
        !launchable(&daemon, "dir-ui"),
        "web/client.v2/ may hold App.tsx"
    );
    let blocked = gate_check(&daemon, "dir-ui").await.expect_err("dir grant");
    assert_eq!(code(&blocked), Some(IssueCode::GateBlocked));
    for (id, path) in [
        ("file-rs", "server/src/main.rs"),
        ("file-bare", "web/client.v3"),
        ("file-docker", "Dockerfile"),
    ] {
        add_node(&daemon, id, v1::PlanNodeKind::Lane).await;
        grant(&daemon, id, &[path]).await;
        assert!(launchable(&daemon, id), "{path} is one non-UI file");
    }
    daemon.shutdown();
}

#[tokio::test]
async fn a_directory_lock_conflicts_with_files_beneath_it() {
    let dir = TestDir::new("grant-dir-lock");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "dir-holder", v1::PlanNodeKind::Lane).await;
    grant(&daemon, "dir-holder", &["web/src/"]).await;
    let held = daemon.read(|s| {
        s.rows::<v1::FileLock>()
            .values()
            .any(|lock| lock.holder_lane_id == "dir-holder" && lock.canonical_path == "web/src/")
    });
    assert!(held, "the directory marker survives canonicalization");
    add_node(&daemon, "dir-other", v1::PlanNodeKind::Lane).await;
    for path in ["web/src/App.tsx", "web/src", "web"] {
        assert_rejected(
            &try_grant(&daemon, "dir-other", &[path]).await,
            IssueCode::GateBlocked,
        );
    }
    daemon.shutdown();
}

#[tokio::test]
async fn adopt_matches_dirty_files_exactly_against_the_ui_globs() {
    let dir = TestDir::new("adopt-dirty-exact");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "docker", v1::PlanNodeKind::Lane).await;
    adopt(
        &daemon,
        ids::AGENT_QUALITY,
        "docker",
        &["Dockerfile", "web/client.v2"],
    )
    .await
    .expect("dirty non-UI files");
    daemon.shutdown();
}

#[tokio::test]
async fn a_ui_grant_to_a_running_lane_needs_an_approval_of_the_new_revision() {
    let dir = TestDir::new("gate-late-grant");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "late", v1::PlanNodeKind::Lane).await;
    grant(&daemon, "late", &["server/src/late.rs"]).await;
    adopt(&daemon, ids::AGENT_QUALITY, "late", &[])
        .await
        .expect("non-UI adopt");
    grant(&daemon, "late", &["server/src/more.rs"]).await;
    for path in ["web/src/App.tsx", "web/src/"] {
        assert_rejected(
            &try_grant(&daemon, "late", &[path]).await,
            IssueCode::GateBlocked,
        );
    }

    ui_lane(&daemon, "late-ui").await;
    let revision = attach(&daemon, "late-ui", DIGEST).await;
    approve(&daemon, owner(), "late-ui", revision, DIGEST)
        .await
        .expect("approve");
    run_client_lead(&daemon).await;
    adopt(&daemon, ids::AGENT_CLIENT, "late-ui", &[])
        .await
        .expect("approved adopt");
    let before = structural_revision(&daemon, "late-ui");
    assert_rejected(
        &try_grant(&daemon, "late-ui", &["web/src/late-ui/Extra.tsx"]).await,
        IssueCode::GateBlocked,
    );
    assert_eq!(
        structural_revision(&daemon, "late-ui"),
        before,
        "nothing granted"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn a_waiver_does_not_carry_into_a_ui_grant_but_a_hotfix_lane_takes_one() {
    let dir = TestDir::new("gate-late-waived");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "waived", v1::PlanNodeKind::Lane).await;
    waive(&daemon, owner(), "waived", "copy-only change")
        .await
        .expect("waive");
    adopt(&daemon, ids::AGENT_QUALITY, "waived", &[])
        .await
        .expect("adopt");
    let before = structural_revision(&daemon, "waived");
    assert_rejected(
        &try_grant(&daemon, "waived", &["web/src/Copy.tsx"]).await,
        IssueCode::GateBlocked,
    );
    assert_eq!(structural_revision(&daemon, "waived"), before);
    add_node(&daemon, "hot", v1::PlanNodeKind::Hotfix).await;
    run_client_lead(&daemon).await;
    adopt(&daemon, ids::AGENT_CLIENT, "hot", &[])
        .await
        .expect("adopt hotfix");
    grant(&daemon, "hot", &["web/src/Hot.tsx", "web/hot/"]).await;
    daemon.shutdown();
}

#[test]
fn ui_scopes_split_directories_from_exact_files() {
    for scope in [
        "web/client.v2/",
        "app/",
        "src/components/",
        "web/src/App.tsx",
    ] {
        assert!(gate::is_ui_scope(scope), "{scope}");
    }
    for scope in [
        "web/client.v2",
        "Dockerfile",
        "server/src/main.rs",
        "src/build/tsx.rs",
    ] {
        assert!(!gate::is_ui_scope(scope), "{scope}");
    }
}

#[tokio::test]
async fn attach_accepts_only_a_lowercase_sha256_digest() {
    let dir = TestDir::new("gate-digest");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-d").await;
    for bad in [
        "sha256:design-v1",
        "x",
        &DIGEST.to_uppercase(),
        &DIGEST[1..],
    ] {
        let bad = bad.to_owned();
        let rejected = host(&daemon, move |tx| {
            gate::attach_design(
                tx,
                "ui-d",
                DesignSource::Path("design/map.akort.design.json"),
                &bad,
            )
        })
        .await
        .expect_err("non-sha256 digest");
        assert_eq!(code(&rejected), Some(IssueCode::InvalidArgument));
    }
    attach(&daemon, "ui-d", DIGEST).await;
    daemon.shutdown();
}

#[tokio::test]
async fn an_approval_reviewed_before_a_node_change_is_rejected() {
    let dir = TestDir::new("gate-reviewed");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-v").await;
    let revision = attach(&daemon, "ui-v", DIGEST).await;
    let reviewed = structural_revision(&daemon, "ui-v");
    grant(&daemon, "ui-v", &["web/src/ui-v/Extra.tsx"]).await;
    let stale = host(&daemon, move |tx| {
        gate::approve_design(tx, &owner(), "ui-v", revision, DIGEST, reviewed)
    })
    .await
    .expect_err("node changed since review");
    assert_eq!(code(&stale), Some(IssueCode::RevisionConflict));
    let current = structural_revision(&daemon, "ui-v");
    let unseen = host(&daemon, move |tx| {
        gate::approve_design(tx, &owner(), "ui-v", revision, DIGEST, current)
    })
    .await
    .expect_err("artifact was attached at the old revision");
    assert_eq!(code(&unseen), Some(IssueCode::RevisionConflict));
    assert!(!launchable(&daemon, "ui-v"));
    let stale_waiver = host(&daemon, move |tx| {
        gate::waive_design_gate(tx, &owner(), "ui-v", reviewed, "copy only")
    })
    .await
    .expect_err("waiver of an old revision");
    assert_eq!(code(&stale_waiver), Some(IssueCode::RevisionConflict));
    daemon.shutdown();
}

#[tokio::test]
async fn an_agent_caller_cannot_adopt_outside_its_mission_or_scope() {
    let dir = TestDir::new("adopt-caller");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "adopt-x", v1::PlanNodeKind::Lane).await;
    let before = snapshot(&daemon, "adopt-x");
    let client = agent_actor(&daemon, "tok-client", ids::AGENT_CLIENT, "lead").await;
    let unscoped = adopt_as(&daemon, client, ids::AGENT_QUALITY, "adopt-x", &[])
        .await
        .expect_err("caller does not coordinate the node");
    assert_eq!(code(&unscoped), Some(IssueCode::PermissionDenied));
    let mut foreign = agent_actor(&daemon, "tok-root", ids::AGENT_COORDINATOR, "coordinator").await;
    let root = foreign.clone();
    if let ActorKind::Agent { mission_id, .. } = &mut foreign.kind {
        *mission_id = "mission-other".into();
    }
    let denied = adopt_as(&daemon, foreign, ids::AGENT_QUALITY, "adopt-x", &[])
        .await
        .expect_err("cross-mission caller");
    assert_eq!(code(&denied), Some(IssueCode::PermissionDenied));
    assert_eq!(snapshot(&daemon, "adopt-x"), before);
    adopt_as(&daemon, root, ids::AGENT_QUALITY, "adopt-x", &[])
        .await
        .expect("the mission root may adopt");
    daemon.shutdown();
}

#[tokio::test]
async fn declared_files_count_toward_lock_and_gate_checks_even_when_clean() {
    let dir = TestDir::new("adopt-declared");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "holder", v1::PlanNodeKind::Lane).await;
    grant(&daemon, "holder", &["server/src/held.rs"]).await;
    add_node(&daemon, "adopt-y", v1::PlanNodeKind::Lane).await;
    set_declared_files(&daemon, ids::AGENT_QUALITY, &["server/src/held.rs"]).await;
    let conflict = adopt(&daemon, ids::AGENT_QUALITY, "adopt-y", &[])
        .await
        .expect_err("declared file is locked elsewhere");
    assert_eq!(code(&conflict), Some(IssueCode::GateBlocked));
    set_declared_files(&daemon, ids::AGENT_QUALITY, &["web/src/App.tsx"]).await;
    let gated = adopt(&daemon, ids::AGENT_QUALITY, "adopt-y", &[])
        .await
        .expect_err("declared UI file");
    assert_eq!(code(&gated), Some(IssueCode::GateBlocked));
    assert!(snapshot(&daemon, "adopt-y").2.is_none());
    daemon.shutdown();
}

#[tokio::test]
async fn a_reassigned_owner_does_not_inherit_the_adoption_sha() {
    let dir = TestDir::new("adopt-reassign");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "adopt-z", v1::PlanNodeKind::Lane).await;
    adopt(&daemon, ids::AGENT_QUALITY, "adopt-z", &[])
        .await
        .expect("adopt");
    run_client_lead(&daemon).await;
    host(&daemon, |tx| {
        let mut node = tx.get::<v1::PlanNode>("adopt-z").cloned().expect("node");
        node.owner = ids::AGENT_CLIENT.into();
        tx.put(node);
        Ok(())
    })
    .await
    .expect("reassign");
    let inherited = adopt(&daemon, ids::AGENT_CLIENT, "adopt-z", &[]).await;
    assert!(inherited.is_err(), "{inherited:?}");
    assert!(daemon.read(|s| plan_engine::current_adoption(s, "adopt-z").is_none()));
    daemon.shutdown();
}

#[test]
fn a_rename_contributes_both_its_source_and_destination() {
    let status = b"R  notes.txt\0web/src/Map.tsx\0 M a.rs\0?? new file.txt\0";
    assert_eq!(
        plan_engine::parse_adopt_status(status).expect("status"),
        vec![
            "a.rs".to_owned(),
            "new file.txt".to_owned(),
            "notes.txt".to_owned(),
            "web/src/Map.tsx".to_owned(),
        ]
    );
    assert!(plan_engine::parse_adopt_status(b"R  only-dest.txt\0").is_err());
}

#[test]
fn ui_globs_match_ui_sources_only() {
    for path in [
        "web/src/App.tsx",
        "apps/landing/index.html",
        "src/styles/site.scss",
        "src/ui/button.rs",
        "design/map.akort.design.json",
    ] {
        assert!(gate::is_ui_path(path), "{path}");
    }
    for path in ["server/src/main.rs", "README.md", "src/build/tsx.rs"] {
        assert!(!gate::is_ui_path(path), "{path}");
    }
}
