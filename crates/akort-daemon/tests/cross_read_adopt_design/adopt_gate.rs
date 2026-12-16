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
const DIGEST: &str = "sha256:design-v1";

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

async fn grant(daemon: &AkortDaemon, id: &str, paths: &[&str]) {
    let version = daemon.read(|s| {
        s.get::<v1::PlanNode>(id)
            .map(|n| n.ownership_version)
            .expect("node")
    });
    let receipt = daemon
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
        .expect("grant");
    assert_accepted(&receipt);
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
    let (agent_id, node_id) = (agent_id.to_owned(), node_id.to_owned());
    let evidence = evidence(dirty);
    host(daemon, move |tx| {
        plan_engine::adopt_agent(
            tx,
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
        gate::approve_design(tx, &decider, &node_id, revision, &digest)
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
        gate::waive_design_gate(tx, &decider, &node_id, &reason)
    })
    .await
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
    let wrong = approve(&daemon, owner(), "ui-a", revision, "sha256:other")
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
    attach(&daemon, "ui-l", "sha256:design-v2").await;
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
    let mut waive_request = v1::WaiveDesignGateRequest {
        meta: None,
        reason: "token sk-waiver-secret".into(),
    };
    gate::scrub_waiver_reason(&mut waive_request);
    assert!(!waive_request.reason.contains("sk-waiver-secret"));
    let mut revise_request = v1::ReviseDesignRequest {
        meta: None,
        artifact_revision: 1,
        feedback: "token sk-revise-secret".into(),
    };
    gate::scrub_revise_feedback(&mut revise_request);
    assert!(!revise_request.feedback.contains("sk-revise-secret"));
    daemon.shutdown();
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

#[test]
fn adopt_evidence_reads_head_and_dirty_paths_from_git() {
    let dir = TestDir::new("adopt-evidence");
    let repo = dir.path();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(repo)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).expect("utf8")
    };
    git(&["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "1").expect("write");
    git(&["add", "a.txt"]);
    git(&["commit", "-qm", "init"]);
    let head = git(&["rev-parse", "HEAD"]).trim().to_owned();
    std::fs::write(repo.join("a.txt"), "2").expect("modify");
    std::fs::write(repo.join("new file.txt"), "x").expect("untracked");
    let evidence = plan_engine::read_adopt_evidence(repo).expect("evidence");
    assert_eq!(evidence.head_sha, head);
    assert_eq!(
        evidence.dirty_paths,
        vec!["a.txt".to_owned(), "new file.txt".to_owned()]
    );
    assert!(plan_engine::read_adopt_evidence(&repo.join("missing")).is_err());
}
