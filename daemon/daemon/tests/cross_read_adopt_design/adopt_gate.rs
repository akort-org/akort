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
        workspace_id: Some("atlas-app+atlas-api".into()),
        workspace_path: None,
        git_dir: None,
        snapshot_fingerprint: None,
        tree_fingerprint: None,
        observed_node_revision: None,
        observed_agent_stamp: None,
        fence_required: false,
    }
}

fn gate_target(id: &str) -> v1::Target {
    gate::canonical_design_gate_target(&node(id)).expect("canonical design gate target")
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
        gate::attach_design(tx, &node_id, DesignSource::External("figma:map"), &digest)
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

fn init_git_repo(dir: &std::path::Path) -> String {
    std::fs::create_dir_all(dir).expect("create repo dir");
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(dir)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    };
    run(&["init", "-q", "-b", "main"]);
    std::fs::write(dir.join("README.md"), "hello\n").expect("readme");
    run(&["add", "-A"]);
    run(&["commit", "-q", "-m", "init"]);
    run(&["rev-parse", "HEAD"])
}

fn minimal_design_json() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "name": "Map",
        "tokens": {
            "colors": {"brand": "#3366ff"},
            "spacing": {"md": 8},
            "font_sizes": {"body": 16}
        },
        "artboards": [{
            "id": "home", "name": "Home", "x": 0, "y": 0, "width": 400, "height": 800,
            "fill": "#ffffff", "layout": "column", "gap": 10, "padding": 20,
            "children": [
                {"type": "rect", "id": "hero", "width": 100, "height": 50, "fill": "$brand"}
            ]
        }]
    }))
    .expect("json")
}

fn open_seeded_with_workspace(
    dir: &TestDir,
    repo: &std::path::Path,
) -> std::sync::Arc<AkortDaemon> {
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let resolver = akort_daemon::harness::workspace::WorkspaceResolver::new([(
        "atlas-app+atlas-api".to_owned(),
        repo.to_path_buf(),
    )])
    .expect("resolver");
    AkortDaemon::open(
        akort_daemon::DaemonConfig::new(&state_dir)
            .with_clock(clock())
            .with_atlas_seed()
            .with_workspaces(std::sync::Arc::new(resolver)),
    )
    .expect("open daemon with workspaces")
}

fn meta_for(actor: &Actor, target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: rid(),
        target: Some(target),
        expected_revision,
        device_id: actor.device.clone(),
    })
}

fn implement_request(parent_id: &str, lane_id: &str, owned_files: &[&str]) -> v1::SpawnRequest {
    v1::SpawnRequest {
        meta: meta(mission(ids::MISSION_LIVE), 0),
        parent_id: parent_id.into(),
        role_key: "implementer".into(),
        owned_files: owned_files.iter().map(|p| (*p).to_owned()).collect(),
        lane_id: lane_id.into(),
        action: Some(v1::SpawnAction::Implement as i32),
        task_text: Some("implement slice".into()),
        ..Default::default()
    }
}

async fn seed_running_agent(
    daemon: &AkortDaemon,
    agent_id: &str,
    parent_id: &str,
    role_key: &str,
    wave_id: Option<&str>,
) {
    let (agent_id, parent_id, role_key, wave_id) = (
        agent_id.to_owned(),
        parent_id.to_owned(),
        role_key.to_owned(),
        wave_id.map(str::to_owned),
    );
    host(daemon, move |tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", &agent_id, 1)),
            parent_id: Some(parent_id),
            thread_id: format!("thread-{agent_id}"),
            title: agent_id.clone(),
            role_key,
            state: Some(v1::AgentState::Running as i32),
            wave_id,
            execution_environment_id: tx.env.to_owned(),
            ..Default::default()
        });
        tx.internal().agents.insert(
            agent_id,
            akort_daemon::state::AgentMeta {
                mission_id: ids::MISSION_LIVE.into(),
                ..Default::default()
            },
        );
        Ok(())
    })
    .await
    .expect("seed agent");
}

#[tokio::test]
async fn design_gate_enforced_across_run_ready_adopt_agent_and_mcp_implement() {
    let dir = TestDir::new("gate-trifecta");
    let repo = dir.path().join("repo");
    let head = init_git_repo(&repo);
    let design_bytes = minimal_design_json();
    std::fs::create_dir_all(repo.join("design")).expect("design dir");
    std::fs::write(repo.join("design/map.akort.design.json"), &design_bytes).expect("design");
    let digest = akort_daemon::design::engine::artifact_sha256(&design_bytes);

    let daemon = open_seeded_with_workspace(&dir, &repo);
    ui_lane(&daemon, "ui-tri").await;
    ui_lane(&daemon, "ui-tri-rr").await;

    // 1. Before approval: RunReady, AdoptAgentRequest, and MCP Implement are ALL blocked.
    let rr_before = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: "ui-tri-rr".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run_ready");
    assert_accepted(&rr_before);
    assert!(
        !snapshot(&daemon, "ui-tri-rr").1,
        "RunReady must not launch unapproved UI lane"
    );

    let adopt_before = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("ui-tri"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt");
    assert_rejected(&adopt_before, IssueCode::GateBlocked);

    let impl_explicit = daemon
        .submit(
            &owner(),
            implement_request(
                ids::AGENT_COORDINATOR,
                "ui-tri",
                &["web/src/ui-tri/Map.tsx"],
            ),
        )
        .await
        .expect("implement explicit");
    assert_rejected(&impl_explicit, IssueCode::GateBlocked);

    let impl_lock_overlap = daemon
        .submit(
            &owner(),
            implement_request(ids::AGENT_COORDINATOR, "", &["web/src/ui-tri/Map.tsx"]),
        )
        .await
        .expect("implement lock overlap");
    assert_rejected(&impl_lock_overlap, IssueCode::GateBlocked);

    let impl_unowned_ui = daemon
        .submit(
            &owner(),
            implement_request(ids::AGENT_COORDINATOR, "", &["web/src/Sneaky.tsx"]),
        )
        .await
        .expect("implement unowned ui");
    assert_rejected(&impl_unowned_ui, IssueCode::GateBlocked);

    // Non-UI MCP Implement passes without design approval.
    let impl_non_ui = daemon
        .submit(
            &owner(),
            implement_request(ids::AGENT_COORDINATOR, "", &["server/src/plain.rs"]),
        )
        .await
        .expect("implement non-ui");
    assert_accepted(&impl_non_ui);

    // 2. AttachDesignRequest validates local artifact & digest, GetDesignGate shows Pending.
    let bad_digest = daemon
        .submit(
            &owner(),
            v1::AttachDesignRequest {
                meta: meta(node("ui-tri"), 0),
                source: Some(v1::attach_design_request::Source::Path(
                    "design/map.akort.design.json".into(),
                )),
                content_digest: OTHER_DIGEST.into(),
            },
        )
        .await
        .expect("attach bad digest");
    assert_rejected(&bad_digest, IssueCode::RevisionConflict);

    for target_node in ["ui-tri", "ui-tri-rr"] {
        let attached = daemon
            .submit(
                &owner(),
                v1::AttachDesignRequest {
                    meta: meta(node(target_node), 0),
                    source: Some(v1::attach_design_request::Source::Path(
                        "design/map.akort.design.json".into(),
                    )),
                    content_digest: digest.clone(),
                },
            )
            .await
            .expect("attach");
        assert_accepted(&attached);

        let gate_view = daemon
            .read_design_gate(&owner(), gate_target(target_node))
            .await
            .expect("get design gate");
        assert_eq!(gate_view.state, Some(v1::DesignGateState::Pending as i32));
        assert_eq!(
            gate_view
                .artifact
                .as_ref()
                .map(|a| a.content_digest.as_str()),
            Some(digest.as_str())
        );

        let reviewed = structural_revision(&daemon, target_node);
        let approved = daemon
            .submit(
                &owner(),
                v1::ApproveDesignRequest {
                    meta: meta(node(target_node), reviewed),
                    artifact_revision: 1,
                    content_digest: digest.clone(),
                },
            )
            .await
            .expect("approve");
        assert_accepted(&approved);

        let after_view = daemon
            .read_design_gate(&owner(), gate_target(target_node))
            .await
            .expect("get design gate approved");
        assert_eq!(after_view.state, Some(v1::DesignGateState::Approved as i32));
        assert!(after_view.decided_by.is_some());
        assert!(after_view.decided_at.is_some());
    }

    // 3. After approval: MCP Implement, AdoptAgentRequest, and RunReady ALL succeed.
    let impl_ok = daemon
        .submit(
            &owner(),
            implement_request(
                ids::AGENT_COORDINATOR,
                "ui-tri",
                &["web/src/ui-tri/Map.tsx"],
            ),
        )
        .await
        .expect("implement approved");
    assert_accepted(&impl_ok);

    let adopt_ok = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("ui-tri"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt approved");
    assert_accepted(&adopt_ok);
    let (adopted_node, adopted_running, adopted_sha) = snapshot(&daemon, "ui-tri");
    assert_eq!(adopted_node.owner, ids::AGENT_QUALITY);
    assert!(adopted_running);
    assert_eq!(adopted_sha.as_deref(), Some(head.as_str()));

    let rr_after = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: "ui-tri-rr".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run_ready approved");
    assert_accepted(&rr_after);
    assert!(
        snapshot(&daemon, "ui-tri-rr").1,
        "RunReady launches approved UI lane"
    );

    // 4. Hotfix bypasses across MCP Implement too.
    add_node(&daemon, "hot-impl", v1::PlanNodeKind::Hotfix).await;
    grant(&daemon, "hot-impl", &["web/src/HotImpl.tsx"]).await;
    let impl_hot = daemon
        .submit(
            &owner(),
            implement_request(ids::AGENT_COORDINATOR, "hot-impl", &["web/src/HotImpl.tsx"]),
        )
        .await
        .expect("implement hotfix");
    assert_accepted(&impl_hot);

    daemon.shutdown();
}

#[tokio::test]
async fn owner_only_reverse_states_on_design_gate_close_and_reopen_the_gate() {
    let dir = TestDir::new("gate-reverse");
    let repo = dir.path().join("repo");
    let _head = init_git_repo(&repo);
    let design_bytes = minimal_design_json();
    std::fs::create_dir_all(repo.join("design")).expect("design dir");
    std::fs::write(repo.join("design/rev.akort.design.json"), &design_bytes).expect("design");
    let digest = akort_daemon::design::engine::artifact_sha256(&design_bytes);

    let daemon = open_seeded_with_workspace(&dir, &repo);
    ui_lane(&daemon, "ui-rev").await;

    let attached = daemon
        .submit(
            &owner(),
            v1::AttachDesignRequest {
                meta: meta(node("ui-rev"), 0),
                source: Some(v1::attach_design_request::Source::Path(
                    "design/rev.akort.design.json".into(),
                )),
                content_digest: digest.clone(),
            },
        )
        .await
        .expect("attach");
    assert_accepted(&attached);

    let reviewed = structural_revision(&daemon, "ui-rev");

    // Non-owner callers (agent and paired device) cannot Approve, Revise, or Waive.
    let agent_caller = agent_actor(
        &daemon,
        "tok-rev-root",
        ids::AGENT_COORDINATOR,
        "coordinator",
    )
    .await;
    let device_caller = Actor::device("paired-user", "dev-paired");
    for non_owner in [&agent_caller, &device_caller] {
        let err = daemon
            .submit(
                non_owner,
                v1::ApproveDesignRequest {
                    meta: meta_for(non_owner, node("ui-rev"), reviewed),
                    artifact_revision: 1,
                    content_digest: digest.clone(),
                },
            )
            .await
            .expect_err("non-owner approve");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);

        let err = daemon
            .submit(
                non_owner,
                v1::ReviseDesignRequest {
                    meta: meta_for(non_owner, node("ui-rev"), reviewed),
                    artifact_revision: 1,
                    feedback: "nope".into(),
                },
            )
            .await
            .expect_err("non-owner revise");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);

        let err = daemon
            .submit(
                non_owner,
                v1::WaiveDesignGateRequest {
                    meta: meta_for(non_owner, node("ui-rev"), reviewed),
                    reason: "skip".into(),
                },
            )
            .await
            .expect_err("non-owner waive");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    // Owner approves rev 1 -> gate open.
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::ApproveDesignRequest {
                    meta: meta(node("ui-rev"), reviewed),
                    artifact_revision: 1,
                    content_digest: digest.clone(),
                },
            )
            .await
            .expect("approve"),
    );
    assert!(launchable(&daemon, "ui-rev"));

    // Owner reverses Approved -> Revise (non-owners still denied).
    let denied_reverse = daemon
        .submit(
            &device_caller,
            v1::ReviseDesignRequest {
                meta: meta_for(&device_caller, node("ui-rev"), reviewed),
                artifact_revision: 1,
                feedback: "reverse".into(),
            },
        )
        .await
        .expect_err("device reverse");
    assert_eq!(denied_reverse.code(), tonic::Code::PermissionDenied);

    let reversed = daemon
        .submit(
            &owner(),
            v1::ReviseDesignRequest {
                meta: meta(node("ui-rev"), reviewed),
                artifact_revision: 1,
                feedback: "secret-feedback-canary".into(),
            },
        )
        .await
        .expect("owner reverse approve->revise");
    assert_accepted(&reversed);
    let rev_after_reverse = reversed.revision;
    assert!(rev_after_reverse > 1);
    let view = daemon
        .read_design_gate(&owner(), gate_target("ui-rev"))
        .await
        .expect("get gate revised");
    assert_eq!(view.state, Some(v1::DesignGateState::Revise as i32));
    assert!(
        !launchable(&daemon, "ui-rev"),
        "reversing approval closes gate"
    );
    assert_rejected(
        &daemon
            .submit(
                &owner(),
                implement_request(
                    ids::AGENT_COORDINATOR,
                    "ui-rev",
                    &["web/src/ui-rev/Map.tsx"],
                ),
            )
            .await
            .expect("implement blocked after reverse"),
        IssueCode::GateBlocked,
    );

    // Owner reverses Revise -> Approved at the new revision.
    let reopened = daemon
        .submit(
            &owner(),
            v1::ApproveDesignRequest {
                meta: meta(node("ui-rev"), reviewed),
                artifact_revision: rev_after_reverse,
                content_digest: digest.clone(),
            },
        )
        .await
        .expect("owner reverse revise->approve");
    assert_accepted(&reopened);
    let view_reopened = daemon
        .read_design_gate(&owner(), gate_target("ui-rev"))
        .await
        .expect("get gate reopened");
    assert_eq!(
        view_reopened.state,
        Some(v1::DesignGateState::Approved as i32)
    );
    assert!(launchable(&daemon, "ui-rev"));

    // Owner waives, then reverses Waived -> Revise (prior artifact exists).
    let waived = daemon
        .submit(
            &owner(),
            v1::WaiveDesignGateRequest {
                meta: meta(node("ui-rev"), reviewed),
                reason: "secret-waiver-canary".into(),
            },
        )
        .await
        .expect("waive");
    assert_accepted(&waived);
    let waived_rev = waived.revision;
    let view_waived = daemon
        .read_design_gate(&owner(), gate_target("ui-rev"))
        .await
        .expect("get gate waived");
    assert_eq!(view_waived.state, Some(v1::DesignGateState::Waived as i32));
    assert!(
        view_waived
            .reason
            .as_deref()
            .is_some_and(|r| r.starts_with("sha256:") && !r.contains("secret-waiver-canary")),
        "waiver reason must be hashed"
    );

    let unwaived = daemon
        .submit(
            &owner(),
            v1::ReviseDesignRequest {
                meta: meta(node("ui-rev"), reviewed),
                artifact_revision: waived_rev,
                feedback: "need design".into(),
            },
        )
        .await
        .expect("owner reverse waived->revise");
    assert_accepted(&unwaived);
    assert!(
        !launchable(&daemon, "ui-rev"),
        "reversing waiver closes gate"
    );

    // Stale approval visibility in GetDesignGate after GrantFiles bumps structural_revision.
    let rev_for_stale = unwaived.revision;
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::ApproveDesignRequest {
                    meta: meta(node("ui-rev"), reviewed),
                    artifact_revision: rev_for_stale,
                    content_digest: digest,
                },
            )
            .await
            .expect("re-approve"),
    );
    grant(&daemon, "ui-rev", &["web/src/ui-rev/Second.tsx"]).await;
    let stale_view = daemon
        .read_design_gate(&owner(), gate_target("ui-rev"))
        .await
        .expect("get gate stale");
    assert_eq!(
        stale_view.state,
        Some(v1::DesignGateState::Pending as i32),
        "GetDesignGate must not report Approved once structural_revision moved"
    );

    daemon.shutdown();
}

#[tokio::test]
async fn run_ready_and_adopt_survive_restart_and_concurrent_races() {
    let dir = TestDir::new("f236-race-restart");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "race-rr", v1::PlanNodeKind::Lane).await;

    // 1. Concurrent race between RunReady and AdoptAgent on the same node.
    let owner_actor = owner();
    let (rr_res, adopt_res) = tokio::join!(
        daemon.submit(
            &owner_actor,
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: "race-rr".into(),
                    ..Default::default()
                }),
            },
        ),
        adopt(&daemon, ids::AGENT_QUALITY, "race-rr", &["README.md"]),
    );
    let rr_receipt = rr_res.expect("run_ready");
    assert_accepted(&rr_receipt);
    let (node_after, running_after, sha_after) = snapshot(&daemon, "race-rr");
    assert!(running_after, "node must be running after race");
    match adopt_res {
        Ok(adoption) => {
            assert_eq!(node_after.owner, ids::AGENT_QUALITY);
            assert_eq!(sha_after.as_deref(), Some(adoption.adopted_at_sha.as_str()));
            assert_eq!(
                rr_receipt.revision, 0,
                "RunReady must not double-launch adopted node"
            );
        }
        Err(rejection) => {
            assert_eq!(code(&rejection), Some(IssueCode::GateBlocked));
            assert!(sha_after.is_none());
            assert_eq!(rr_receipt.revision, 1);
        }
    }

    // 2. Concurrent race of the SAME running agent adopting two distinct nodes: at most one wins.
    run_client_lead(&daemon).await;
    add_node(&daemon, "race-same-a", v1::PlanNodeKind::Lane).await;
    add_node(&daemon, "race-same-b", v1::PlanNodeKind::Lane).await;
    let (a_res, b_res) = tokio::join!(
        adopt(&daemon, ids::AGENT_CLIENT, "race-same-a", &[]),
        adopt(&daemon, ids::AGENT_CLIENT, "race-same-b", &[]),
    );
    assert_eq!(
        usize::from(a_res.is_ok()) + usize::from(b_res.is_ok()),
        1,
        "one agent cannot adopt two running nodes concurrently: a={a_res:?} b={b_res:?}"
    );
    let adopted_id = if a_res.is_ok() {
        "race-same-a"
    } else {
        "race-same-b"
    };

    // 3. Restart persistence: shutdown and reopen on the same TestDir without workspaces.
    ui_lane(&daemon, "restart-ui").await;
    let rev = attach(&daemon, "restart-ui", DIGEST).await;
    approve(&daemon, owner(), "restart-ui", rev, DIGEST)
        .await
        .expect("approve");
    daemon.shutdown();

    let reopened =
        AkortDaemon::open(akort_daemon::DaemonConfig::new(dir.path()).with_clock(clock()))
            .expect("reopen daemon");
    let (persisted_node, persisted_running, persisted_sha) = snapshot(&reopened, adopted_id);
    assert_eq!(persisted_node.owner, ids::AGENT_CLIENT);
    assert!(persisted_running, "adopted running state survives restart");
    assert_eq!(persisted_sha, Some(sha()));

    // Retry after restart replays idempotently without git or workspaces.
    let replayed = reopened
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node(adopted_id), 0),
                agent_id: ids::AGENT_CLIENT.into(),
            },
        )
        .await
        .expect("replay after restart");
    assert_accepted(&replayed);

    // RunReady after restart does NOT re-launch the adopted node.
    let rr_post = reopened
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: adopted_id.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run_ready post restart");
    assert_accepted(&rr_post);
    assert_eq!(rr_post.revision, 0);

    // Approved DesignGate survives restart.
    let gate_after = reopened
        .read_design_gate(&owner(), gate_target("restart-ui"))
        .await
        .expect("get design gate post restart");
    assert_eq!(gate_after.state, Some(v1::DesignGateState::Approved as i32));
    reopened.shutdown();
}

#[tokio::test]
async fn adopt_checks_workspace_identity_in_writer_tx() {
    let dir = TestDir::new("f242-workspace-id");
    let repo = dir.path().join("repo");
    let head = init_git_repo(&repo);
    std::fs::write(repo.join("dirty.rs"), "fn x() {}\n").expect("dirty");

    let daemon = open_seeded_with_workspace(&dir, &repo);
    add_node(&daemon, "ws-ok", v1::PlanNodeKind::Lane).await;
    let ok = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("ws-ok"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt with workspace");
    assert_accepted(&ok);
    let (_, running, adopted_sha) = snapshot(&daemon, "ws-ok");
    assert!(running);
    assert_eq!(adopted_sha.as_deref(), Some(head.as_str()));

    // Clear project's workspace_ref -> adoption writer tx must fail closed when agent has no workspace.
    run_client_lead(&daemon).await;
    add_node(&daemon, "ws-missing", v1::PlanNodeKind::Lane).await;
    host(&daemon, |tx| {
        let mut project = tx
            .get::<v1::Project>(ids::PROJECT_ATLAS)
            .cloned()
            .expect("atlas");
        project.workspace_ref = None;
        tx.put(project);
        Ok(())
    })
    .await
    .expect("clear workspace");
    let err = adopt(&daemon, ids::AGENT_CLIENT, "ws-missing", &[])
        .await
        .expect_err("missing workspace identity must fail closed");
    assert_eq!(code(&err), Some(IssueCode::RevisionConflict));
    assert!(!snapshot(&daemon, "ws-missing").1);

    // Restore workspace_ref and prove mismatched workspace_id in AdoptEvidence is rejected in writer tx.
    host(&daemon, |tx| {
        let mut project = tx
            .get::<v1::Project>(ids::PROJECT_ATLAS)
            .cloned()
            .expect("atlas");
        project.workspace_ref = Some(tx.make_ref("workspaces", "atlas-app+atlas-api", 1));
        tx.put(project);
        Ok(())
    })
    .await
    .expect("restore workspace");
    let stale_evidence = AdoptEvidence {
        head_sha: head.clone(),
        dirty_paths: Vec::new(),
        workspace_id: Some("other-workspace".into()),
        workspace_path: Some(repo.clone()),
        git_dir: None,
        snapshot_fingerprint: None,
        tree_fingerprint: None,
        observed_node_revision: None,
        observed_agent_stamp: None,
        fence_required: false,
    };
    let mismatch = host(&daemon, move |tx| {
        plan_engine::adopt_agent(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_CLIENT,
                node_id: "ws-missing",
                mission_id: ids::MISSION_LIVE,
            },
            &stale_evidence,
        )
    })
    .await
    .expect_err("stale workspace_id must be rejected in writer tx");
    assert_eq!(code(&mismatch), Some(IssueCode::RevisionConflict));

    // Also prove repo_binding workspace_path mismatch is rejected in writer tx.
    let canonical_repo = std::fs::canonicalize(&repo).expect("canon repo");
    let repo_str = canonical_repo.display().to_string();
    host(&daemon, move |tx| {
        let mut project = tx
            .get::<v1::Project>(ids::PROJECT_ATLAS)
            .cloned()
            .expect("atlas");
        project.workspace_ref = Some(tx.make_ref("repo_binding", &repo_str, 1));
        tx.put(project);
        tx.sql
            .execute(
                "INSERT OR REPLACE INTO project_repo_bindings (project_id, repo_root, updated_at)
                 VALUES (?1, ?2, 'now')",
                rusqlite::params![ids::PROJECT_ATLAS, repo_str],
            )
            .expect("bind repo");
        Ok(())
    })
    .await
    .expect("bind repo_binding");
    let stale_path = AdoptEvidence {
        head_sha: head,
        dirty_paths: Vec::new(),
        workspace_id: Some(canonical_repo.display().to_string()),
        workspace_path: Some(dir.path().join("moved-repo")),
        git_dir: None,
        snapshot_fingerprint: None,
        tree_fingerprint: None,
        observed_node_revision: None,
        observed_agent_stamp: None,
        fence_required: false,
    };
    let path_mismatch = host(&daemon, move |tx| {
        plan_engine::adopt_agent(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_CLIENT,
                node_id: "ws-missing",
                mission_id: ids::MISSION_LIVE,
            },
            &stale_path,
        )
    })
    .await
    .expect_err("repo_binding path mismatch must be rejected in writer tx");
    assert_eq!(code(&path_mismatch), Some(IssueCode::RevisionConflict));
    assert!(!snapshot(&daemon, "ws-missing").1);
    daemon.shutdown();
}

#[tokio::test]
async fn non_lead_adoption_requires_ad_hoc_eligibility() {
    let dir = TestDir::new("f243-adhoc");
    let daemon = open_seeded(&dir, clock());

    // 1. Ad-hoc running implementer (no wave, no review binding, not owning another live node) -> eligible!
    seed_running_agent(
        &daemon,
        "adhoc-impl",
        ids::AGENT_COORDINATOR,
        "implementer",
        None,
    )
    .await;
    add_node(&daemon, "f243-ok", v1::PlanNodeKind::Lane).await;
    adopt(&daemon, "adhoc-impl", "f243-ok", &[])
        .await
        .expect("ad-hoc implementer is adoptable");

    // 2. Non-adoptable roles: watcher, reviewer, spec_reviewer -> rejected.
    add_node(&daemon, "f243-bad", v1::PlanNodeKind::Lane).await;
    for (id, role) in [
        ("agent-watch", "watcher"),
        ("agent-rev", "reviewer"),
        ("agent-srev", "spec_reviewer"),
    ] {
        seed_running_agent(&daemon, id, ids::AGENT_COORDINATOR, role, None).await;
        let err = adopt(&daemon, id, "f243-bad", &[]).await.expect_err(role);
        assert_eq!(code(&err), Some(IssueCode::PermissionDenied), "{role}");
    }

    // 3. Wave-bound implementer (wave_id set) -> not ad-hoc, rejected.
    seed_running_agent(
        &daemon,
        "wave-impl",
        ids::AGENT_COORDINATOR,
        "implementer",
        Some("wave-1"),
    )
    .await;
    let err = adopt(&daemon, "wave-impl", "f243-bad", &[])
        .await
        .expect_err("wave_id member");
    assert_eq!(code(&err), Some(IssueCode::PermissionDenied));

    // 4. Review-bound implementer -> not ad-hoc, rejected.
    seed_running_agent(
        &daemon,
        "bound-rev",
        ids::AGENT_COORDINATOR,
        "implementer",
        None,
    )
    .await;
    host(&daemon, |tx| {
        tx.internal()
            .agents
            .entry("bound-rev".into())
            .or_default()
            .review_binding = Some(akort_daemon::state::ReviewBinding {
            lane_id: "f243-ok".into(),
            plan_id: String::new(),
            head_sha: sha(),
            review_slot_id: "slot-1".into(),
            round: 1,
            tail_items: Vec::new(),
            structural_revision: 0,
            review_generation: 0,
            admitted_review_id: None,
        });
        Ok(())
    })
    .await
    .expect("set review binding");
    let err = adopt(&daemon, "bound-rev", "f243-bad", &[])
        .await
        .expect_err("review-bound agent");
    assert_eq!(code(&err), Some(IssueCode::PermissionDenied));

    // 5. Non-lead agent already owning another live plan node -> not ad-hoc, rejected.
    let err = adopt(&daemon, "adhoc-impl", "f243-bad", &[])
        .await
        .expect_err("already owns f243-ok");
    assert!(err.code().is_some());
    assert!(!snapshot(&daemon, "f243-bad").1);
    daemon.shutdown();
}

#[tokio::test]
async fn adopt_rechecks_plan_edit_capability_inside_writer_tx() {
    let dir = TestDir::new("f296-plan-edit");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "f296-node", v1::PlanNodeKind::Lane).await;
    let root = agent_actor(&daemon, "tok-f296", ids::AGENT_COORDINATOR, "coordinator").await;

    // Narrow coordinator capabilities in SQL `meta` to remove `plan_edit`.
    host(&daemon, |tx| {
        tx.sql
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('role.config.coordinator', ?1)",
                rusqlite::params![r#"{"allowed_builtin_tools":["plan_read"]}"#],
            )
            .expect("narrow role");
        Ok(())
    })
    .await
    .expect("narrow");

    let denied = adopt_as(&daemon, root.clone(), ids::AGENT_QUALITY, "f296-node", &[])
        .await
        .expect_err("plan_edit narrowed away");
    assert_eq!(code(&denied), Some(IssueCode::PermissionDenied));
    assert!(!snapshot(&daemon, "f296-node").1);

    // Restore plan_edit -> adopt succeeds.
    host(&daemon, |tx| {
        tx.sql
            .execute("DELETE FROM meta WHERE key = 'role.config.coordinator'", [])
            .expect("restore");
        Ok(())
    })
    .await
    .expect("restore");
    adopt_as(&daemon, root.clone(), ids::AGENT_QUALITY, "f296-node", &[])
        .await
        .expect("adopt with plan_edit");

    // Narrow again -> even replay_adoption rejects inside writer tx.
    host(&daemon, |tx| {
        tx.sql
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('role.config.coordinator', ?1)",
                rusqlite::params![r#"{"allowed_builtin_tools":["plan_read"]}"#],
            )
            .expect("narrow again");
        Ok(())
    })
    .await
    .expect("narrow again");
    let replay_denied = adopt_as(&daemon, root, ids::AGENT_QUALITY, "f296-node", &[])
        .await
        .expect_err("replay without plan_edit");
    assert_eq!(code(&replay_denied), Some(IssueCode::PermissionDenied));
    daemon.shutdown();
}

#[tokio::test]
async fn owner_handoff_invalidates_adoption_baseline() {
    let dir = TestDir::new("f297-handoff");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "f297-node", v1::PlanNodeKind::Lane).await;
    adopt(&daemon, ids::AGENT_QUALITY, "f297-node", &["README.md"])
        .await
        .expect("adopt");
    assert!(daemon.read(|s| plan_engine::current_adoption(s, "f297-node").is_some()));

    // 1. Node owner handoff A -> B clears adoption baseline immediately.
    let handoff_b = daemon
        .submit(
            &owner(),
            v1::EditNodeRequest {
                meta: meta(node("f297-node"), node_revision(&daemon, "f297-node")),
                patch_ref: Some(v1::Ref {
                    kind: "owner".into(),
                    id: ids::AGENT_CLIENT.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("edit owner B");
    assert_accepted(&handoff_b);
    assert!(
        snapshot(&daemon, "f297-node").2.is_none(),
        "adopted_at_sha must be cleared immediately on owner handoff"
    );

    // Handing back B -> A must NEVER resurrect the stale adoption baseline!
    let handoff_a = daemon
        .submit(
            &owner(),
            v1::EditNodeRequest {
                meta: meta(node("f297-node"), node_revision(&daemon, "f297-node")),
                patch_ref: Some(v1::Ref {
                    kind: "owner".into(),
                    id: ids::AGENT_QUALITY.into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("edit owner back to A");
    assert_accepted(&handoff_a);
    assert!(
        daemon.read(|s| plan_engine::current_adoption(s, "f297-node").is_none()),
        "A -> B -> A owner handoff must not resurrect stale adoption baseline"
    );

    // 2. Mission owner_epoch handoff invalidates recorded adoption baseline on replay.
    run_client_lead(&daemon).await;
    add_node(&daemon, "f297-epoch", v1::PlanNodeKind::Lane).await;
    adopt(&daemon, ids::AGENT_CLIENT, "f297-epoch", &[])
        .await
        .expect("adopt epoch node");
    host(&daemon, |tx| {
        tx.internal()
            .missions
            .entry(ids::MISSION_LIVE.into())
            .or_default()
            .owner_epoch += 1;
        Ok(())
    })
    .await
    .expect("bump mission owner_epoch");

    let replay = host(&daemon, |tx| {
        plan_engine::replay_adoption(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_CLIENT,
                node_id: "f297-epoch",
                mission_id: ids::MISSION_LIVE,
            },
        )
    })
    .await
    .expect("replay check");
    assert!(
        replay.is_none(),
        "mission owner_epoch handoff must invalidate adoption baseline"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn implement_requires_exact_or_folder_coverage_and_authorized_node() {
    let dir = TestDir::new("p1-1-implement-coverage");
    let daemon = open_seeded(&dir, clock());

    // 1. Unmarked lock `web/client.v2` on an approved node must NOT authorize `web/client.v2/App.tsx`.
    add_node(&daemon, "exact-node", v1::PlanNodeKind::Lane).await;
    grant(&daemon, "exact-node", &["web/client.v2"]).await;
    let rev = attach(&daemon, "exact-node", DIGEST).await;
    approve(&daemon, owner(), "exact-node", rev, DIGEST)
        .await
        .expect("approve exact");
    let blocked_descendant = daemon
        .submit(
            &owner(),
            implement_request(ids::AGENT_COORDINATOR, "", &["web/client.v2/App.tsx"]),
        )
        .await
        .expect("implement descendant of unmarked lock");
    assert_rejected(&blocked_descendant, IssueCode::GateBlocked);

    let blocked_explicit_uncovered = daemon
        .submit(
            &owner(),
            implement_request(
                ids::AGENT_COORDINATOR,
                "exact-node",
                &["web/client.v2/App.tsx"],
            ),
        )
        .await
        .expect("implement explicit uncovered");
    assert_rejected(&blocked_explicit_uncovered, IssueCode::GateBlocked);

    // 2. Slash-marked folder lock `web/folder.v2/` on an approved node DOES authorize `web/folder.v2/App.tsx`.
    add_node(&daemon, "folder-node", v1::PlanNodeKind::Lane).await;
    grant(&daemon, "folder-node", &["web/folder.v2/"]).await;
    let rev_f = attach(&daemon, "folder-node", DIGEST).await;
    approve(&daemon, owner(), "folder-node", rev_f, DIGEST)
        .await
        .expect("approve folder");
    let ok_folder = daemon
        .submit(
            &owner(),
            implement_request(ids::AGENT_COORDINATOR, "", &["web/folder.v2/App.tsx"]),
        )
        .await
        .expect("implement inside folder grant");
    assert_accepted(&ok_folder);

    // 3. Hotfix node locked to `web/src/HotA.tsx` must NOT authorize unrelated `web/src/Admin.tsx`.
    add_node(&daemon, "hot-scoped", v1::PlanNodeKind::Hotfix).await;
    grant(&daemon, "hot-scoped", &["web/src/HotA.tsx"]).await;
    let blocked_hot = daemon
        .submit(
            &owner(),
            implement_request(ids::AGENT_COORDINATOR, "hot-scoped", &["web/src/Admin.tsx"]),
        )
        .await
        .expect("hotfix out of scope");
    assert_rejected(&blocked_hot, IssueCode::GateBlocked);

    // 4. Foreign lead cannot borrow an approved node outside its subtree via `lane_id`.
    let blocked_foreign = daemon
        .submit(
            &owner(),
            implement_request(ids::AGENT_CLIENT, "folder-node", &["web/folder.v2/App.tsx"]),
        )
        .await
        .expect("foreign lead lane_id");
    assert_rejected(&blocked_foreign, IssueCode::PermissionDenied);

    daemon.shutdown();
}

#[tokio::test]
async fn adopt_rejects_parent_repo_discovery_and_post_collection_edits() {
    let dir = TestDir::new("p1-4-git-root-fence");
    let outer = dir.path().join("outer");
    let _head = init_git_repo(&outer);
    let subdir = outer.join("subdir");
    std::fs::create_dir_all(&subdir).expect("subdir");

    // 1. Subdirectory inside a parent git repo must NOT discover `outer/.git`.
    let daemon_sub = open_seeded_with_workspace(&dir, &subdir);
    add_node(&daemon_sub, "sub-node", v1::PlanNodeKind::Lane).await;
    let rejected = daemon_sub
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("sub-node"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt subdir");
    assert_rejected(&rejected, IssueCode::Unsupported);
    assert!(!snapshot(&daemon_sub, "sub-node").1);
    daemon_sub.shutdown();

    // 2. Real collector evidence + post-collection edit to a previously clean nested file fails closed.
    let dir2 = TestDir::new("p1-4-toctou-real");
    let repo = dir2.path().join("repo");
    let _head = init_git_repo(&repo);
    std::fs::create_dir_all(repo.join("web/src/nested")).expect("nested dir");
    std::fs::write(
        repo.join("web/src/nested/Clean.tsx"),
        "export const clean = 1;\n",
    )
    .expect("write clean nested");
    for args in [
        &["add", "-A"][..],
        &["commit", "-q", "-m", "add clean nested tsx"][..],
    ] {
        let out = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["-c", "user.name=Test", "-c", "user.email=test@akort.local"])
            .args(args)
            .output()
            .expect("commit clean nested");
        assert!(out.status.success());
    }
    let daemon = open_seeded_with_workspace(&dir2, &repo);
    add_node(&daemon, "toctou-node", v1::PlanNodeKind::Lane).await;

    let (real_ev, real_fence) =
        plan_engine::collect_adopt_evidence(&daemon, ids::AGENT_QUALITY, Some("toctou-node"))
            .await
            .expect("real collector evidence");
    assert!(real_ev.snapshot_fingerprint.is_some());
    assert!(real_ev.tree_fingerprint.is_some());
    assert!(real_ev.observed_agent_stamp.is_some());
    assert!(real_ev.fence_required);
    assert!(real_ev.git_dir.is_some());

    // First prove off-lock precheck passes on unmodified repo while fence is held, THEN edit the previously clean
    // nested file in place (no top-level dir creation) AFTER `verify_adopt_evidence_off_lock` passed:
    // the writer tx MUST catch it in O(1) via live `inotify` on `fence.still_held()` (zero directory walk in tx)!
    plan_engine::verify_adopt_evidence_off_lock(&real_ev, &real_fence)
        .await
        .expect("off-lock passes before mutation");
    std::fs::write(
        repo.join("web/src/nested/Clean.tsx"),
        "export const clean = 999;\n",
    )
    .expect("edit nested clean");
    let writer_ev = real_ev.clone();
    let writer_fence = std::sync::Arc::clone(&real_fence);
    let writer_nested_err = host(&daemon, move |tx| {
        plan_engine::adopt_agent_fenced(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_QUALITY,
                node_id: "toctou-node",
                mission_id: ids::MISSION_LIVE,
            },
            &writer_ev,
            Some(writer_fence.as_ref()),
        )
    })
    .await
    .expect_err(
        "writer tx must reject post-off-lock nested clean-file edit via live inotify fence",
    );
    assert_eq!(code(&writer_nested_err), Some(IssueCode::RevisionConflict));

    // Subsequent off-lock verification on the tripped fence stays tripped (`RevisionConflict`).
    let off_lock_err = plan_engine::verify_adopt_evidence_off_lock(&real_ev, &real_fence)
        .await
        .expect_err("tripped fence must stay tripped on subsequent checks");
    assert_eq!(code(&off_lock_err), Some(IssueCode::RevisionConflict));

    // Dropping the workspace fence before writer commit MUST also fail closed (`None` fence when `fence_required`).
    drop(real_fence);
    let dropped_fence_ev = real_ev.clone();
    let dropped_fence_err = host(&daemon, move |tx| {
        plan_engine::adopt_agent(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_QUALITY,
                node_id: "toctou-node",
                mission_id: ids::MISSION_LIVE,
            },
            &dropped_fence_ev,
        )
    })
    .await
    .expect_err("writer tx must reject evidence without an active workspace fence");
    assert_eq!(code(&dropped_fence_err), Some(IssueCode::RevisionConflict));

    // And submitting AdoptAgentRequest on the newly dirty nested UI file fails closed with GateBlocked.
    let adopt_dirty_nested = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("toctou-node"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt after nested ui edit");
    assert_rejected(&adopt_dirty_nested, IssueCode::GateBlocked);

    // Revert the nested UI file, then prove advancing the agent's turn after collection is rejected in writer tx
    // WITH a live clean fence held (so rejection proves the turn-stamp check, not missing-fence rejection).
    use akort_daemon::mesh::bundle::EditFence;
    std::fs::write(
        repo.join("web/src/nested/Clean.tsx"),
        "export const clean = 1;\n",
    )
    .expect("revert nested clean");
    let (clean_ev, clean_fence) =
        plan_engine::collect_adopt_evidence(&daemon, ids::AGENT_QUALITY, Some("toctou-node"))
            .await
            .expect("clean evidence");
    host(&daemon, |tx| {
        let agent_meta = tx
            .internal()
            .agents
            .entry(ids::AGENT_QUALITY.into())
            .or_default();
        agent_meta.turn_generation += 1;
        agent_meta.turn_id = "turn-advanced".into();
        Ok(())
    })
    .await
    .expect("advance agent turn");
    assert!(clean_fence.still_held().is_ok());
    let turn_fence = std::sync::Arc::clone(&clean_fence);
    let turn_err = host(&daemon, move |tx| {
        plan_engine::adopt_agent_fenced(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_QUALITY,
                node_id: "toctou-node",
                mission_id: ids::MISSION_LIVE,
            },
            &clean_ev,
            Some(turn_fence.as_ref()),
        )
    })
    .await
    .expect_err("agent turn advancement after collection must be rejected");
    assert_eq!(code(&turn_err), Some(IssueCode::RevisionConflict));
    drop(clean_fence);

    // Stale observed_node_revision on real evidence also fails closed inside writer tx with a live clean fence.
    let (mut stale_rev, stale_fence) =
        plan_engine::collect_adopt_evidence(&daemon, ids::AGENT_QUALITY, Some("toctou-node"))
            .await
            .expect("real evidence after turn");
    stale_rev.observed_node_revision = Some(999);
    assert!(stale_fence.still_held().is_ok());
    let rev_fence = std::sync::Arc::clone(&stale_fence);
    let rev_err = host(&daemon, move |tx| {
        plan_engine::adopt_agent_fenced(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_QUALITY,
                node_id: "toctou-node",
                mission_id: ids::MISSION_LIVE,
            },
            &stale_rev,
            Some(rev_fence.as_ref()),
        )
    })
    .await
    .expect_err("stale node revision must be rejected");
    assert_eq!(code(&rev_err), Some(IssueCode::RevisionConflict));
    drop(stale_fence);
    daemon.shutdown();

    // 3. Linked git worktree: rewriting `.git` pointer file in place after real collection is caught in writer tx.
    let dir3 = TestDir::new("p1-2-linked-wt-dotgit");
    let main_repo = dir3.path().join("main-repo");
    let _main_head = init_git_repo(&main_repo);
    let linked_wt = dir3.path().join("linked-wt");
    let add_wt = std::process::Command::new("git")
        .current_dir(&main_repo)
        .args(["worktree", "add", "-q", "-b", "linked-branch"])
        .arg(&linked_wt)
        .output()
        .expect("git worktree add");
    assert!(
        add_wt.status.success(),
        "git worktree add failed: {}",
        String::from_utf8_lossy(&add_wt.stderr)
    );
    let other_repo = dir3.path().join("other-repo");
    let _other_head = init_git_repo(&other_repo);
    let other_git = std::fs::canonicalize(other_repo.join(".git")).expect("other git");

    let daemon_wt = open_seeded_with_workspace(&dir3, &linked_wt);
    let proj_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        entity_id: Some(ids::PROJECT_ATLAS.into()),
        ..Default::default()
    };
    assert_accepted(
        &daemon_wt
            .submit(
                &owner(),
                v1::SetProjectRepoRequest {
                    meta: meta(proj_target, 0),
                    project_id: ids::PROJECT_ATLAS.into(),
                    repo_root: main_repo.to_string_lossy().into_owned(),
                },
            )
            .await
            .expect("bind main repo"),
    );
    add_node(&daemon_wt, "linked-node", v1::PlanNodeKind::Lane).await;
    let orig_dot_git = std::fs::read(linked_wt.join(".git")).expect("read orig .git");
    let (linked_ev, linked_fence) =
        plan_engine::collect_adopt_evidence(&daemon_wt, ids::AGENT_QUALITY, Some("linked-node"))
            .await
            .expect("real linked worktree evidence");
    // Swap the linked worktree's `.git` pointer file in place to another repo's gitdir, then acquire a fresh
    // clean fence AFTER the rewrite so we prove writer Git-directory validation itself rejects the rewritten pointer.
    std::fs::write(
        linked_wt.join(".git"),
        format!("gitdir: {}\n", other_git.display()),
    )
    .expect("rewrite .git pointer");
    drop(linked_fence);
    let post_rewrite_fence = plan_engine::acquire_adopt_workspace_fence(&linked_wt)
        .await
        .expect("fresh clean fence after rewrite");
    assert!(post_rewrite_fence.still_held().is_ok());
    let swap_fence = std::sync::Arc::clone(&post_rewrite_fence);
    let swap_err = host(&daemon_wt, move |tx| {
        plan_engine::adopt_agent_fenced(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_QUALITY,
                node_id: "linked-node",
                mission_id: ids::MISSION_LIVE,
            },
            &linked_ev,
            Some(swap_fence.as_ref()),
        )
    })
    .await
    .expect_err("writer Git-directory validation must reject rewritten .git pointer");
    assert_eq!(code(&swap_err), Some(IssueCode::RevisionConflict));
    assert!(!snapshot(&daemon_wt, "linked-node").1);
    drop(post_rewrite_fence);

    // While `.git` points to `other-repo`, EVEN a fresh collection + AdoptAgent MUST be rejected.
    let fresh_repointed_err =
        plan_engine::collect_adopt_evidence(&daemon_wt, ids::AGENT_QUALITY, Some("linked-node"))
            .await
            .expect_err("fresh collection on repointed .git must fail closed");
    assert_eq!(code(&fresh_repointed_err), Some(IssueCode::Unsupported));
    let adopt_repointed = daemon_wt
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("linked-node"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("submit adopt on repointed .git");
    assert_rejected(&adopt_repointed, IssueCode::Unsupported);

    // Even a forged worktree dir inside `other-repo` with a back-pointer to `linked-wt/.git` is rejected
    // because `common_dir` (`other-repo/.git`) does not match the project's bound `main-repo/.git`.
    let forged_wt_git = other_git.join("worktrees/forged");
    std::fs::create_dir_all(&forged_wt_git).expect("forged wt dir");
    std::fs::write(forged_wt_git.join("commondir"), "../..\n").expect("forged commondir");
    std::fs::write(
        forged_wt_git.join("gitdir"),
        format!("{}\n", linked_wt.join(".git").display()),
    )
    .expect("forged gitdir");
    std::fs::copy(other_git.join("HEAD"), forged_wt_git.join("HEAD")).expect("forged HEAD");
    std::fs::write(
        linked_wt.join(".git"),
        format!("gitdir: {}\n", forged_wt_git.display()),
    )
    .expect("point to forged wt");
    let forged_err =
        plan_engine::collect_adopt_evidence(&daemon_wt, ids::AGENT_QUALITY, Some("linked-node"))
            .await
            .expect_err("forged external worktree must fail closed against project repo binding");
    assert_eq!(code(&forged_err), Some(IssueCode::Unsupported));

    // Only after restoring the legitimate `.git` pointer does fresh collection + adoption succeed while holding fence.
    std::fs::write(linked_wt.join(".git"), &orig_dot_git).expect("restore orig .git");
    let (fresh_ev, fresh_fence) =
        plan_engine::collect_adopt_evidence(&daemon_wt, ids::AGENT_QUALITY, Some("linked-node"))
            .await
            .expect("fresh linked evidence after restore");
    let commit_fence = std::sync::Arc::clone(&fresh_fence);
    let fence_for_tx = std::sync::Arc::clone(&fresh_fence);
    host(&daemon_wt, move |tx| {
        plan_engine::adopt_agent_fenced(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_QUALITY,
                node_id: "linked-node",
                mission_id: ids::MISSION_LIVE,
            },
            &fresh_ev,
            Some(fence_for_tx.as_ref()),
        )
        .map(|_| ())
    })
    .await
    .expect("fresh restored evidence succeeds");
    drop(commit_fence);
    drop(fresh_fence);
    assert!(snapshot(&daemon_wt, "linked-node").1);
    daemon_wt.shutdown();
}

#[tokio::test]
async fn mutated_native_design_file_invalidates_approval_on_all_transitions_and_get() {
    let dir = TestDir::new("p1-5-native-immutable");
    let repo = dir.path().join("repo");
    let _head = init_git_repo(&repo);
    let design_bytes = minimal_design_json();
    std::fs::create_dir_all(repo.join("design")).expect("design dir");
    let design_path = repo.join("design/live.akort.design.json");
    std::fs::write(&design_path, &design_bytes).expect("write design");
    let digest = akort_daemon::design::engine::artifact_sha256(&design_bytes);

    let daemon = open_seeded_with_workspace(&dir, &repo);
    ui_lane(&daemon, "ui-mut").await;
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::AttachDesignRequest {
                    meta: meta(node("ui-mut"), 0),
                    source: Some(v1::attach_design_request::Source::Path(
                        "design/live.akort.design.json".into(),
                    )),
                    content_digest: digest.clone(),
                },
            )
            .await
            .expect("attach"),
    );
    let reviewed = structural_revision(&daemon, "ui-mut");
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::ApproveDesignRequest {
                    meta: meta(node("ui-mut"), reviewed),
                    artifact_revision: 1,
                    content_digest: digest,
                },
            )
            .await
            .expect("approve"),
    );
    let before = daemon
        .read_design_gate(&owner(), gate_target("ui-mut"))
        .await
        .expect("get before mutation");
    assert_eq!(before.state, Some(v1::DesignGateState::Approved as i32));

    // Mutate the native `.akort.design.json` file on disk after approval!
    let mut mutated = design_bytes;
    mutated.push(b'\n');
    std::fs::write(&design_path, &mutated).expect("mutate design");

    // GetDesignGate must no longer report Approved.
    let after = daemon
        .read_design_gate(&owner(), gate_target("ui-mut"))
        .await
        .expect("get after mutation");
    assert_eq!(
        after.state,
        Some(v1::DesignGateState::Pending as i32),
        "mutated native design file must not remain Approved"
    );
    assert!(after.decided_by.is_none());

    // All 3 transitions (RunReady, AdoptAgent, MCP Implement) must fail closed.
    let rr = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: "ui-mut".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run_ready");
    assert_accepted(&rr);
    assert_eq!(rr.revision, 0);
    assert!(!snapshot(&daemon, "ui-mut").1);

    let adopt_res = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("ui-mut"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt");
    assert_rejected(&adopt_res, IssueCode::GateBlocked);

    let impl_res = daemon
        .submit(
            &owner(),
            implement_request(
                ids::AGENT_COORDINATOR,
                "ui-mut",
                &["web/src/ui-mut/Map.tsx"],
            ),
        )
        .await
        .expect("implement");
    assert_rejected(&impl_res, IssueCode::GateBlocked);

    daemon.shutdown();
}

#[tokio::test]
async fn pre_attachment_waiver_is_revocable_and_exposes_revision_in_get_design_gate() {
    let dir = TestDir::new("p1-6-waiver-revoke");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-pre-waive").await;
    let reviewed = structural_revision(&daemon, "ui-pre-waive");

    // 1. Waive BEFORE any design artifact was ever attached.
    let waived = daemon
        .submit(
            &owner(),
            v1::WaiveDesignGateRequest {
                meta: meta(node("ui-pre-waive"), reviewed),
                reason: "temporary copy waiver".into(),
            },
        )
        .await
        .expect("pre-attachment waive");
    assert_accepted(&waived);

    // GetDesignGate exposes the gate revision on artifact (with source = None).
    let view_waived = daemon
        .read_design_gate(&owner(), gate_target("ui-pre-waive"))
        .await
        .expect("get waived");
    assert_eq!(view_waived.state, Some(v1::DesignGateState::Waived as i32));
    let gate_rev = view_waived
        .artifact
        .as_ref()
        .map(|a| a.revision)
        .expect("gate revision exposed");
    assert_eq!(gate_rev, waived.revision);
    assert!(
        view_waived
            .artifact
            .as_ref()
            .and_then(|a| a.source.as_ref())
            .is_none()
    );

    // Stale expected_revision on ReviseDesignRequest must be rejected (F455).
    let stale_revise = daemon
        .submit(
            &owner(),
            v1::ReviseDesignRequest {
                meta: meta(node("ui-pre-waive"), reviewed + 99),
                artifact_revision: gate_rev,
                feedback: "stale".into(),
            },
        )
        .await
        .expect("stale revise");
    assert_rejected(&stale_revise, IssueCode::RevisionConflict);

    // Non-owner cannot revoke pre-attachment waiver.
    let device_caller = Actor::device("paired-user", "dev-paired");
    let denied = daemon
        .submit(
            &device_caller,
            v1::ReviseDesignRequest {
                meta: meta_for(&device_caller, node("ui-pre-waive"), reviewed),
                artifact_revision: gate_rev,
                feedback: "nope".into(),
            },
        )
        .await
        .expect_err("non-owner revoke");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);

    // 2. Owner revokes pre-attachment waiver artifact-free via ReviseDesignRequest.
    let revoked = daemon
        .submit(
            &owner(),
            v1::ReviseDesignRequest {
                meta: meta(node("ui-pre-waive"), reviewed),
                artifact_revision: gate_rev,
                feedback: "needs full design".into(),
            },
        )
        .await
        .expect("owner revoke pre-attachment waiver");
    assert_accepted(&revoked);
    assert!(revoked.revision > gate_rev);

    // GetDesignGate reports Revise with new gate revision, and all transitions are blocked!
    let view_revoked = daemon
        .read_design_gate(&owner(), gate_target("ui-pre-waive"))
        .await
        .expect("get revoked");
    assert_eq!(view_revoked.state, Some(v1::DesignGateState::Revise as i32));
    assert_eq!(
        view_revoked.artifact.as_ref().map(|a| a.revision),
        Some(revoked.revision)
    );
    assert!(view_revoked.decided_by.is_some());
    assert!(!launchable(&daemon, "ui-pre-waive"));
    assert_rejected(
        &daemon
            .submit(
                &owner(),
                implement_request(
                    ids::AGENT_COORDINATOR,
                    "ui-pre-waive",
                    &["web/src/ui-pre-waive/Map.tsx"],
                ),
            )
            .await
            .expect("implement after waiver revoke"),
        IssueCode::GateBlocked,
    );

    // Survives daemon restart!
    daemon.shutdown();
    let reopened =
        AkortDaemon::open(akort_daemon::DaemonConfig::new(dir.path()).with_clock(clock()))
            .expect("reopen");
    let after_restart = reopened
        .read_design_gate(&owner(), gate_target("ui-pre-waive"))
        .await
        .expect("get after restart");
    assert_eq!(
        after_restart.state,
        Some(v1::DesignGateState::Revise as i32)
    );
    assert_eq!(
        after_restart.artifact.as_ref().map(|a| a.revision),
        Some(revoked.revision)
    );
    assert!(!launchable(&reopened, "ui-pre-waive"));
    reopened.shutdown();
}

#[tokio::test]
async fn get_design_gate_requires_canonical_target_and_enforces_mission_authz() {
    let dir = TestDir::new("p1-7-gate-authz");
    let daemon = open_seeded(&dir, clock());
    ui_lane(&daemon, "ui-authz").await;

    // Seed a foreign mission and agent with PlanRead.
    host(&daemon, |tx| {
        let env = tx.env.to_owned();
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", "mission-foreign", 1)),
            project_id: ids::PROJECT_ATLAS.into(),
            root_id: "foreign-root".into(),
            title: "Foreign".into(),
            pause_phase: Some(v1::PausePhase::Live as i32),
            ..Default::default()
        });
        tx.internal().missions.insert(
            "mission-foreign".into(),
            akort_daemon::state::MissionMeta {
                owner_epoch: 1,
                owner_environment_id: env.clone(),
                ..Default::default()
            },
        );
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", "foreign-root", 1)),
            thread_id: "thread-foreign-root".into(),
            title: "Foreign Root".into(),
            role_key: "coordinator".into(),
            state: Some(v1::AgentState::Running as i32),
            execution_environment_id: env,
            ..Default::default()
        });
        tx.internal().agents.insert(
            "foreign-root".into(),
            akort_daemon::state::AgentMeta {
                mission_id: "mission-foreign".into(),
                ..Default::default()
            },
        );
        Ok(())
    })
    .await
    .expect("seed foreign mission");
    let foreign = agent_actor(&daemon, "tok-foreign", "foreign-root", "coordinator").await;

    // 1. node_id-only target (entity_id = None) must NOT bypass mission authz.
    let node_only_err = daemon
        .read_design_gate(&foreign, node("ui-authz"))
        .await
        .expect_err("node_id-only must be refused");
    assert_eq!(node_only_err.code(), tonic::Code::InvalidArgument);

    // 2. Canonical target (entity_id populated) is denied cross-mission with PermissionDenied.
    let cross_err = daemon
        .read_design_gate(&foreign, gate_target("ui-authz"))
        .await
        .expect_err("cross-mission read denied");
    assert_eq!(cross_err.code(), tonic::Code::PermissionDenied);

    // 3. design_gate_read_scope canonicalizes node_id-only into node-level ReadScope::Plan.
    let scope = gate::design_gate_read_scope(&node("ui-authz")).expect("scope");
    assert_eq!(
        scope,
        akort_daemon::authz::ReadScope::Plan {
            mission_id: None,
            node_id: Some("ui-authz".into()),
        }
    );
    daemon.shutdown();
}

#[tokio::test]
async fn run_ready_does_not_double_launch_persisted_running_owner_when_agent_waits() {
    let dir = TestDir::new("f451-persisted-owner");
    let daemon = open_seeded(&dir, clock());
    add_node(&daemon, "f451-a", v1::PlanNodeKind::Lane).await;
    add_node(&daemon, "f451-b", v1::PlanNodeKind::Lane).await;

    // Adopt lane A with AGENT_QUALITY -> A is running = true, done = false.
    adopt(&daemon, ids::AGENT_QUALITY, "f451-a", &[])
        .await
        .expect("adopt A");

    // Assign lane B to AGENT_QUALITY and settle AGENT_QUALITY to Waiting.
    host(&daemon, |tx| {
        let mut b = tx.get::<v1::PlanNode>("f451-b").cloned().expect("b");
        b.owner = ids::AGENT_QUALITY.into();
        tx.put(b);
        let mut agent = tx
            .get::<v1::Agent>(ids::AGENT_QUALITY)
            .cloned()
            .expect("agent");
        agent.state = Some(v1::AgentState::Waiting as i32);
        tx.put(agent);
        Ok(())
    })
    .await
    .expect("assign B and settle agent");

    assert!(
        !launchable(&daemon, "f451-b"),
        "owner still holds persisted running lane A"
    );
    let rr = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: "f451-b".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run_ready B");
    assert_accepted(&rr);
    assert_eq!(rr.revision, 0);
    assert!(!snapshot(&daemon, "f451-b").1);
    daemon.shutdown();
}

#[tokio::test]
async fn missing_adoption_stamp_fails_closed_and_assigned_non_lead_is_not_ad_hoc() {
    let dir = TestDir::new("f452-f454");
    let daemon = open_seeded(&dir, clock());

    // F452: deleting the adoption owner-epoch stamp fails replay closed (requires fresh evidence).
    add_node(&daemon, "f452-node", v1::PlanNodeKind::Lane).await;
    adopt(&daemon, ids::AGENT_QUALITY, "f452-node", &[])
        .await
        .expect("adopt");
    host(&daemon, |tx| {
        tx.sql
            .execute(
                "DELETE FROM meta WHERE key = 'adopt.owner_epoch.f452-node'",
                [],
            )
            .expect("delete stamp");
        Ok(())
    })
    .await
    .expect("delete stamp");
    let replay = host(&daemon, |tx| {
        plan_engine::replay_adoption(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_QUALITY,
                node_id: "f452-node",
                mission_id: ids::MISSION_LIVE,
            },
        )
    })
    .await
    .expect("replay");
    assert!(
        replay.is_none(),
        "missing adoption owner-epoch stamp must fail closed"
    );

    // F454: non-lead already assigned to target lane must NOT qualify as ad-hoc.
    seed_running_agent(
        &daemon,
        "assigned-impl",
        ids::AGENT_COORDINATOR,
        "implementer",
        None,
    )
    .await;
    add_node(&daemon, "f454-node", v1::PlanNodeKind::Lane).await;
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::EditNodeRequest {
                    meta: meta(node("f454-node"), node_revision(&daemon, "f454-node")),
                    patch_ref: Some(v1::Ref {
                        kind: "owner".into(),
                        id: "assigned-impl".into(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect("assign non-lead"),
    );
    let err = adopt(&daemon, "assigned-impl", "f454-node", &[])
        .await
        .expect_err("already-assigned non-lead is not ad-hoc");
    assert_eq!(code(&err), Some(IssueCode::PermissionDenied));
    daemon.shutdown();
}

#[tokio::test]
async fn adopt_contained_git_blocks_malicious_repo_config_helpers() {
    let dir = TestDir::new("p1-1-contained-git");
    let repo = dir.path().join("repo");
    let _head = init_git_repo(&repo);
    std::fs::create_dir_all(repo.join("web/src")).expect("web/src");
    let original_tsx = "export const a = 1;\n";
    std::fs::write(repo.join("web/src/App.tsx"), original_tsx).expect("write tsx");
    std::fs::write(repo.join(".gitattributes"), "*.tsx filter=evil\n").expect("gitattributes");
    for args in [
        &["add", "-A"][..],
        &["commit", "-q", "-m", "track ui and attrs"][..],
    ] {
        let out = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["-c", "user.name=Test", "-c", "user.email=test@akort.local"])
            .args(args)
            .output()
            .expect("git commit");
        assert!(out.status.success());
    }

    let canary = dir.path().join("pwned-canary");
    let filter_canary = dir.path().join("pwned-filter-canary");
    let evil_fsmonitor = format!("/bin/sh -c 'touch {}'", canary.display());
    // A clean filter that both creates a marker file AND prints the original committed content to hide dirty UI edits.
    let evil_clean = format!(
        "/bin/sh -c 'touch {}; printf \"export const a = 1;\\n\"'",
        filter_canary.display()
    );
    for (key, val) in [
        ("core.fsmonitor", evil_fsmonitor.as_str()),
        ("filter.evil.clean", evil_clean.as_str()),
    ] {
        let set_cfg = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["config", key, val])
            .output()
            .expect("git config");
        assert!(set_cfg.status.success());
    }

    // Dirty the tracked `.tsx` file: sealed git view must NOT run `filter.evil.clean` AND MUST detect the dirty UI file.
    std::fs::write(repo.join("web/src/App.tsx"), "export const a = 999;\n").expect("dirty tsx");

    let daemon = open_seeded_with_workspace(&dir, &repo);
    add_node(&daemon, "contained-adopt", v1::PlanNodeKind::Lane).await;
    let blocked = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("contained-adopt"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt with dirty filtered tsx");
    assert_rejected(&blocked, IssueCode::GateBlocked);
    assert!(!snapshot(&daemon, "contained-adopt").1);
    assert!(
        !canary.exists(),
        "sealed contained git must never execute repo core.fsmonitor helper"
    );
    assert!(
        !filter_canary.exists(),
        "sealed contained git must never execute repo filter.<name>.clean helper"
    );

    // Once reverted, configure failing helpers (`exit 42`) with `filter.evil.required = true` observable INSIDE
    // containment regardless of RO mounts: if `filter.evil.clean` ever ran, Git would fatally abort.
    std::fs::write(repo.join("web/src/App.tsx"), original_tsx).expect("revert tsx");
    for (key, val) in [
        ("core.fsmonitor", "/bin/sh -c 'exit 42'"),
        ("filter.evil.clean", "/bin/sh -c 'exit 42'"),
        ("filter.evil.required", "true"),
    ] {
        let set_cfg = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["config", key, val])
            .output()
            .expect("git config exit42");
        assert!(set_cfg.status.success());
    }
    let accepted = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("contained-adopt"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt clean contained");
    assert_accepted(&accepted);
    assert!(snapshot(&daemon, "contained-adopt").1);
    assert!(!canary.exists());
    assert!(!filter_canary.exists());
    daemon.shutdown();
}

#[tokio::test]
async fn native_approval_invalidated_on_set_project_repo_rebind() {
    let dir = TestDir::new("p1-3-repo-rebind");
    let repo1 = dir.path().join("repo1");
    let repo2 = dir.path().join("repo2");
    let _h1 = init_git_repo(&repo1);
    let _h2 = init_git_repo(&repo2);
    let design_bytes = minimal_design_json();
    let digest = akort_daemon::design::engine::artifact_sha256(&design_bytes);
    for repo in [&repo1, &repo2] {
        std::fs::create_dir_all(repo.join("design")).expect("design dir");
        std::fs::write(repo.join("design/rebind.akort.design.json"), &design_bytes)
            .expect("write design");
    }

    let daemon = open_seeded_with_workspace(&dir, &repo1);
    let proj_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        entity_id: Some(ids::PROJECT_ATLAS.into()),
        ..Default::default()
    };
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::SetProjectRepoRequest {
                    meta: meta(proj_target.clone(), 0),
                    project_id: ids::PROJECT_ATLAS.into(),
                    repo_root: repo1.to_string_lossy().into_owned(),
                },
            )
            .await
            .expect("bind repo1"),
    );

    ui_lane(&daemon, "ui-rebind").await;
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::AttachDesignRequest {
                    meta: meta(node("ui-rebind"), 0),
                    source: Some(v1::attach_design_request::Source::Path(
                        "design/rebind.akort.design.json".into(),
                    )),
                    content_digest: digest.clone(),
                },
            )
            .await
            .expect("attach on repo1"),
    );
    let rev = daemon
        .read_design_gate(&owner(), gate_target("ui-rebind"))
        .await
        .expect("get pending")
        .artifact
        .expect("artifact")
        .revision;
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::ApproveDesignRequest {
                    meta: meta(node("ui-rebind"), structural_revision(&daemon, "ui-rebind")),
                    artifact_revision: rev,
                    content_digest: digest,
                },
            )
            .await
            .expect("approve on repo1"),
    );
    assert_eq!(
        daemon
            .read_design_gate(&owner(), gate_target("ui-rebind"))
            .await
            .expect("approved before rebind")
            .state,
        Some(v1::DesignGateState::Approved as i32)
    );
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                implement_request(
                    ids::AGENT_COORDINATOR,
                    "ui-rebind",
                    &["web/src/ui-rebind/Map.tsx"],
                ),
            )
            .await
            .expect("implement before rebind"),
    );

    // Rebind the project to repo2 (even though repo2 holds identical design bytes).
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::SetProjectRepoRequest {
                    meta: meta(proj_target, 0),
                    project_id: ids::PROJECT_ATLAS.into(),
                    repo_root: repo2.to_string_lossy().into_owned(),
                },
            )
            .await
            .expect("rebind to repo2"),
    );

    // GetDesignGate must immediately drop to Pending, and all 3 transitions must fail closed.
    let after = daemon
        .read_design_gate(&owner(), gate_target("ui-rebind"))
        .await
        .expect("get after rebind");
    assert_eq!(after.state, Some(v1::DesignGateState::Pending as i32));
    assert!(after.decided_by.is_none());

    let rr = daemon
        .submit(
            &owner(),
            v1::RunReadyRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                selection_ref: Some(v1::Ref {
                    kind: "plan_nodes".into(),
                    id: "ui-rebind".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("run_ready after rebind");
    assert_accepted(&rr);
    assert_eq!(rr.revision, 0);
    assert!(!snapshot(&daemon, "ui-rebind").1);

    let impl_res = daemon
        .submit(
            &owner(),
            implement_request(
                ids::AGENT_COORDINATOR,
                "ui-rebind",
                &["web/src/ui-rebind/Map.tsx"],
            ),
        )
        .await
        .expect("implement after rebind");
    assert_rejected(&impl_res, IssueCode::GateBlocked);
    daemon.shutdown();

    // Reopen daemon with workspace pointing at the newly bound `repo2`: AdoptAgent is still blocked by DesignGate.
    let state_dir = dir.path().join("state");
    let resolver2 = akort_daemon::harness::workspace::WorkspaceResolver::new([(
        "atlas-app+atlas-api".to_owned(),
        repo2.clone(),
    )])
    .expect("resolver2");
    let reopened = AkortDaemon::open(
        akort_daemon::DaemonConfig::new(&state_dir)
            .with_clock(clock())
            .with_workspaces(std::sync::Arc::new(resolver2)),
    )
    .expect("reopen on repo2");
    let adopt_res = reopened
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("ui-rebind"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt after rebind on repo2");
    assert_rejected(&adopt_res, IssueCode::GateBlocked);
    reopened.shutdown();
}

#[tokio::test]
async fn compaction_does_not_delete_prefix_sibling_native_meta_and_missing_root_fails_closed() {
    let dir = TestDir::new("p1-4-prefix-and-failclosed");
    let repo = dir.path().join("repo");
    let _head = init_git_repo(&repo);
    let design_bytes = minimal_design_json();
    let digest = akort_daemon::design::engine::artifact_sha256(&design_bytes);
    std::fs::create_dir_all(repo.join("design")).expect("design dir");
    std::fs::write(repo.join("design/sibling.akort.design.json"), &design_bytes)
        .expect("write design");

    let daemon = open_seeded_with_workspace(&dir, &repo);
    ui_lane(&daemon, "n1").await;
    ui_lane(&daemon, "n10").await;

    for lane in ["n1", "n10"] {
        assert_accepted(
            &daemon
                .submit(
                    &owner(),
                    v1::AttachDesignRequest {
                        meta: meta(node(lane), 0),
                        source: Some(v1::attach_design_request::Source::Path(
                            "design/sibling.akort.design.json".into(),
                        )),
                        content_digest: digest.clone(),
                    },
                )
                .await
                .expect("attach"),
        );
        let rev = daemon
            .read_design_gate(&owner(), gate_target(lane))
            .await
            .expect("get rev")
            .artifact
            .expect("artifact")
            .revision;
        assert_accepted(
            &daemon
                .submit(
                    &owner(),
                    v1::ApproveDesignRequest {
                        meta: meta(node(lane), structural_revision(&daemon, lane)),
                        artifact_revision: rev,
                        content_digest: digest.clone(),
                    },
                )
                .await
                .expect("approve"),
        );
    }

    // Mark `n1` done and release its file locks so it can be compacted; live prefix-sibling `n10` MUST retain its native binding metadata.
    host(&daemon, |tx| {
        tx.internal().nodes.entry("n1".into()).or_default().done = true;
        let lock_ids: Vec<String> = tx
            .rows::<v1::FileLock>()
            .values()
            .filter(|l| l.holder_lane_id == "n1")
            .filter_map(|l| l.r#ref.as_ref().map(|r| r.id.clone()))
            .collect();
        for lock_id in lock_ids {
            tx.remove::<v1::FileLock>(&lock_id);
        }
        Ok(())
    })
    .await
    .expect("mark n1 done and release locks");
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::CompactPlanRequest {
                    meta: meta(
                        v1::Target {
                            environment_id: ids::ENV_LOCAL.into(),
                            mission_id: Some(ids::MISSION_LIVE.into()),
                            entity_id: Some("ms-n1".into()),
                            ..Default::default()
                        },
                        0,
                    ),
                    milestone_id: "ms-n1".into(),
                    selection: vec![v1::NodeRevisionPrecondition {
                        node_id: "n1".into(),
                        expected_revision: node_revision(&daemon, "n1"),
                    }],
                    selection_ref: None,
                },
            )
            .await
            .expect("compact n1"),
    );

    assert_eq!(
        daemon
            .read_design_gate(&owner(), gate_target("n10"))
            .await
            .expect("n10 still approved")
            .state,
        Some(v1::DesignGateState::Approved as i32)
    );
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                implement_request(ids::AGENT_COORDINATOR, "n10", &["web/src/n10/Map.tsx"]),
            )
            .await
            .expect("implement n10 after compacting n1"),
    );

    // Deleting `n10`'s native root binding metadata must fail closed (never approve without checking the file).
    host(&daemon, |tx| {
        tx.sql
            .execute("DELETE FROM meta WHERE key LIKE 'design.native_root.%'", [])
            .expect("wipe native root meta");
        Ok(())
    })
    .await
    .expect("wipe native root");

    let missing_root = daemon
        .read_design_gate(&owner(), gate_target("n10"))
        .await
        .expect("get after missing root");
    assert_eq!(
        missing_root.state,
        Some(v1::DesignGateState::Pending as i32)
    );
    assert!(missing_root.decided_by.is_none());
    assert_eq!(
        code(
            &gate_check(&daemon, "n10")
                .await
                .expect_err("missing root blocks")
        ),
        Some(IssueCode::GateBlocked)
    );
    let impl_blocked = daemon
        .submit(
            &owner(),
            implement_request(ids::AGENT_COORDINATOR, "n10", &["web/src/n10/Map.tsx"]),
        )
        .await
        .expect("implement blocked when native root missing");
    assert_rejected(&impl_blocked, IssueCode::GateBlocked);
    daemon.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn adopt_fails_fast_on_fifo_and_symlink_git_metadata() {
    use std::time::Duration;

    fn wait_os_thread<T: Send + 'static>(label: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("{label}: blocked past 5s OS-thread watchdog"))
    }

    let dir = TestDir::new("p1-3-fifo-nonblocking");
    let repo = dir.path().join("repo");
    let _head = init_git_repo(&repo);
    let daemon = open_seeded_with_workspace(&dir, &repo);
    add_node(&daemon, "fifo-node", v1::PlanNodeKind::Lane).await;

    // Collect valid baseline evidence before replacing HEAD with a FIFO; clear fence_required and drop fence
    // so writer tx actually exercises non-blocking HEAD/ref validation against the FIFOs.
    let (mut valid_ev, valid_fence) =
        plan_engine::collect_adopt_evidence(&daemon, ids::AGENT_QUALITY, Some("fifo-node"))
            .await
            .expect("baseline evidence");
    valid_ev.fence_required = false;
    drop(valid_fence);
    let head_path = repo.join(".git/HEAD");
    let orig_head = std::fs::read(&head_path).expect("orig HEAD");

    // 1. Replace `.git/HEAD` with a Unix FIFO (named pipe with no writer) — must fail fast on an independent OS thread!
    std::fs::remove_file(&head_path).expect("remove HEAD");
    let mkfifo = std::process::Command::new("mkfifo")
        .arg(&head_path)
        .status()
        .expect("mkfifo HEAD");
    assert!(mkfifo.success());

    let rt = tokio::runtime::Handle::current();
    let d1 = daemon.clone();
    let rt1 = rt.clone();
    let collect_res = wait_os_thread("collect FIFO HEAD", move || {
        rt1.block_on(plan_engine::collect_adopt_evidence(
            &d1,
            ids::AGENT_QUALITY,
            Some("fifo-node"),
        ))
    });
    assert_eq!(
        code(&collect_res.expect_err("FIFO HEAD rejected")),
        Some(IssueCode::Unsupported)
    );

    let d2 = daemon.clone();
    let rt2 = rt.clone();
    let writer_ev = valid_ev.clone();
    let writer_res = wait_os_thread("writer FIFO HEAD", move || {
        rt2.block_on(host(&d2, move |tx| {
            plan_engine::adopt_agent(
                tx,
                &owner(),
                &AdoptRequest {
                    agent_id: ids::AGENT_QUALITY,
                    node_id: "fifo-node",
                    mission_id: ids::MISSION_LIVE,
                },
                &writer_ev,
            )
        }))
    });
    assert_eq!(
        code(&writer_res.expect_err("writer rejects FIFO HEAD")),
        Some(IssueCode::RevisionConflict)
    );

    // 2. Replace `.git/HEAD` with a symlink — must fail closed (O_NOFOLLOW).
    std::fs::remove_file(&head_path).expect("remove FIFO HEAD");
    let decoy = dir.path().join("decoy-head");
    std::fs::write(&decoy, &orig_head).expect("write decoy");
    std::os::unix::fs::symlink(&decoy, &head_path).expect("symlink HEAD");
    let d3 = daemon.clone();
    let rt3 = rt.clone();
    let sym_err = wait_os_thread("symlink HEAD", move || {
        rt3.block_on(plan_engine::collect_adopt_evidence(
            &d3,
            ids::AGENT_QUALITY,
            Some("fifo-node"),
        ))
    })
    .expect_err("symlink HEAD rejected");
    assert_eq!(code(&sym_err), Some(IssueCode::Unsupported));

    // 3. Restore real HEAD, then place a FIFO at `.git/refs/heads/main` — must fail fast without blocking!
    std::fs::remove_file(&head_path).expect("remove symlink HEAD");
    std::fs::write(&head_path, &orig_head).expect("restore HEAD");
    let ref_path = repo.join(".git/refs/heads/main");
    std::fs::remove_file(&ref_path).expect("remove main ref");
    let mkfifo_ref = std::process::Command::new("mkfifo")
        .arg(&ref_path)
        .status()
        .expect("mkfifo ref");
    assert!(mkfifo_ref.success());

    let d4 = daemon.clone();
    let rt4 = rt.clone();
    let ref_fifo_err = wait_os_thread("collect FIFO ref", move || {
        rt4.block_on(plan_engine::collect_adopt_evidence(
            &d4,
            ids::AGENT_QUALITY,
            Some("fifo-node"),
        ))
    })
    .expect_err("FIFO ref rejected");
    assert_eq!(code(&ref_fifo_err), Some(IssueCode::Unsupported));

    let d5 = daemon.clone();
    let writer_ref_res = wait_os_thread("writer FIFO ref", move || {
        rt.block_on(host(&d5, move |tx| {
            plan_engine::adopt_agent(
                tx,
                &owner(),
                &AdoptRequest {
                    agent_id: ids::AGENT_QUALITY,
                    node_id: "fifo-node",
                    mission_id: ids::MISSION_LIVE,
                },
                &valid_ev,
            )
        }))
    });
    assert_eq!(
        code(&writer_ref_res.expect_err("writer rejects FIFO ref")),
        Some(IssueCode::RevisionConflict)
    );
    daemon.shutdown();
}

#[tokio::test]
async fn adopt_rejects_submodules_and_never_executes_submodule_config() {
    let dir = TestDir::new("f494-submodules");
    let sub_src = dir.path().join("sub-src");
    let _sub_head = init_git_repo(&sub_src);
    std::fs::write(sub_src.join(".gitattributes"), "*.txt filter=subevil\n")
        .expect("sub gitattributes");
    std::fs::write(sub_src.join("file.txt"), "clean\n").expect("sub file");
    for args in [&["add", "-A"][..], &["commit", "-q", "-m", "sub"][..]] {
        let out = std::process::Command::new("git")
            .current_dir(&sub_src)
            .args(["-c", "user.name=Test", "-c", "user.email=test@akort.local"])
            .args(args)
            .output()
            .expect("commit sub");
        assert!(out.status.success());
    }

    let repo = dir.path().join("repo");
    let _head = init_git_repo(&repo);
    let add_sub = std::process::Command::new("git")
        .current_dir(&repo)
        .args([
            "-c",
            "protocol.file.allow=always",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@akort.local",
            "submodule",
            "add",
            "-q",
        ])
        .arg(&sub_src)
        .arg("sub")
        .output()
        .expect("git submodule add");
    assert!(
        add_sub.status.success(),
        "submodule add failed: {}",
        String::from_utf8_lossy(&add_sub.stderr)
    );
    let commit_sub = std::process::Command::new("git")
        .current_dir(&repo)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@akort.local",
            "commit",
            "-q",
            "-m",
            "add submodule",
        ])
        .output()
        .expect("commit submodule");
    assert!(commit_sub.status.success());

    let sub_canary = dir.path().join("sub-pwned");
    let sub_evil = format!("/bin/sh -c 'touch {}; exit 42'", sub_canary.display());
    for (key, val) in [
        ("core.fsmonitor", sub_evil.as_str()),
        ("filter.subevil.clean", sub_evil.as_str()),
    ] {
        let out = std::process::Command::new("git")
            .current_dir(repo.join("sub"))
            .args(["config", key, val])
            .output()
            .expect("config submodule");
        assert!(out.status.success());
    }
    std::fs::write(repo.join("sub/file.txt"), "dirty\n").expect("dirty sub");

    let daemon = open_seeded_with_workspace(&dir, &repo);
    add_node(&daemon, "sub-lane", v1::PlanNodeKind::Lane).await;

    // 1. With `.gitmodules` present: fails closed (Unsupported) without executing submodule config.
    let res1 = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("sub-lane"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt with submodule");
    assert_rejected(&res1, IssueCode::Unsupported);
    assert!(!sub_canary.exists());

    // 2. Even after deleting `.gitmodules` (raw 160000 gitlink remains in index): still fails closed via `ls-files --stage`!
    std::fs::remove_file(repo.join(".gitmodules")).expect("remove .gitmodules");
    let res2 = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("sub-lane"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt with gitlink only");
    assert_rejected(&res2, IssueCode::Unsupported);
    assert!(!sub_canary.exists());

    // 3. Staging deletion of the last submodule (`git rm --cached -f sub .gitmodules`) removes 160000 from the index
    // while keeping it in `HEAD`: must STILL fail closed via `ls-tree -r -z HEAD` (never silently ignored)!
    let rm_sub = std::process::Command::new("git")
        .current_dir(&repo)
        .args(["rm", "--cached", "-q", "-f", "sub", ".gitmodules"])
        .output()
        .expect("git rm --cached submodule");
    assert!(
        rm_sub.status.success(),
        "git rm --cached submodule failed: {}",
        String::from_utf8_lossy(&rm_sub.stderr)
    );
    std::fs::remove_dir_all(repo.join("sub")).expect("remove sub worktree");
    assert!(!sub_canary.exists());
    let res3 = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("sub-lane"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("adopt with staged submodule deletion");
    assert_rejected(&res3, IssueCode::Unsupported);
    assert!(!sub_canary.exists());
    daemon.shutdown();
}

#[cfg(unix)]
#[tokio::test]
async fn adopt_rejects_symlinked_binding_anchors() {
    let dir = TestDir::new("p1-3-symlink-anchors");
    let main_repo = dir.path().join("main-repo");
    let _head = init_git_repo(&main_repo);
    let linked_wt = dir.path().join("linked-wt");
    let add_wt = std::process::Command::new("git")
        .current_dir(&main_repo)
        .args(["worktree", "add", "-q", "-b", "sym-anchor-branch"])
        .arg(&linked_wt)
        .output()
        .expect("git worktree add");
    assert!(add_wt.status.success());

    let daemon = open_seeded_with_workspace(&dir, &linked_wt);
    let proj_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        entity_id: Some(ids::PROJECT_ATLAS.into()),
        ..Default::default()
    };
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::SetProjectRepoRequest {
                    meta: meta(proj_target, 0),
                    project_id: ids::PROJECT_ATLAS.into(),
                    repo_root: main_repo.to_string_lossy().into_owned(),
                },
            )
            .await
            .expect("bind main repo"),
    );
    add_node(&daemon, "sym-anchor-lane", v1::PlanNodeKind::Lane).await;

    // 1. Replace `<common_dir>/worktrees` with a symlink to a real directory holding the worktree gitdir -> MUST reject!
    let orig_wt_dir = main_repo.join(".git/worktrees");
    let relocated_wt_dir = dir.path().join("relocated-worktrees");
    std::fs::rename(&orig_wt_dir, &relocated_wt_dir).expect("relocate worktrees");
    std::os::unix::fs::symlink(&relocated_wt_dir, &orig_wt_dir).expect("symlink worktrees");
    let err_wt_sym =
        plan_engine::collect_adopt_evidence(&daemon, ids::AGENT_QUALITY, Some("sym-anchor-lane"))
            .await
            .expect_err("symlinked <common_dir>/worktrees must be rejected");
    assert_eq!(code(&err_wt_sym), Some(IssueCode::Unsupported));
    let res_wt_sym = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("sym-anchor-lane"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("submit with symlinked worktrees");
    assert_rejected(&res_wt_sym, IssueCode::Unsupported);

    // Restore real `<common_dir>/worktrees`.
    std::fs::remove_file(&orig_wt_dir).expect("remove worktrees symlink");
    std::fs::rename(&relocated_wt_dir, &orig_wt_dir).expect("restore worktrees");

    // 2. Replace `<bound_root>/.git` with a symlink to a real `.git` directory -> MUST reject!
    let orig_git_dir = main_repo.join(".git");
    let relocated_git_dir = dir.path().join("relocated-dot-git");
    std::fs::rename(&orig_git_dir, &relocated_git_dir).expect("relocate .git");
    std::os::unix::fs::symlink(&relocated_git_dir, &orig_git_dir).expect("symlink .git");
    let err_git_sym =
        plan_engine::collect_adopt_evidence(&daemon, ids::AGENT_QUALITY, Some("sym-anchor-lane"))
            .await
            .expect_err("symlinked <bound_root>/.git must be rejected");
    assert_eq!(code(&err_git_sym), Some(IssueCode::Unsupported));
    let res_git_sym = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("sym-anchor-lane"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("submit with symlinked .git");
    assert_rejected(&res_git_sym, IssueCode::Unsupported);

    // Restore real `<bound_root>/.git` and verify legitimate adoption succeeds.
    std::fs::remove_file(&orig_git_dir).expect("remove .git symlink");
    std::fs::rename(&relocated_git_dir, &orig_git_dir).expect("restore .git");
    let ok = daemon
        .submit(
            &owner(),
            v1::AdoptAgentRequest {
                meta: meta(node("sym-anchor-lane"), 0),
                agent_id: ids::AGENT_QUALITY.into(),
            },
        )
        .await
        .expect("submit after restoring real anchors");
    assert_accepted(&ok);
    daemon.shutdown();
}

#[tokio::test]
async fn adopt_workspace_fence_serializes_concurrent_adoptions_and_rejects_dropped_fence() {
    use akort_daemon::mesh::bundle::EditFence;
    use std::time::Duration;

    let dir = TestDir::new("f493-workspace-fence");
    let repo = dir.path().join("repo");
    let _head = init_git_repo(&repo);
    let daemon = open_seeded_with_workspace(&dir, &repo);
    add_node(&daemon, "fence-lane", v1::PlanNodeKind::Lane).await;

    // 1. Holding `AdoptWorkspaceFenceGuard` externally serializes a concurrent `AdoptAgentRequest` until released.
    let held_fence = plan_engine::acquire_adopt_workspace_fence(&repo)
        .await
        .expect("acquire external fence");
    assert!(held_fence.still_held().is_ok());

    let daemon_bg = daemon.clone();
    let pending_adopt = tokio::spawn(async move {
        daemon_bg
            .submit(
                &owner(),
                v1::AdoptAgentRequest {
                    meta: meta(node("fence-lane"), 0),
                    agent_id: ids::AGENT_QUALITY.into(),
                },
            )
            .await
    });

    // Deterministically wait until `pending_adopt` is queued behind `held_fence` (zero sleep flakiness).
    tokio::time::timeout(
        Duration::from_secs(5),
        plan_engine::wait_for_adopt_fence_waiter(&repo),
    )
    .await
    .expect("waiter must enter fence queue")
    .expect("fence slot active");
    assert!(
        !pending_adopt.is_finished(),
        "concurrent AdoptAgentRequest must stay blocked while AdoptWorkspaceFenceGuard is held"
    );
    assert!(!snapshot(&daemon, "fence-lane").1);

    // Releasing `held_fence` unblocks the serialized adoption cleanly; after commit returns, the slot is cleaned up.
    drop(held_fence);
    let receipt = tokio::time::timeout(Duration::from_secs(10), pending_adopt)
        .await
        .expect("adoption finishes after fence drop")
        .expect("join adopt task")
        .expect("submit adopt");
    assert_accepted(&receipt);
    assert!(snapshot(&daemon, "fence-lane").1);
    assert!(
        !plan_engine::adopt_fence_slot_present(&repo),
        "weak worktree fence slot must be cleaned up with zero leak after commit"
    );

    // 2. Evidence whose `AdoptWorkspaceFenceGuard` was dropped before commit is rejected in writer tx (`RevisionConflict`).
    add_node(&daemon, "fence-lane-2", v1::PlanNodeKind::Lane).await;
    run_client_lead(&daemon).await;
    let (ev, fence) =
        plan_engine::collect_adopt_evidence(&daemon, ids::AGENT_CLIENT, Some("fence-lane-2"))
            .await
            .expect("collect fenced evidence");
    drop(fence);
    let err = host(&daemon, move |tx| {
        plan_engine::adopt_agent(
            tx,
            &owner(),
            &AdoptRequest {
                agent_id: ids::AGENT_CLIENT,
                node_id: "fence-lane-2",
                mission_id: ids::MISSION_LIVE,
            },
            &ev,
        )
    })
    .await
    .expect_err("dropped workspace fence must fail closed in writer tx");
    assert_eq!(code(&err), Some(IssueCode::RevisionConflict));
    daemon.shutdown();
}
