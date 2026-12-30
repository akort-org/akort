// SPDX-License-Identifier: AGPL-3.0-only
//! `UnlinkPr`, `WithdrawMerge` and `GenerateGuide`: the reverse states of PR linking and landing, and the deterministic review guide.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_kernel::mesh::memory_vault::MemoryVault;
use akort_daemon_kernel::storage::{LaneCompletionWitness, Tx, record_lane_completion_witness};
use akort_daemon_mission::mission;
use akort_daemon_plan_engine::pr_sync;
use akort_daemon_plan_engine::pr_sync::github::GithubClient;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_supervisor::pr_poller::PrSync;
use akort_proto::v1;
use akort_rpc::v1::artifact_service_client::ArtifactServiceClient;
use akort_rpc::v1::mission_service_client::MissionServiceClient;
use akort_rpc::v1::pr_service_client::PrServiceClient;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use tokio_stream::StreamExt;

use crate::common::*;

const LANE: &str = "lane-pr-rpcs";
const REPO: &str = "atlas-app";
const NUMBER: u64 = 9;
const PR: &str = "pr-atlas-app-9";
const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const OTHER_LANE: &str = "lane-pr-rpcs-other";
const NEXT_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

async fn host<R: Send + 'static>(
    daemon: &AkortDaemon,
    f: impl FnOnce(&mut Tx) -> R + Send + 'static,
) -> R {
    daemon
        .host(move |tx| Ok(f(tx)))
        .await
        .expect("host")
        .expect("host decide")
}

async fn seeded(name: &str) -> (TestDir, std::sync::Arc<AkortDaemon>) {
    let dir = TestDir::new(name);
    let daemon = open_seeded(&dir, clock());
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            REPO,
            v1::PlanNode {
                id: LANE.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add lane");
    (dir, daemon)
}

async fn link(daemon: &AkortDaemon) -> v1::Receipt {
    link_lane(daemon, LANE).await
}

async fn link_lane(daemon: &AkortDaemon, lane: &str) -> v1::Receipt {
    link_as(daemon, lane, REPO, NUMBER).await
}

async fn link_as(daemon: &AkortDaemon, lane: &str, repo: &str, number: u64) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::LinkPrRequest {
                meta: meta(node(lane), 0),
                repo_id: repo.into(),
                number,
            },
        )
        .await
        .expect("link pr")
}

async fn linked(name: &str) -> (TestDir, std::sync::Arc<AkortDaemon>) {
    let (dir, daemon) = seeded(name).await;
    assert_accepted(&link(&daemon).await);
    set_pr(&daemon, |pr| pr.head_sha = HEAD.into()).await;
    (dir, daemon)
}

async fn set_pr(daemon: &AkortDaemon, f: impl FnOnce(&mut v1::PullRequest) + Send + 'static) {
    host(daemon, move |tx| {
        let mut pr = tx.get::<v1::PullRequest>(PR).cloned().expect("pr");
        f(&mut pr);
        if let Some(r) = pr.r#ref.as_mut() {
            r.revision += 1;
        }
        tx.put(pr);
    })
    .await;
}

fn pr_row(daemon: &AkortDaemon) -> Option<v1::PullRequest> {
    daemon.read(|s| s.get::<v1::PullRequest>(PR).cloned())
}

fn queue_state(daemon: &AkortDaemon) -> Option<v1::MergeQueueState> {
    pr_row(daemon)
        .and_then(|pr| pr.queue_state)
        .and_then(|raw| v1::MergeQueueState::try_from(raw).ok())
}

async fn put_check(daemon: &AkortDaemon, name: &str, status: v1::CheckStatus, head: &str) {
    let (name, head) = (name.to_owned(), head.to_owned());
    host(daemon, move |tx| {
        let id = format!("check-{PR}-{name}");
        let r#ref = Some(tx.make_ref("pr_checks", &id, 1));
        tx.put(v1::PrCheck {
            r#ref,
            pr_id: PR.into(),
            name,
            status: Some(status as i32),
            head_sha: head,
            ..Default::default()
        });
    })
    .await;
}

async fn put_thread(daemon: &AkortDaemon, id: &str, resolved: bool) {
    let id = id.to_owned();
    host(daemon, move |tx| {
        let r#ref = Some(tx.make_ref("review_threads", &id, 1));
        tx.put(v1::ReviewThread {
            r#ref,
            pr_id: PR.into(),
            resolved,
            comment_count: 2,
            ..Default::default()
        });
        if !resolved {
            let mut pr = tx.get::<v1::PullRequest>(PR).cloned().expect("pr");
            pr.unresolved_count += 1;
            tx.put(pr);
        }
    })
    .await;
}

async fn put_witness(daemon: &AkortDaemon, head: &str) {
    put_witness_with(daemon, head, DIFFSTAT).await;
}

const DIFFSTAT: &str =
    " crates/akort-daemon/src/mission.rs | 40 +++\n crates/akort-proto/src/limits.rs | 4 +-";

async fn put_witness_with(daemon: &AkortDaemon, head: &str, diffstat: &str) {
    let head = head.to_owned();
    let diffstat = diffstat.to_owned();
    host(daemon, move |tx| {
        record_lane_completion_witness(
            tx.sql(),
            &LaneCompletionWitness {
                plan_id: ids::MISSION_LIVE.into(),
                node_id: LANE.into(),
                attempt: 1,
                test_command: "cargo test -p akort-daemon".into(),
                test_ids: vec!["pr_rpcs::witnessed".into()],
                red_at_sha: "c".repeat(40),
                red_exit_code: 101,
                red_output_digest: "sha256:red".into(),
                red_excerpt: "assertion failed".into(),
                green_at_sha: head.clone(),
                green_exit_code: 0,
                green_output_digest: "sha256:green".into(),
                green_excerpt: "test result: ok".into(),
                head_sha: head,
                diffstat,
                tests_passed: 12,
                tests_failed: 0,
                recorded_at: 1,
            },
        )
        .expect("witness");
    })
    .await;
}

fn archive_id(lane: &str) -> String {
    mission::history_id(PR, lane)
}

fn without_checks(history: (usize, usize, usize)) -> (usize, usize, usize) {
    (0, history.1, history.2)
}

fn history(daemon: &AkortDaemon, pr_id: &str) -> (usize, usize, usize) {
    daemon.read(|s| {
        (
            s.rows::<v1::PrCheck>()
                .values()
                .filter(|c| c.pr_id == pr_id)
                .count(),
            s.rows::<v1::ReviewThread>()
                .values()
                .filter(|t| t.pr_id == pr_id)
                .count(),
            s.rows::<v1::GuideEntry>()
                .values()
                .filter(|e| e.pr_id == pr_id)
                .count(),
        )
    })
}

fn pr_revision(daemon: &AkortDaemon) -> u64 {
    pr_row(daemon).map_or(0, |pr| pr.r#ref.map_or(0, |r| r.revision))
}

async fn unlink(daemon: &AkortDaemon, target: v1::Target) -> v1::Receipt {
    unlink_at(daemon, target, pr_revision(daemon)).await
}

async fn unlink_at(daemon: &AkortDaemon, target: v1::Target, revision: u64) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::UnlinkPrRequest {
                meta: meta(target, revision),
            },
        )
        .await
        .expect("unlink pr")
}

async fn withdraw(daemon: &AkortDaemon, head: &str) -> v1::Receipt {
    withdraw_at(daemon, head, pr_revision(daemon)).await
}

async fn withdraw_at(daemon: &AkortDaemon, head: &str, revision: u64) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::WithdrawMergeRequest {
                meta: meta(entity(PR), revision),
                head_sha: head.into(),
            },
        )
        .await
        .expect("withdraw merge")
}

async fn approve(daemon: &AkortDaemon, head: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::ApprovePrRequest {
                meta: meta(entity(PR), 0),
                head_sha: head.into(),
            },
        )
        .await
        .expect("approve pr")
}

async fn generate(daemon: &AkortDaemon, head: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::GenerateGuideRequest {
                meta: meta(entity(PR), 0),
                head_sha: head.into(),
            },
        )
        .await
        .expect("generate guide")
}

fn landing_key() -> String {
    format!("land:{REPO}:{NUMBER}:{HEAD}")
}

async fn queue_landing(daemon: &AkortDaemon) {
    set_pr(daemon, |pr| {
        pr.queue_state = Some(v1::MergeQueueState::Queued as i32);
    })
    .await;
    host(daemon, |tx| {
        tx.enqueue(
            landing_key(),
            "land_lane",
            ("plan_nodes", LANE),
            HEAD.as_bytes().to_vec(),
        );
    })
    .await;
}

fn outbox_state(daemon: &AkortDaemon) -> Option<String> {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT state FROM outbox WHERE intent_key = ?1",
        [landing_key()],
        |row| row.get(0),
    )
    .optional()
    .expect("landing intent")
}

#[tokio::test]
async fn unlink_detaches_the_pr_but_keeps_its_review_history_for_a_relink() {
    let (_dir, daemon) = linked("unlink-happy").await;
    put_check(&daemon, "ci", v1::CheckStatus::Success, HEAD).await;
    put_thread(&daemon, "thread-1", false).await;
    assert_accepted(&generate(&daemon, HEAD).await);
    assert!(daemon.read(|s| s.rows::<v1::GuideEntry>().len()) > 0);
    let before = history(&daemon, PR);
    assert!(before.0 > 0 && before.1 > 0 && before.2 > 0);
    assert_eq!(pr_row(&daemon).map(|p| p.unresolved_count), Some(1));

    assert_accepted(&unlink(&daemon, entity(PR)).await);

    assert!(pr_row(&daemon).is_none());
    assert_eq!(history(&daemon, PR), (0, 0, 0));
    assert_eq!(
        history(&daemon, &archive_id(LANE)),
        without_checks(before),
        "unlink archives the review history under the lane it belonged to"
    );
    daemon.read(|s| {
        assert_eq!(
            akort_daemon_mission::pr_evidence::current_pr(s, LANE),
            Ok(None),
            "the lane has no PR any more"
        );
    });
    assert_accepted(&link(&daemon).await);
    assert!(pr_row(&daemon).is_some());
    assert_eq!(
        history(&daemon, PR),
        without_checks(before),
        "a relink shows the history again"
    );
    assert_eq!(history(&daemon, &archive_id(LANE)), (0, 0, 0));
    assert_eq!(pr_row(&daemon).map(|p| p.unresolved_count), Some(1));
    assert_eq!(list_threads_of(&daemon, PR).await.len(), before.1);
    assert_eq!(list_guide(&daemon).await.len(), before.2);
}

#[tokio::test]
async fn a_relink_into_another_mission_never_exposes_the_earlier_missions_history() {
    let (_dir, daemon) = rich_pr("unlink-cross-scope").await;
    assert_accepted(&generate(&daemon, HEAD).await);
    let before = history(&daemon, PR);
    assert!(before.0 > 0 && before.1 > 0 && before.2 > 0);
    assert_accepted(&unlink(&daemon, entity(PR)).await);

    daemon
        .plan_add_node(
            ids::MISSION_SEARCH,
            REPO,
            v1::PlanNode {
                id: OTHER_LANE.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add other lane");
    assert_accepted(&link_lane(&daemon, OTHER_LANE).await);

    assert_eq!(history(&daemon, PR), (0, 0, 0), "nothing carries over");
    assert_eq!(pr_row(&daemon).map(|p| p.unresolved_count), Some(0));
    assert!(list_guide(&daemon).await.is_empty());
    assert!(list_threads_of(&daemon, PR).await.is_empty());

    let outsider = Actor::agent("token", "agent-x", "lead", ids::MISSION_SEARCH, 1, 1);
    daemon.read(|s| {
        let viewer = akort_daemon_authz::authz::Viewer::new(&outsider, None, None, None);
        let visible =
            |pr_id: &str| akort_daemon_authz::authz::agent_can_see_pr_id(s, &viewer, pr_id);
        let held = |pr_id: &str| {
            s.rows::<v1::ReviewThread>()
                .values()
                .any(|t| t.pr_id == pr_id)
                || s.rows::<v1::GuideEntry>()
                    .values()
                    .any(|e| e.pr_id == pr_id)
        };
        assert!(visible(PR), "the agent sees its own mission's PR");
        assert!(!held(PR));
        let archive = archive_id(LANE);
        assert!(held(&archive), "the history is kept");
        assert!(!visible(&archive), "but no agent can read it");
    });

    let archive = archive_id(LANE);
    assert_eq!(list_threads_of(&daemon, &archive).await.len(), before.1);
    assert_eq!(list_guide_of(&daemon, &archive).await.len(), before.2);

    assert_accepted(&unlink(&daemon, entity(PR)).await);
    assert_accepted(&link(&daemon).await);
    assert_eq!(
        history(&daemon, PR),
        without_checks(before),
        "the original lane gets its history back"
    );
}

#[tokio::test]
async fn a_crafted_link_cannot_collide_with_an_archived_history_id() {
    let (_dir, daemon) = seeded("unlink-collision").await;
    let lane = "lane-collide-5";
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            REPO,
            v1::PlanNode {
                id: lane.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add lane");
    assert_accepted(&link_lane(&daemon, lane).await);
    set_pr(&daemon, |pr| pr.head_sha = HEAD.into()).await;
    put_check(&daemon, "ci", v1::CheckStatus::Success, HEAD).await;
    put_thread(&daemon, "thread-1", false).await;
    assert_accepted(&generate(&daemon, HEAD).await);
    let before = history(&daemon, PR);
    assert!(before.0 > 0 && before.1 > 0 && before.2 > 0);
    assert_accepted(&unlink(&daemon, entity(PR)).await);

    daemon
        .plan_add_node(
            ids::MISSION_SEARCH,
            REPO,
            v1::PlanNode {
                id: OTHER_LANE.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add other lane");
    let crafted_repo = format!("{REPO}-{NUMBER}~lane-collide");
    let crafted = format!("pr-{crafted_repo}-5");
    let receipt = link_as(&daemon, OTHER_LANE, &crafted_repo, 5).await;
    assert!(
        matches!(phase(&receipt), v1::ReceiptPhase::Rejected)
            || history(&daemon, &crafted) == (0, 0, 0),
        "{receipt:?}"
    );
    assert!(list_threads_of(&daemon, &crafted).await.is_empty());
    assert!(list_guide_of(&daemon, &crafted).await.is_empty());
    assert_eq!(
        history(&daemon, &archive_id(lane)),
        without_checks(before),
        "the archive is untouched"
    );
    assert_ne!(archive_id(lane), crafted);
}

async fn add_lane(daemon: &AkortDaemon, lane: &str) {
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            REPO,
            v1::PlanNode {
                id: lane.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add lane");
}

fn live_history(daemon: &AkortDaemon) -> (Vec<String>, Vec<(String, bool)>) {
    daemon.read(|s| {
        let mut checks: Vec<String> = s
            .rows::<v1::PrCheck>()
            .values()
            .filter(|c| c.pr_id == PR)
            .map(|c| c.name.clone())
            .collect();
        checks.sort();
        let mut threads: Vec<(String, bool)> = s
            .rows::<v1::ReviewThread>()
            .values()
            .filter(|t| t.pr_id == PR)
            .map(|t| (ref_id_of(&t.r#ref), t.resolved))
            .collect();
        threads.sort();
        (checks, threads)
    })
}

fn ref_id_of(r: &Option<v1::Ref>) -> String {
    r.as_ref().map(|r| r.id.clone()).unwrap_or_default()
}

#[tokio::test]
async fn archived_rows_of_two_lanes_never_share_a_key_even_with_overlapping_names() {
    let (_dir, daemon) = seeded("unlink-ambiguous-keys").await;
    add_lane(&daemon, "lane-a").await;
    add_lane(&daemon, "lane-a-my").await;

    assert_accepted(&link_lane(&daemon, "lane-a").await);
    put_check(&daemon, "my-ci/build", v1::CheckStatus::Success, HEAD).await;
    put_thread(&daemon, "thread-1", false).await;
    assert_accepted(&unlink(&daemon, entity(PR)).await);

    assert_accepted(&link_lane(&daemon, "lane-a-my").await);
    put_check(&daemon, "ci/build", v1::CheckStatus::Failure, HEAD).await;
    put_thread(&daemon, "thread-1", true).await;
    assert_accepted(&unlink(&daemon, entity(PR)).await);

    assert_accepted(&link_lane(&daemon, "lane-a").await);
    assert_eq!(
        live_history(&daemon),
        (Vec::<String>::new(), vec![("thread-1".to_owned(), false)]),
        "lane-a gets back exactly its own rows"
    );
    assert_accepted(&unlink(&daemon, entity(PR)).await);

    assert_accepted(&link_lane(&daemon, "lane-a-my").await);
    assert_eq!(
        live_history(&daemon),
        (Vec::<String>::new(), vec![("thread-1".to_owned(), true)]),
        "lane-a-my gets back exactly its own rows"
    );
}

#[tokio::test]
async fn a_restore_never_overwrites_another_prs_live_thread() {
    let (_dir, daemon) = linked("restore-no-clobber").await;
    put_thread(&daemon, "thread-1", false).await;
    put_thread(&daemon, "thread-2", false).await;
    assert_accepted(&unlink(&daemon, entity(PR)).await);

    host(&daemon, |tx| {
        let r#ref = Some(tx.make_ref("review_threads", "thread-1", 1));
        tx.put(v1::ReviewThread {
            r#ref,
            pr_id: "pr-other".into(),
            comment_count: 7,
            ..Default::default()
        });
    })
    .await;

    assert_accepted(&link(&daemon).await);

    daemon.read(|s| {
        let live = s.get::<v1::ReviewThread>("thread-1").expect("live thread");
        assert_eq!((live.pr_id.as_str(), live.comment_count), ("pr-other", 7));
    });
    assert_eq!(history(&daemon, PR).1, 1, "the other thread still restores");
    assert_eq!(
        history(&daemon, &archive_id(LANE)).1,
        1,
        "the conflicting thread stays archived"
    );
}

#[tokio::test]
async fn unlink_drops_the_prs_checks_so_a_relink_never_resurrects_a_stale_pass() {
    let (_dir, daemon) = linked("unlink-checks").await;
    put_check(&daemon, "ci-pass", v1::CheckStatus::Success, HEAD).await;
    put_check(&daemon, "ci-fail", v1::CheckStatus::Failure, HEAD).await;
    host(&daemon, |tx| {
        let r#ref = Some(tx.make_ref("pr_checks", "check-pr-elsewhere-ci", 1));
        tx.put(v1::PrCheck {
            r#ref,
            pr_id: "pr-elsewhere".into(),
            name: "ci".into(),
            ..Default::default()
        });
    })
    .await;
    assert_accepted(&unlink(&daemon, entity(PR)).await);
    assert_accepted(&link(&daemon).await);

    assert_eq!(history(&daemon, PR).0, 0, "no check comes back");
    assert_eq!(history(&daemon, &archive_id(LANE)).0, 0, "none is archived");
    daemon.read(|s| {
        assert!(
            s.get::<v1::PrCheck>("check-pr-elsewhere-ci").is_some(),
            "another PR's check is not touched"
        );
    });
}

#[tokio::test]
async fn unlink_with_a_stale_revision_leaves_the_pr_linked() {
    let (_dir, daemon) = linked("unlink-stale").await;
    let stale = pr_revision(&daemon);
    set_pr(&daemon, |pr| pr.base = "main".into()).await;
    assert_rejected(
        &unlink_at(&daemon, entity(PR), stale).await,
        v1::IssueCode::RevisionConflict,
    );
    assert!(pr_row(&daemon).is_some());
    assert_accepted(&unlink(&daemon, entity(PR)).await);
}

#[tokio::test]
async fn withdraw_with_a_stale_revision_cannot_cancel_a_newer_approval() {
    let (_dir, daemon) = linked("withdraw-stale").await;
    assert_accepted(&approve(&daemon, HEAD).await);
    let stale = pr_revision(&daemon);
    assert_accepted(&approve(&daemon, HEAD).await);
    assert_rejected(
        &withdraw_at(&daemon, HEAD, stale).await,
        v1::IssueCode::RevisionConflict,
    );
    assert_eq!(
        pr_row(&daemon).and_then(|pr| pr.approved_head_sha),
        Some(HEAD.to_owned())
    );
    assert_accepted(&withdraw(&daemon, HEAD).await);
}

#[tokio::test]
async fn unlink_of_a_watched_pr_stops_the_watch() {
    let (_dir, daemon) = linked("unlink-watched").await;
    let receipt = daemon
        .submit(
            &owner(),
            v1::WatchPrRequest {
                meta: meta(entity(PR), 0),
                enabled: true,
            },
        )
        .await
        .expect("watch");
    assert_accepted(&receipt);
    assert_accepted(&unlink(&daemon, entity(PR)).await);
    daemon.read(|s| assert!(s.rows::<v1::PullRequest>().values().all(|p| !p.watched)));
}

#[tokio::test]
async fn unlink_is_rejected_once_the_pr_is_merged() {
    let (_dir, daemon) = linked("unlink-merged").await;
    set_pr(&daemon, |pr| {
        pr.queue_state = Some(v1::MergeQueueState::Merged as i32);
    })
    .await;
    assert_rejected(
        &unlink(&daemon, entity(PR)).await,
        v1::IssueCode::GateBlocked,
    );
    assert_eq!(queue_state(&daemon), Some(v1::MergeQueueState::Merged));
}

#[tokio::test]
async fn unlink_is_rejected_while_a_merge_is_queued_or_in_flight() {
    for state in [v1::MergeQueueState::Queued, v1::MergeQueueState::Merging] {
        let (_dir, daemon) = linked("unlink-inflight").await;
        set_pr(&daemon, move |pr| pr.queue_state = Some(state as i32)).await;
        assert_rejected(
            &unlink(&daemon, entity(PR)).await,
            v1::IssueCode::GateBlocked,
        );
        assert!(pr_row(&daemon).is_some());
    }
}

#[tokio::test]
async fn unlink_after_a_withdrawal_is_legal() {
    let (_dir, daemon) = linked("unlink-withdrawn").await;
    queue_landing(&daemon).await;
    assert_accepted(&withdraw(&daemon, HEAD).await);
    assert_accepted(&unlink(&daemon, entity(PR)).await);
    assert!(pr_row(&daemon).is_none());
}

#[tokio::test]
async fn unlink_rejects_unknown_repeated_missing_and_mismatched_targets() {
    let (_dir, daemon) = linked("unlink-bad-target").await;
    assert_rejected(
        &unlink(&daemon, entity("pr-missing-1")).await,
        v1::IssueCode::NotFound,
    );
    assert_rejected(
        &unlink(&daemon, local()).await,
        v1::IssueCode::InvalidArgument,
    );
    let mismatched = v1::Target {
        node_id: Some("another-lane".into()),
        ..entity(PR)
    };
    assert_rejected(
        &unlink(&daemon, mismatched).await,
        v1::IssueCode::InvalidArgument,
    );
    assert!(pr_row(&daemon).is_some());

    let matching = v1::Target {
        node_id: Some(LANE.into()),
        ..entity(PR)
    };
    assert_accepted(&unlink(&daemon, matching).await);
    assert_rejected(&unlink(&daemon, entity(PR)).await, v1::IssueCode::NotFound);
}

#[tokio::test]
async fn withdraw_reverses_an_approval_before_anything_is_queued() {
    let (_dir, daemon) = linked("withdraw-approval").await;
    assert_accepted(&approve(&daemon, HEAD).await);
    assert_eq!(
        pr_row(&daemon).and_then(|pr| pr.approved_head_sha),
        Some(HEAD.to_owned())
    );

    assert_accepted(&withdraw(&daemon, HEAD).await);

    let pr = pr_row(&daemon).expect("pr stays visible");
    assert_eq!(pr.approved_head_sha, None);
    assert_rejected(&withdraw(&daemon, HEAD).await, v1::IssueCode::NotFound);
}

#[tokio::test]
async fn withdraw_cancels_the_pending_landing_and_marks_the_pr_withdrawn() {
    let (_dir, daemon) = linked("withdraw-queued").await;
    assert_accepted(&approve(&daemon, HEAD).await);
    queue_landing(&daemon).await;
    assert_eq!(outbox_state(&daemon).as_deref(), Some("pending"));

    let receipt = withdraw(&daemon, HEAD).await;
    assert_accepted(&receipt);

    assert_eq!(queue_state(&daemon), Some(v1::MergeQueueState::Withdrawn));
    assert_eq!(pr_row(&daemon).and_then(|pr| pr.approved_head_sha), None);
    assert_eq!(
        outbox_state(&daemon),
        None,
        "the intent is cancelled, so a later land can enqueue it again"
    );

    let again = withdraw(&daemon, HEAD).await;
    assert_accepted(&again);
    assert_eq!(queue_state(&daemon), Some(v1::MergeQueueState::Withdrawn));
}

#[tokio::test]
async fn withdraw_is_refused_once_the_merge_settled() {
    for state in [v1::MergeQueueState::Merged, v1::MergeQueueState::Failed] {
        let (_dir, daemon) = linked("withdraw-settled").await;
        set_pr(&daemon, move |pr| pr.queue_state = Some(state as i32)).await;
        assert_rejected(&withdraw(&daemon, HEAD).await, v1::IssueCode::GateBlocked);
        assert_eq!(queue_state(&daemon), Some(state));
    }
}

#[tokio::test]
async fn withdraw_is_refused_while_the_landing_is_already_claimed() {
    let (_dir, daemon) = linked("withdraw-claimed").await;
    queue_landing(&daemon).await;
    host(&daemon, |tx| {
        tx.sql()
            .execute(
                "UPDATE outbox SET state = 'claimed' WHERE intent_key = ?1",
                [landing_key()],
            )
            .expect("claim");
    })
    .await;
    assert_rejected(&withdraw(&daemon, HEAD).await, v1::IssueCode::GateBlocked);
    assert_eq!(queue_state(&daemon), Some(v1::MergeQueueState::Queued));
    assert_eq!(outbox_state(&daemon).as_deref(), Some("claimed"));
}

#[tokio::test]
async fn withdraw_is_refused_while_merging_with_no_cancellable_intent() {
    let (_dir, daemon) = linked("withdraw-merging").await;
    set_pr(&daemon, |pr| {
        pr.queue_state = Some(v1::MergeQueueState::Merging as i32);
    })
    .await;
    assert_rejected(&withdraw(&daemon, HEAD).await, v1::IssueCode::GateBlocked);
}

#[tokio::test]
async fn withdraw_rejects_a_stale_empty_or_unknown_head() {
    let (_dir, daemon) = linked("withdraw-head").await;
    assert_accepted(&approve(&daemon, HEAD).await);
    assert_rejected(
        &withdraw(&daemon, NEXT_HEAD).await,
        v1::IssueCode::RevisionConflict,
    );
    assert_rejected(&withdraw(&daemon, "").await, v1::IssueCode::InvalidArgument);
    assert_eq!(
        pr_row(&daemon).and_then(|pr| pr.approved_head_sha),
        Some(HEAD.to_owned())
    );
    let unknown = daemon
        .submit(
            &owner(),
            v1::WithdrawMergeRequest {
                meta: meta(entity("pr-missing-1"), 0),
                head_sha: HEAD.into(),
            },
        )
        .await
        .expect("withdraw");
    assert_rejected(&unknown, v1::IssueCode::NotFound);
}

async fn list_guide(daemon: &std::sync::Arc<AkortDaemon>) -> Vec<v1::GuideEntry> {
    list_guide_of(daemon, PR).await
}

fn list_window() -> Option<v1::Window> {
    Some(v1::Window {
        target: Some(local()),
        page: Some(v1::PageRequest {
            page_size: 100,
            page_token: String::new(),
        }),
        ..Default::default()
    })
}

async fn with_pr_client<R>(
    daemon: &std::sync::Arc<AkortDaemon>,
    call: impl AsyncFnOnce(
        PrServiceClient<
            tonic::service::interceptor::InterceptedService<tonic::transport::Channel, OwnerAuth>,
        >,
    ) -> R,
) -> R {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");
    let out = call(PrServiceClient::with_interceptor(
        channel,
        owner_auth(daemon),
    ))
    .await;
    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    out
}

async fn list_guide_of(daemon: &std::sync::Arc<AkortDaemon>, pr_id: &str) -> Vec<v1::GuideEntry> {
    with_pr_client(daemon, async |mut client| {
        client
            .list_review_guide(v1::ListReviewGuideRequest {
                window: list_window(),
                pr_id: pr_id.into(),
            })
            .await
            .expect("list guide")
            .into_inner()
            .rows
    })
    .await
}

async fn list_threads_of(
    daemon: &std::sync::Arc<AkortDaemon>,
    pr_id: &str,
) -> Vec<v1::ReviewThread> {
    with_pr_client(daemon, async |mut client| {
        client
            .list_threads(v1::ListThreadsRequest {
                window: list_window(),
                pr_id: pr_id.into(),
            })
            .await
            .expect("list threads")
            .into_inner()
            .rows
    })
    .await
}

fn titles(entries: &[v1::GuideEntry]) -> Vec<&str> {
    entries.iter().map(|e| e.title.as_str()).collect()
}

fn check_ids(entries: &[v1::GuideEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|e| e.r#ref.as_ref().expect("ref").id.clone())
        .collect()
}

async fn rich_pr(name: &str) -> (TestDir, std::sync::Arc<AkortDaemon>) {
    let (dir, daemon) = linked(name).await;
    put_check(&daemon, "ci", v1::CheckStatus::Success, HEAD).await;
    put_check(&daemon, "lint", v1::CheckStatus::Failure, HEAD).await;
    put_check(&daemon, "e2e", v1::CheckStatus::Success, NEXT_HEAD).await;
    put_thread(&daemon, "thread-a", false).await;
    put_thread(&daemon, "thread-b", true).await;
    put_witness(&daemon, HEAD).await;
    (dir, daemon)
}

#[tokio::test]
async fn generate_guide_persists_ordered_entries_that_list_review_guide_returns() {
    let (_dir, daemon) = rich_pr("guide-happy").await;
    assert_accepted(&generate(&daemon, HEAD).await);

    let rows = list_guide(&daemon).await;
    assert_eq!(
        titles(&rows),
        [
            "Overview",
            "Risk ranking",
            "Check status",
            "Review threads",
            "Red before green"
        ]
    );
    let ordinals: Vec<u64> = rows.iter().map(|e| e.ordinal).collect();
    assert_eq!(ordinals, [0, 1, 2, 3, 4]);
    let ids = check_ids(&rows);
    let mut sorted = ids.clone();
    sorted.sort();
    assert_eq!(ids, sorted, "ref ids sort in ordinal order");
    assert_eq!(ids[0], format!("guide-{PR}-0000"));
    assert!(rows.iter().all(|e| e.pr_id == PR));

    let witnessed: Vec<&v1::GuideEntry> = rows
        .iter()
        .filter(|e| e.red_before_green.is_some())
        .collect();
    assert_eq!(witnessed.len(), 1);
    assert_eq!(witnessed[0].title, "Red before green");
    let record = witnessed[0].red_before_green.as_ref().expect("witness");
    assert_eq!(record.test_command, "cargo test -p akort-daemon");
    assert_eq!(record.green_at_sha, HEAD);

    let risk = &rows[1].summary;
    let failing = risk.find("lint").expect("failing check ranked");
    let unresolved = risk.find("unresolved").expect("threads ranked");
    assert!(failing < unresolved, "failing checks outrank open threads");
    assert!(rows[2].summary.contains("e2e"), "stale check is reported");
    assert!(rows[4].summary.contains("akort-daemon/src/mission.rs"));
}

#[tokio::test]
async fn generate_guide_omits_the_witness_entry_when_no_witness_matches_the_head() {
    let (_dir, daemon) = linked("guide-no-witness").await;
    put_witness(&daemon, NEXT_HEAD).await;
    assert_accepted(&generate(&daemon, HEAD).await);
    let rows = daemon.read(|s| {
        s.rows::<v1::GuideEntry>()
            .values()
            .cloned()
            .collect::<Vec<_>>()
    });
    assert_eq!(titles(&rows), ["Overview", "Risk ranking", "Check status"]);
    assert!(rows.iter().all(|e| e.red_before_green.is_none()));
    assert!(
        rows[1].summary.contains("witness"),
        "missing witness is a ranked risk: {}",
        rows[1].summary
    );
}

#[tokio::test]
async fn generate_guide_drops_the_changed_areas_heading_without_a_diffstat() {
    let (_dir, daemon) = linked("guide-no-diffstat").await;
    put_witness_with(&daemon, HEAD, "").await;
    assert_accepted(&generate(&daemon, HEAD).await);
    let rows = daemon.read(|s| {
        s.rows::<v1::GuideEntry>()
            .values()
            .cloned()
            .collect::<Vec<_>>()
    });
    let witnessed = rows
        .iter()
        .find(|e| e.title == "Red before green")
        .expect("witness entry");
    assert!(
        !witnessed.summary.contains("changed areas"),
        "{}",
        witnessed.summary
    );
}

#[tokio::test]
async fn generate_guide_is_deterministic_and_a_repeat_changes_nothing() {
    let (_dir, daemon) = rich_pr("guide-deterministic").await;
    let witness = daemon.read(|s| {
        s.rows::<v1::PullRequest>()
            .get(PR)
            .map(|pr| mission::build_guide(ids::ENV_LOCAL, s, pr, None))
    });
    let again = daemon.read(|s| {
        s.rows::<v1::PullRequest>()
            .get(PR)
            .map(|pr| mission::build_guide(ids::ENV_LOCAL, s, pr, None))
    });
    assert_eq!(witness, again);

    assert_accepted(&generate(&daemon, HEAD).await);
    let first = daemon.read(|s| s.rows::<v1::GuideEntry>().clone());
    assert_accepted(&generate(&daemon, HEAD).await);
    let second = daemon.read(|s| s.rows::<v1::GuideEntry>().clone());
    assert_eq!(first, second, "identical inputs rewrite no row");
}

#[tokio::test]
async fn regenerating_after_the_pr_changed_replaces_the_guide_without_duplicates() {
    let (_dir, daemon) = rich_pr("guide-regenerate").await;
    assert_accepted(&generate(&daemon, HEAD).await);
    assert_eq!(daemon.read(|s| s.rows::<v1::GuideEntry>().len()), 5);

    host(&daemon, |tx| {
        tx.remove::<v1::ReviewThread>("thread-a");
        tx.remove::<v1::ReviewThread>("thread-b");
    })
    .await;
    set_pr(&daemon, |pr| {
        pr.head_sha = NEXT_HEAD.into();
        pr.unresolved_count = 0;
    })
    .await;
    assert_accepted(&generate(&daemon, NEXT_HEAD).await);

    let rows = daemon.read(|s| {
        s.rows::<v1::GuideEntry>()
            .values()
            .cloned()
            .collect::<Vec<_>>()
    });
    assert_eq!(titles(&rows), ["Overview", "Risk ranking", "Check status"]);
    assert!(rows.iter().all(|e| e.summary.contains(&NEXT_HEAD[..7])));
    assert_eq!(daemon.read(|s| s.rows::<v1::GuideEntry>().len()), 3);
    assert_eq!(list_guide(&daemon).await.len(), 3);
}

#[tokio::test]
async fn guide_output_respects_its_byte_limits_for_huge_inputs() {
    let (_dir, daemon) = linked("guide-bounds").await;
    for i in 0..200 {
        let name = format!("{}-{i}", "check".repeat(60));
        put_check(&daemon, &name, v1::CheckStatus::Failure, HEAD).await;
    }
    assert_accepted(&generate(&daemon, HEAD).await);
    let rows = daemon.read(|s| {
        s.rows::<v1::GuideEntry>()
            .values()
            .cloned()
            .collect::<Vec<_>>()
    });
    assert!(rows.len() <= mission::MAX_GUIDE_ENTRIES);
    for entry in &rows {
        assert!(entry.title.len() <= mission::MAX_GUIDE_TITLE_BYTES);
        assert!(entry.summary.len() <= mission::MAX_GUIDE_SUMMARY_BYTES);
    }
    assert!(rows[2].summary.contains("more"), "the listing is capped");
}

#[tokio::test]
async fn generate_guide_rejects_a_stale_empty_or_unknown_target() {
    let (_dir, daemon) = linked("guide-bad").await;
    assert_rejected(
        &generate(&daemon, NEXT_HEAD).await,
        v1::IssueCode::RevisionConflict,
    );
    assert_rejected(&generate(&daemon, "").await, v1::IssueCode::InvalidArgument);
    let unknown = daemon
        .submit(
            &owner(),
            v1::GenerateGuideRequest {
                meta: meta(entity("pr-missing-1"), 0),
                head_sha: HEAD.into(),
            },
        )
        .await
        .expect("generate");
    assert_rejected(&unknown, v1::IssueCode::NotFound);
    assert!(daemon.read(|s| s.rows::<v1::GuideEntry>().is_empty()));
}

#[tokio::test]
async fn an_agent_outside_the_prs_mission_cannot_see_its_guide() {
    let (_dir, daemon) = rich_pr("guide-visibility").await;
    assert_accepted(&generate(&daemon, HEAD).await);
    let outsider = Actor::agent("token", "agent-x", "lead", "mission-other", 1, 1);
    let insider = Actor::agent("token", "agent-y", "lead", ids::MISSION_LIVE, 1, 1);
    daemon.read(|s| {
        let visible = |actor: &Actor| {
            let viewer = akort_daemon_authz::authz::Viewer::new(actor, None, None, None);
            s.rows::<v1::GuideEntry>()
                .values()
                .filter(|e| akort_daemon_authz::authz::agent_can_see_pr_id(s, &viewer, &e.pr_id))
                .count()
        };
        assert_eq!(visible(&outsider), 0);
        assert_eq!(visible(&insider), 5);
    });
}

async fn mint_pr_agent(daemon: &AkortDaemon, agent_id: &str, role: &str, mission: &str) -> Actor {
    let pin = daemon.read(|s| s.get::<v1::Pin>(agent_id).map(|p| p.generation));
    let pin = match pin {
        Some(pin_gen) => pin_gen,
        None => {
            let aid = agent_id.to_owned();
            host(daemon, move |tx| {
                tx.put(v1::Pin {
                    agent_id: aid,
                    generation: 1,
                    ..Default::default()
                });
            })
            .await;
            1
        }
    };
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(mission)
            .expect("mission")
            .owner_epoch
    });
    let minted = akort_daemon_mcp::mcp::McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            akort_daemon_mcp::mcp::MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: role.into(),
                mission_id: mission.into(),
                owner_epoch,
                pin_generation: pin,
            },
        )
        .await
        .expect("mint token");
    Actor::agent(minted.token_id, agent_id, role, mission, owner_epoch, pin)
}

#[tokio::test]
async fn unlink_pr_agent_retry_replays_idempotently_while_other_agents_stay_denied() {
    let (_dir, daemon) = linked("unlink-agent-replay").await;
    let lead = mint_pr_agent(
        &daemon,
        ids::AGENT_LOCATION_STREAM,
        "lead",
        ids::MISSION_LIVE,
    )
    .await;
    let sibling_lead = mint_pr_agent(&daemon, ids::AGENT_CLIENT, "lead", ids::MISSION_LIVE).await;
    let root = mint_pr_agent(
        &daemon,
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;

    let rev = pr_revision(&daemon);
    let req_id = rid();
    let req = v1::UnlinkPrRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: req_id.clone(),
            target: Some(v1::Target {
                node_id: Some(LANE.into()),
                ..entity(PR)
            }),
            expected_revision: rev,
            device_id: lead.device.clone(),
        }),
    };

    // Sibling lead outside the lane's subtree is denied before unlink.
    let sibling_before = daemon
        .submit(
            &sibling_lead,
            v1::UnlinkPrRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: rid(),
                    target: Some(entity(PR)),
                    expected_revision: rev,
                    device_id: sibling_lead.device.clone(),
                }),
            },
        )
        .await
        .expect_err("sibling lead denied");
    assert_eq!(sibling_before.code(), tonic::Code::PermissionDenied);

    // Owning lead unlinks the PR.
    let first = daemon
        .submit(&lead, req.clone())
        .await
        .expect("first unlink succeeds");
    assert_accepted(&first);
    assert!(pr_row(&daemon).is_none());

    // Exact retry with the same client_request_id replays the recorded receipt idempotently.
    let replay = daemon
        .submit(&lead, req.clone())
        .await
        .expect("agent retry must replay idempotently");
    assert_eq!(replay, first);

    // Another agent (even same-mission Root) cannot pass authz via the lead's receipt.
    let other_agent = daemon
        .submit(
            &root,
            v1::UnlinkPrRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: req_id.clone(),
                    target: Some(v1::Target {
                        node_id: Some(LANE.into()),
                        ..entity(PR)
                    }),
                    expected_revision: rev,
                    device_id: root.device.clone(),
                }),
            },
        )
        .await
        .expect_err("other agent denied on unlinked PR");
    assert_eq!(other_agent.code(), tonic::Code::PermissionDenied);

    // Mismatched node_id on retry is denied.
    let bad_node = daemon
        .submit(
            &lead,
            v1::UnlinkPrRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: req_id.clone(),
                    target: Some(v1::Target {
                        node_id: Some("other-lane".into()),
                        ..entity(PR)
                    }),
                    expected_revision: rev,
                    device_id: lead.device.clone(),
                }),
            },
        )
        .await
        .expect_err("mismatched node_id denied");
    assert_eq!(bad_node.code(), tonic::Code::PermissionDenied);

    // If the PR is relinked into another mission, live-PR authz wins and denies the original lead.
    daemon
        .plan_add_node(
            ids::MISSION_SEARCH,
            REPO,
            v1::PlanNode {
                id: OTHER_LANE.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: "agent-sr-root".into(),
                ..Default::default()
            },
        )
        .await
        .expect("add other mission lane");
    assert_accepted(&link_lane(&daemon, OTHER_LANE).await);
    let relinked_denied = daemon
        .submit(&lead, req.clone())
        .await
        .expect_err("relinked PR in other mission must deny");
    assert_eq!(relinked_denied.code(), tonic::Code::PermissionDenied);

    // Unlink from the other mission again, strip PrManage via UpdateRole, and confirm retry is denied.
    assert_accepted(&unlink(&daemon, entity(PR)).await);
    host(&daemon, |tx| {
        tx.sql()
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('role.config.lead', ?1)",
                [r#"{"allowed_builtin_tools":["plan_read"]}"#],
            )
            .expect("narrow lead");
    })
    .await;
    let narrowed_denied = daemon
        .submit(&lead, req)
        .await
        .expect_err("stripped PrManage must deny replay");
    assert_eq!(narrowed_denied.code(), tonic::Code::PermissionDenied);

    shutdown(daemon);
}

// ---- Local mock GitHub, real forge client, real outbox worker ----

const SLUG: &str = "acme/atlas-app";
const FPR: &str = "pr-acme/atlas-app-9";
const FORGE_TOKEN: &str = "ghp_PRRPCSforgeTOKEN0123456789";
const SHA1: &str = "1111111111111111111111111111111111111111";
const SHA2: &str = "2222222222222222222222222222222222222222";
const BOUND: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
struct Seen {
    method: Method,
    target: String,
    auth: Option<String>,
    body: serde_json::Value,
}

struct Route {
    method: Method,
    path: String,
    replies: VecDeque<(u16, String)>,
}

#[derive(Default)]
struct MockState {
    seen: Mutex<Vec<Seen>>,
    routes: Mutex<Vec<Route>>,
}

async fn mock_handler(
    State(state): State<Arc<MockState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    state.seen.lock().expect("seen").push(Seen {
        method: method.clone(),
        target: uri
            .path_and_query()
            .map(|p| p.as_str().to_owned())
            .unwrap_or_default(),
        auth: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        body: serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null),
    });
    let (status, text) = {
        let mut routes = state.routes.lock().expect("routes");
        match routes
            .iter_mut()
            .find(|r| r.method == method && r.path == uri.path())
        {
            Some(route) if route.replies.len() > 1 => route.replies.pop_front().expect("reply"),
            Some(route) => route.replies[0].clone(),
            None => (404, "{}".to_owned()),
        }
    };
    axum::response::Response::builder()
        .status(StatusCode::from_u16(status).expect("status"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(text))
        .expect("response")
}

struct MockGithub {
    state: Arc<MockState>,
    base: String,
    task: tokio::task::JoinHandle<()>,
}

impl MockGithub {
    async fn start() -> Self {
        let state = Arc::new(MockState::default());
        let app = axum::Router::new()
            .fallback(mock_handler)
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock github");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self { state, base, task }
    }

    /// Scripts `method path`; replies pop in order and the last one repeats.
    fn on(&self, method: Method, path: &str, replies: &[(u16, &str)]) {
        let mut routes = self.state.routes.lock().expect("routes");
        routes.retain(|r| !(r.method == method && r.path == path));
        routes.push(Route {
            method,
            path: path.to_owned(),
            replies: replies.iter().map(|(s, b)| (*s, (*b).to_owned())).collect(),
        });
    }

    fn client(&self) -> Arc<GithubClient> {
        Arc::new(GithubClient::with_base_url(self.base.clone()))
    }

    fn seen(&self) -> Vec<Seen> {
        self.state.seen.lock().expect("seen").clone()
    }

    fn hits(&self, method: Method, path: &str) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| s.method == method && s.target.split('?').next().is_some_and(|p| p == path))
            .collect()
    }

    fn stop(self) {
        self.task.abort();
    }
}

fn pull_json(head: &str, merged: bool) -> String {
    serde_json::json!({
        "state": if merged { "closed" } else { "open" },
        "merged": merged,
        "head": { "sha": head },
    })
    .to_string()
}

fn checks_json() -> String {
    serde_json::json!({
        "total_count": 1,
        "check_runs": [{
            "id": 1, "name": "ci", "app": { "slug": "gha" }, "check_suite": { "id": 7 },
            "status": "completed", "conclusion": "success",
        }],
    })
    .to_string()
}

async fn vault_with_forge_token() -> Arc<MemoryVault> {
    let vault = Arc::new(MemoryVault::new());
    vault
        .put(
            &pr_sync::token_key("github"),
            pr_sync::vault_record("env:GH_TOKEN", FORGE_TOKEN).as_bytes(),
        )
        .await
        .expect("provision token");
    vault
}

struct IdleRunner;

impl akort_daemon_mission::mission::AgentRunner for IdleRunner {
    fn dispatch(
        &self,
        intent: akort_daemon_mission::mission::AgentDispatch,
    ) -> akort_daemon_kernel::Io<
        '_,
        Result<
            akort_daemon_mission::mission::DispatchAck,
            akort_daemon_mission::mission::DispatchError,
        >,
    > {
        Box::pin(async move {
            Ok(akort_daemon_mission::mission::DispatchAck::new(format!(
                "ack:{}",
                intent.intent_key
            )))
        })
    }
}

struct Worker {
    stop: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<()>,
}

impl Worker {
    fn spawn(
        daemon: &Arc<AkortDaemon>,
        mock: &MockGithub,
        vault: Arc<MemoryVault>,
        retry: Duration,
    ) -> Self {
        let (stop, handle) = daemon
            .spawn_stoppable_outbox_worker_with_forge(
                Arc::new(IdleRunner),
                mock.client(),
                vault,
                mission::OutboxRetry {
                    initial: retry,
                    max: retry,
                },
            )
            .expect("outbox worker");
        Self { stop, handle }
    }

    async fn stop(self) {
        let _ = self.stop.send(true);
        tokio::time::timeout(BOUND, self.handle)
            .await
            .expect("worker stops in time")
            .expect("worker joins");
    }
}

/// Re-checks `done` each time the worker parks; fails if it never holds within [`BOUND`].
async fn settled(daemon: &AkortDaemon, what: &str, mut done: impl FnMut() -> bool) {
    let waited = tokio::time::timeout(BOUND, async {
        loop {
            if done() {
                return;
            }
            daemon.outbox_worker_parked().await;
        }
    })
    .await;
    assert!(waited.is_ok(), "worker never settled: {what}");
}

fn fpr_row(daemon: &AkortDaemon) -> Option<v1::PullRequest> {
    daemon.read(|s| s.get::<v1::PullRequest>(FPR).cloned())
}

fn fpr_queue(daemon: &AkortDaemon) -> Option<v1::MergeQueueState> {
    fpr_row(daemon)
        .and_then(|pr| pr.queue_state)
        .and_then(|raw| v1::MergeQueueState::try_from(raw).ok())
}

async fn forge_linked(name: &str) -> (TestDir, Arc<AkortDaemon>) {
    let (dir, daemon) = seeded(name).await;
    assert_accepted(&link_as(&daemon, LANE, SLUG, NUMBER).await);
    host(&daemon, |tx| {
        let mut pr = tx.get::<v1::PullRequest>(FPR).cloned().expect("pr");
        pr.head_sha = HEAD.into();
        if let Some(r) = pr.r#ref.as_mut() {
            r.revision += 1;
        }
        tx.put(pr);
    })
    .await;
    (dir, daemon)
}

async fn stage_for(daemon: &AkortDaemon, target: v1::Target, text: &str) -> v1::Ref {
    daemon
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(target, 0),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
                chunk: text.as_bytes().to_vec(),
                final_chunk: true,
            },
        )
        .await
        .expect("stage")
        .result
        .expect("staged ref")
}

#[derive(Clone)]
struct Caller {
    actor: Option<String>,
    device: String,
    credential: String,
}

impl tonic::service::Interceptor for Caller {
    fn call(
        &mut self,
        mut request: tonic::Request<()>,
    ) -> Result<tonic::Request<()>, tonic::Status> {
        let metadata = request.metadata_mut();
        if let Some(actor) = &self.actor {
            metadata.insert(
                akort_daemon_runtime::server::ACTOR_HEADER,
                actor.parse().expect("actor header"),
            );
        }
        metadata.insert(
            akort_daemon_runtime::server::DEVICE_HEADER,
            self.device.parse().expect("device header"),
        );
        metadata.insert(
            akort_daemon_runtime::server::CREDENTIAL_HEADER,
            self.credential.parse().expect("credential header"),
        );
        Ok(request)
    }
}

impl Caller {
    fn owner(daemon: &AkortDaemon) -> Self {
        Self {
            actor: Some("owner".into()),
            device: "desktop-local".into(),
            credential: daemon.owner_session_token().to_string(),
        }
    }

    fn phone() -> Self {
        Self {
            actor: None,
            device: ids::DEVICE_PHONE.into(),
            credential: ids::DEVICE_PHONE_CREDENTIAL.into(),
        }
    }

    async fn agent(daemon: &AkortDaemon, agent_id: &str, role: &str) -> Self {
        let mission_id = daemon
            .read(|s| {
                s.internal
                    .agents
                    .get(agent_id)
                    .map(|m| m.mission_id.clone())
            })
            .expect("seeded agent");
        let pinned = agent_id.to_owned();
        let pin = daemon.read(|s| s.get::<v1::Pin>(&pinned).map(|p| p.generation));
        let pin = match pin {
            Some(generation) => generation,
            None => {
                let aid = agent_id.to_owned();
                host(daemon, move |tx| {
                    tx.put(v1::Pin {
                        agent_id: aid,
                        generation: 1,
                        ..Default::default()
                    });
                })
                .await;
                1
            }
        };
        let owner_epoch = daemon.read(|s| {
            s.internal
                .missions
                .get(&mission_id)
                .map_or(1, |m| m.owner_epoch)
        });
        let minted = akort_daemon_mcp::mcp::McpTokenAuthority::new()
            .expect("authority")
            .mint_agent_token(
                daemon,
                akort_daemon_mcp::mcp::MintTokenSpec {
                    agent_id: agent_id.into(),
                    role_key: role.into(),
                    mission_id,
                    owner_epoch,
                    pin_generation: pin,
                },
            )
            .await
            .expect("mint agent token");
        Self {
            actor: Some(agent_id.into()),
            device: akort_daemon_kernel::identity::agent_device_id(agent_id),
            credential: minted.bearer.to_string(),
        }
    }
}

type Wire = tonic::service::interceptor::InterceptedService<tonic::transport::Channel, Caller>;

struct Grpc {
    channel: tonic::transport::Channel,
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), akort_daemon_kernel::error::DaemonError>>,
}

impl Grpc {
    async fn start(daemon: &Arc<AkortDaemon>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
            listener,
            daemon.clone(),
            async {
                let _ = stopped.await;
            },
        ));
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .expect("endpoint")
            .connect()
            .await
            .expect("connect");
        Self {
            channel,
            stop,
            server,
        }
    }

    fn pr(&self, caller: &Caller) -> PrServiceClient<Wire> {
        PrServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    fn missions(&self, caller: &Caller) -> MissionServiceClient<Wire> {
        MissionServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    fn artifacts(&self, caller: &Caller) -> ArtifactServiceClient<Wire> {
        ArtifactServiceClient::with_interceptor(self.channel.clone(), caller.clone())
    }

    async fn fetch(&self, caller: &Caller, artifact_id: &str) -> Result<Vec<u8>, tonic::Status> {
        let mut stream = self
            .artifacts(caller)
            .fetch_artifact(v1::FetchArtifactRequest {
                target: Some(local()),
                artifact_id: artifact_id.into(),
                expected_sha256: String::new(),
                offset: 0,
            })
            .await?
            .into_inner();
        let mut bytes = Vec::new();
        while let Some(chunk) = tokio::time::timeout(BOUND, stream.next())
            .await
            .expect("chunk within bound")
        {
            bytes.extend_from_slice(&chunk?.data);
        }
        Ok(bytes)
    }

    async fn stop(self) {
        let _ = self.stop.send(());
        self.server.await.expect("join").expect("serve");
    }
}

async fn list_changes_of(grpc: &Grpc, caller: &Caller) -> Vec<v1::ChangedFile> {
    grpc.pr(caller)
        .list_changes(v1::ListChangesRequest {
            window: list_window(),
            pr_id: FPR.into(),
        })
        .await
        .expect("list changes")
        .into_inner()
        .rows
}

async fn list_hunks_all(grpc: &Grpc, caller: &Caller) -> Vec<v1::Hunk> {
    grpc.pr(caller)
        .list_hunks(v1::ListHunksRequest {
            window: list_window(),
            file_id: String::new(),
        })
        .await
        .expect("list hunks")
        .into_inner()
        .rows
}

fn file_json(
    name: &str,
    old: Option<&str>,
    status: &str,
    (additions, deletions): (u64, u64),
    patch: Option<&str>,
) -> serde_json::Value {
    let mut file = serde_json::json!({
        "filename": name, "status": status, "additions": additions, "deletions": deletions,
    });
    if let Some(old) = old {
        file["previous_filename"] = old.into();
    }
    if let Some(patch) = patch {
        file["patch"] = patch.into();
    }
    file
}

const LIB_PATCH: &str = "@@ -1,3 +1,4 @@\n ctx\n+add\n ctx\n ctx\n@@ -5 +5 @@\n-old\n+new\n";
const NEW_PATCH: &str = "@@ -0,0 +1,3 @@\n+a\n+b\n+c\n";
const GONE_PATCH: &str = "@@ -1,2 +0,0 @@\n-x\n-y\n";

fn forge_files_v1() -> String {
    serde_json::Value::Array(vec![
        file_json("src/new.rs", None, "added", (3, 0), Some(NEW_PATCH)),
        file_json("src/lib.rs", None, "modified", (2, 1), Some(LIB_PATCH)),
        file_json("src/b.rs", Some("src/a.rs"), "renamed", (0, 0), None),
        file_json("src/gone.rs", None, "removed", (0, 2), Some(GONE_PATCH)),
    ])
    .to_string()
}

fn forge_files_v2() -> String {
    serde_json::Value::Array(vec![
        file_json(
            "src/lib.rs",
            None,
            "modified",
            (1, 1),
            Some("@@ -9 +9 @@\n-q\n+r\n"),
        ),
        file_json(
            "docs/readme.md",
            None,
            "added",
            (1, 0),
            Some("@@ -0,0 +1 @@\n+hi\n"),
        ),
    ])
    .to_string()
}

fn script_head(mock: &MockGithub, head: &str, files: &str) {
    mock.on(
        Method::GET,
        &format!("/repos/{SLUG}/pulls/{NUMBER}"),
        &[(200, &pull_json(head, false))],
    );
    mock.on(
        Method::GET,
        &format!("/repos/{SLUG}/commits/{head}/check-runs"),
        &[(200, &checks_json())],
    );
    mock.on(
        Method::GET,
        &format!("/repos/{SLUG}/pulls/{NUMBER}/files"),
        &[(200, files)],
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn changes_hunks_and_markers_follow_the_forge_head_and_unlink_cleans_up() {
    let (_dir, daemon) = seeded("forge-changes").await;
    assert_accepted(&link_as(&daemon, LANE, SLUG, NUMBER).await);
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::WatchPrRequest {
                    meta: meta(entity(FPR), 0),
                    enabled: true,
                },
            )
            .await
            .expect("watch"),
    );
    let mock = MockGithub::start().await;
    script_head(&mock, SHA1, &forge_files_v1());
    let sync = PrSync::new(mock.client(), vault_with_forge_token().await);
    let grpc = Grpc::start(&daemon).await;
    let owner_caller = Caller::owner(&daemon);

    let report = sync.run_once(&daemon).await.expect("run once");
    assert_eq!(report.polled, 1, "{report:?}");
    assert_eq!(
        fpr_row(&daemon).map(|pr| pr.head_sha).as_deref(),
        Some(SHA1)
    );
    for seen in mock.seen() {
        assert_eq!(
            seen.auth.as_deref(),
            Some(format!("Bearer {FORGE_TOKEN}").as_str())
        );
    }

    let files = list_changes_of(&grpc, &owner_caller).await;
    let by_path = |path: &str| {
        files
            .iter()
            .find(|f| f.path == path)
            .unwrap_or_else(|| panic!("{path} missing: {files:?}"))
            .clone()
    };
    assert_eq!(files.len(), 4, "{files:?}");
    let added = by_path("src/new.rs");
    assert_eq!(
        (
            added.change,
            added.additions,
            added.deletions,
            added.hunk_count
        ),
        (Some(v1::FileChangeKind::Added as i32), 3, 0, 1)
    );
    assert_eq!(added.old_path, None);
    assert_eq!(added.pr_id, FPR);
    let lib = by_path("src/lib.rs");
    assert_eq!(
        (lib.change, lib.additions, lib.deletions, lib.hunk_count),
        (Some(v1::FileChangeKind::Modified as i32), 2, 1, 2)
    );
    let renamed = by_path("src/b.rs");
    assert_eq!(renamed.change, Some(v1::FileChangeKind::Renamed as i32));
    assert_eq!(renamed.old_path.as_deref(), Some("src/a.rs"));
    assert_eq!(renamed.hunk_count, 0);
    let gone = by_path("src/gone.rs");
    assert_eq!(
        (gone.change, gone.additions, gone.deletions, gone.hunk_count),
        (Some(v1::FileChangeKind::Deleted as i32), 0, 2, 1)
    );

    let hunks = list_hunks_all(&grpc, &owner_caller).await;
    assert_eq!(hunks.len(), 4, "{hunks:?}");
    let lib_id = lib.r#ref.as_ref().expect("ref").id.clone();
    let mut lib_hunks: Vec<&v1::Hunk> = hunks.iter().filter(|h| h.file_id == lib_id).collect();
    lib_hunks.sort_by_key(|h| h.ordinal);
    assert_eq!(lib_hunks.len(), 2);
    let shape = |h: &v1::Hunk| {
        (
            h.ordinal,
            h.old_start,
            h.old_lines,
            h.new_start,
            h.new_lines,
        )
    };
    assert_eq!(shape(lib_hunks[0]), (0, 1, 3, 1, 4));
    assert_eq!(
        shape(lib_hunks[1]),
        (1, 5, 1, 5, 1),
        "omitted count means 1"
    );
    let bodies = [
        "@@ -1,3 +1,4 @@\n ctx\n+add\n ctx\n ctx\n",
        "@@ -5 +5 @@\n-old\n+new\n",
    ];
    let mut old_body_refs = Vec::new();
    for (hunk, expected) in lib_hunks.iter().zip(bodies) {
        let body_ref = hunk.body_ref.as_ref().expect("body ref");
        assert_eq!(body_ref.kind, "artifacts");
        let bytes = grpc
            .fetch(&owner_caller, &body_ref.id)
            .await
            .expect("fetch body");
        assert_eq!(bytes, expected.as_bytes());
        old_body_refs.push(body_ref.id.clone());
    }
    let gone_hunk = hunks
        .iter()
        .find(|h| Some(&h.file_id) == gone.r#ref.as_ref().map(|r| &r.id))
        .expect("gone hunk");
    assert_eq!(shape(gone_hunk), (0, 1, 2, 0, 0));
    assert!(hunks.iter().all(|h| {
        h.file_id
            != renamed
                .r#ref
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or_default()
    }));

    script_head(&mock, SHA2, &forge_files_v2());
    let report = sync.run_once(&daemon).await.expect("run once at sha2");
    assert_eq!(report.polled, 1, "{report:?}");
    assert_eq!(
        fpr_row(&daemon).map(|pr| pr.head_sha).as_deref(),
        Some(SHA2)
    );
    let files = list_changes_of(&grpc, &owner_caller).await;
    let mut paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
    paths.sort();
    assert_eq!(
        paths,
        ["docs/readme.md", "src/lib.rs"],
        "sha1 rows replaced"
    );
    let hunks = list_hunks_all(&grpc, &owner_caller).await;
    assert_eq!(hunks.len(), 2, "{hunks:?}");
    let replaced = grpc
        .fetch(
            &owner_caller,
            &hunks
                .iter()
                .find(|h| h.old_start == 9)
                .and_then(|h| h.body_ref.clone())
                .expect("sha2 hunk body")
                .id,
        )
        .await
        .expect("fetch sha2 body");
    assert_eq!(replaced, b"@@ -9 +9 @@\n-q\n+r\n");
    for stale in &old_body_refs {
        assert!(
            grpc.fetch(&owner_caller, stale).await.is_err(),
            "sha1 body {stale} is gone"
        );
    }

    host(&daemon, |tx| {
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", "transcript-marker-pr", 1)),
            thread_id: ids::THREAD_MAP_VIEW.into(),
            turn_id: "turn-marker-pr".into(),
            ordinal: 9_100,
            body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
                marker_id: "marker-pr".into(),
                label: "PR head moved".into(),
            })),
            ..Default::default()
        });
    })
    .await;
    let markers = grpc
        .missions(&owner_caller)
        .list_markers(v1::ListMarkersRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    thread_id: Some(ids::THREAD_MAP_VIEW.into()),
                    ..local()
                }),
                page: Some(v1::PageRequest {
                    page_size: 50,
                    page_token: String::new(),
                }),
                ..Default::default()
            }),
        })
        .await
        .expect("list markers")
        .into_inner()
        .rows;
    assert_eq!(markers.len(), 1, "{markers:?}");
    assert_eq!(markers[0].label, "PR head moved");
    assert_eq!(markers[0].ordinal, 9_100);

    assert_accepted(&approve_pr_id(&daemon, SHA2).await);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM outbox WHERE target_kind = 'prs' AND state = 'pending'"
        ),
        1
    );
    assert_accepted(&unlink_at(&daemon, entity(FPR), pr_revision_of(&daemon)).await);
    assert_eq!(
        count(
            &daemon,
            &format!("SELECT COUNT(*) FROM pr_changes WHERE pr_id = '{FPR}'")
        ),
        0
    );
    assert_eq!(
        count(
            &daemon,
            &format!("SELECT COUNT(*) FROM pr_hunks WHERE pr_id = '{FPR}'")
        ),
        0
    );
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM outbox WHERE target_kind = 'prs' AND state = 'pending'"
        ),
        0,
        "unlink cancels the undelivered forge write"
    );
    assert!(list_changes_of(&grpc, &owner_caller).await.is_empty());
    assert!(list_hunks_all(&grpc, &owner_caller).await.is_empty());

    grpc.stop().await;
    mock.stop();
    shutdown(daemon);
}

async fn approve_pr_id(daemon: &AkortDaemon, head: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::ApprovePrRequest {
                meta: meta(entity(FPR), 0),
                head_sha: head.into(),
            },
        )
        .await
        .expect("approve pr")
}

fn forge_outbox_done(daemon: &AkortDaemon) -> i64 {
    count(
        daemon,
        "SELECT COUNT(*) FROM outbox WHERE kind LIKE 'forge_%' AND state = 'done'",
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn reply_resolve_and_approve_reach_github_through_the_outbox_worker() {
    let (_dir, daemon) = forge_linked("forge-writes").await;
    put_thread_of(&daemon, "501", false).await;
    put_thread_of(&daemon, "PRRT_kwDOthread", false).await;
    let mock = MockGithub::start().await;
    mock.on(
        Method::POST,
        &format!("/repos/{SLUG}/pulls/{NUMBER}/comments/501/replies"),
        &[(201, "{}")],
    );
    mock.on(Method::POST, "/graphql", &[(200, r#"{"data":{}}"#)]);
    mock.on(
        Method::POST,
        &format!("/repos/{SLUG}/pulls/{NUMBER}/reviews"),
        &[(200, "{}")],
    );

    for (thread, text) in [
        ("501", "numeric reply"),
        ("PRRT_kwDOthread", "graphql reply"),
    ] {
        let body = stage_for(&daemon, entity(thread), text).await;
        let receipt = daemon
            .submit(
                &owner(),
                v1::ReplyRequest {
                    meta: meta(entity(thread), 0),
                    thread_id: thread.into(),
                    head_sha: HEAD.into(),
                    message_ref: Some(body),
                },
            )
            .await
            .expect("reply");
        assert_accepted(&receipt);
    }
    for resolved in [true, false] {
        let receipt = daemon
            .submit(
                &owner(),
                v1::ResolveThreadRequest {
                    meta: meta(entity("PRRT_kwDOthread"), 0),
                    thread_id: "PRRT_kwDOthread".into(),
                    resolved,
                },
            )
            .await
            .expect("resolve");
        assert_accepted(&receipt);
    }
    assert_accepted(&approve_pr_id(&daemon, HEAD).await);
    assert!(
        mock.seen().is_empty(),
        "nothing is sent before the worker runs"
    );

    let worker = Worker::spawn(
        &daemon,
        &mock,
        vault_with_forge_token().await,
        Duration::from_millis(10),
    );
    settled(&daemon, "five forge writes delivered", || {
        forge_outbox_done(&daemon) == 5
    })
    .await;
    worker.stop().await;

    let seen = mock.seen();
    assert_eq!(seen.len(), 5, "{seen:?}");
    let bearer = format!("Bearer {FORGE_TOKEN}");
    assert!(
        seen.iter()
            .all(|s| s.auth.as_deref() == Some(bearer.as_str()))
    );
    assert!(seen.iter().all(|s| s.method == Method::POST));
    assert_eq!(
        seen[0].target,
        format!("/repos/{SLUG}/pulls/{NUMBER}/comments/501/replies")
    );
    assert_eq!(seen[0].body, serde_json::json!({ "body": "numeric reply" }));
    assert_eq!(seen[1].target, "/graphql");
    assert!(
        seen[1].body["query"]
            .as_str()
            .is_some_and(|q| q.contains("addPullRequestReviewThreadReply"))
    );
    assert_eq!(
        seen[1].body["variables"],
        serde_json::json!({ "thread": "PRRT_kwDOthread", "body": "graphql reply" })
    );
    let query = |s: &Seen| s.body["query"].as_str().unwrap_or_default().to_owned();
    assert!(query(&seen[2]).contains("{ resolveReviewThread("));
    assert!(query(&seen[3]).contains("{ unresolveReviewThread("));
    for resolve in &seen[2..4] {
        assert_eq!(resolve.target, "/graphql");
        assert_eq!(
            resolve.body["variables"],
            serde_json::json!({ "thread": "PRRT_kwDOthread" })
        );
    }
    assert_eq!(
        seen[4].target,
        format!("/repos/{SLUG}/pulls/{NUMBER}/reviews")
    );
    assert_eq!(
        seen[4].body,
        serde_json::json!({ "commit_id": HEAD, "event": "APPROVE" })
    );
    shutdown(daemon);
    mock.stop();
}

async fn put_thread_of(daemon: &AkortDaemon, id: &str, resolved: bool) {
    let id = id.to_owned();
    host(daemon, move |tx| {
        let r#ref = Some(tx.make_ref("review_threads", &id, 1));
        tx.put(v1::ReviewThread {
            r#ref,
            pr_id: FPR.into(),
            resolved,
            comment_count: 1,
            ..Default::default()
        });
        let mut pr = tx.get::<v1::PullRequest>(FPR).cloned().expect("pr");
        if !resolved {
            pr.unresolved_count += 1;
        }
        tx.put(pr);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_merge_cancels_a_pending_approval_so_github_never_sees_it() {
    let (_dir, daemon) = forge_linked("forge-withdraw-approve").await;
    let mock = MockGithub::start().await;
    mock.on(
        Method::POST,
        &format!("/repos/{SLUG}/pulls/{NUMBER}/reviews"),
        &[(200, "{}")],
    );
    assert_accepted(&approve_pr_id(&daemon, HEAD).await);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM outbox WHERE kind = 'forge_approve' AND state = 'pending'"
        ),
        1
    );
    let revision = pr_revision_of(&daemon);
    let withdrawn = daemon
        .submit(
            &owner(),
            v1::WithdrawMergeRequest {
                meta: meta(entity(FPR), revision),
                head_sha: HEAD.into(),
            },
        )
        .await
        .expect("withdraw");
    assert_accepted(&withdrawn);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM outbox WHERE kind = 'forge_approve'"
        ),
        0,
        "the unclaimed approval is cancelled"
    );

    let worker = Worker::spawn(
        &daemon,
        &mock,
        vault_with_forge_token().await,
        Duration::from_millis(10),
    );
    tokio::time::timeout(BOUND, daemon.outbox_worker_parked())
        .await
        .expect("worker parks on an empty outbox");
    assert!(
        mock.hits(
            Method::POST,
            &format!("/repos/{SLUG}/pulls/{NUMBER}/reviews")
        )
        .is_empty(),
        "no approval request reached GitHub"
    );

    assert_accepted(&approve_pr_id(&daemon, HEAD).await);
    settled(&daemon, "the later approval is delivered", || {
        forge_outbox_done(&daemon) == 1
    })
    .await;
    worker.stop().await;
    assert_eq!(
        mock.hits(
            Method::POST,
            &format!("/repos/{SLUG}/pulls/{NUMBER}/reviews")
        )
        .len(),
        1,
        "only the approval made after the withdrawal is sent"
    );
    shutdown(daemon);
    mock.stop();
}

fn pr_revision_of(daemon: &AkortDaemon) -> u64 {
    fpr_row(daemon).map_or(0, |pr| pr.r#ref.map_or(0, |r| r.revision))
}

// ---- LandLane: Verify -> Merge -> Cleanup against the mock forge ----

fn land_key() -> String {
    format!("land:{SLUG}:{NUMBER}:{HEAD}")
}

fn land_state(daemon: &AkortDaemon) -> Option<String> {
    use rusqlite::OptionalExtension;
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    conn.query_row(
        "SELECT state FROM outbox WHERE intent_key = ?1",
        [land_key()],
        |row| row.get(0),
    )
    .optional()
    .expect("landing intent")
}

fn stage_states_of(daemon: &AkortDaemon) -> Vec<Option<v1::LandingStageState>> {
    daemon.read(|s| {
        (0..3)
            .map(|i| {
                s.get::<v1::LandingStage>(&format!("{}:{i}", land_key()))
                    .and_then(|stage| stage.state)
                    .and_then(|raw| v1::LandingStageState::try_from(raw).ok())
            })
            .collect()
    })
}

fn lane_done(daemon: &AkortDaemon) -> bool {
    daemon.read(|s| s.internal.nodes.get(LANE).is_some_and(|meta| meta.done))
}

fn lane_locks(daemon: &AkortDaemon) -> usize {
    daemon.read(|s| {
        s.rows::<v1::FileLock>()
            .values()
            .filter(|lock| lock.holder_lane_id == LANE)
            .count()
    })
}

async fn landable(name: &str) -> (TestDir, Arc<AkortDaemon>) {
    let (dir, daemon) = forge_linked(name).await;
    put_witness(&daemon, HEAD).await;
    host(&daemon, |tx| {
        let id = format!("check-{FPR}-ci");
        let r#ref = Some(tx.make_ref("pr_checks", &id, 1));
        tx.put(v1::PrCheck {
            r#ref,
            pr_id: FPR.into(),
            name: "ci".into(),
            status: Some(v1::CheckStatus::Success as i32),
            head_sha: HEAD.into(),
            ..Default::default()
        });
        let mut node = tx.get::<v1::PlanNode>(LANE).cloned().expect("lane");
        node.verdict = Some(v1::Verdict::Approve as i32);
        node.reviewed_sha = Some(HEAD.into());
        node.revision += 1;
        let evidence_revision = node.evidence_revision;
        tx.put(node);
        tx.internal()
            .nodes
            .entry(LANE.to_owned())
            .or_default()
            .attestation = Some(akort_daemon_kernel::state::Attestation {
            head_sha: HEAD.into(),
            passed: Some(true),
            evidence_revision,
            ..Default::default()
        });
        tx.put(v1::FileLock {
            r#ref: Some(tx.make_ref("file_locks", "acme/atlas-app:src/lib.rs", 1)),
            repo_id: SLUG.into(),
            canonical_path: "src/lib.rs".into(),
            holder_lane_id: LANE.into(),
            ownership_version: 1,
            ..Default::default()
        });
    })
    .await;
    (dir, daemon)
}

async fn land(daemon: &AkortDaemon) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::LandLaneRequest {
                meta: meta(node(LANE), node_revision(daemon, LANE)),
                head_sha: HEAD.into(),
                attestation_ref: None,
            },
        )
        .await
        .expect("land lane")
}

fn merge_path() -> String {
    format!("/repos/{SLUG}/pulls/{NUMBER}/merge")
}

fn assert_merge_request(seen: &Seen) {
    assert_eq!(
        seen.auth.as_deref(),
        Some(format!("Bearer {FORGE_TOKEN}").as_str())
    );
    assert_eq!(seen.body["sha"], HEAD, "the merge is bound to the head");
    assert_eq!(seen.body["merge_method"], "squash");
}

fn assert_landed(daemon: &AkortDaemon) {
    assert_eq!(fpr_queue(daemon), Some(v1::MergeQueueState::Merged));
    assert_eq!(
        stage_states_of(daemon),
        vec![Some(v1::LandingStageState::Succeeded); 3]
    );
    assert_eq!(lane_locks(daemon), 0, "cleanup releases the lane's locks");
    assert!(lane_done(daemon), "cleanup completes the plan node");
    assert_eq!(land_state(daemon).as_deref(), Some("done"));
}

#[tokio::test(flavor = "multi_thread")]
async fn land_lane_verifies_merges_and_cleans_up_through_the_worker() {
    let (_dir, daemon) = landable("land-happy").await;
    assert_eq!(lane_locks(&daemon), 1);
    let mock = MockGithub::start().await;
    mock.on(Method::PUT, &merge_path(), &[(200, r#"{"merged":true}"#)]);
    assert_accepted(&land(&daemon).await);
    assert_eq!(land_state(&daemon).as_deref(), Some("pending"));

    let worker = Worker::spawn(
        &daemon,
        &mock,
        vault_with_forge_token().await,
        Duration::from_millis(10),
    );
    settled(&daemon, "landing done", || {
        land_state(&daemon).as_deref() == Some("done")
    })
    .await;
    worker.stop().await;

    let puts = mock.hits(Method::PUT, &merge_path());
    assert_eq!(puts.len(), 1, "{puts:?}");
    assert_merge_request(&puts[0]);
    assert_landed(&daemon);
    shutdown(daemon);
    mock.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_head_409_fails_the_merge_stage_and_never_completes_the_lane() {
    let (_dir, daemon) = landable("land-stale").await;
    let mock = MockGithub::start().await;
    mock.on(
        Method::PUT,
        &merge_path(),
        &[(409, r#"{"message":"Head branch was modified"}"#)],
    );
    assert_accepted(&land(&daemon).await);
    let worker = Worker::spawn(
        &daemon,
        &mock,
        vault_with_forge_token().await,
        Duration::from_millis(10),
    );
    settled(&daemon, "landing settles as failed", || {
        land_state(&daemon).as_deref() == Some("done")
    })
    .await;
    assert_eq!(
        stage_states_of(&daemon),
        vec![
            Some(v1::LandingStageState::Succeeded),
            Some(v1::LandingStageState::Failed),
            Some(v1::LandingStageState::Pending),
        ]
    );
    assert_eq!(fpr_queue(&daemon), Some(v1::MergeQueueState::Failed));
    assert!(!lane_done(&daemon));
    assert_eq!(
        lane_locks(&daemon),
        1,
        "a failed landing keeps the lane's locks"
    );
    assert_eq!(mock.hits(Method::PUT, &merge_path()).len(), 1);

    mock.on(Method::PUT, &merge_path(), &[(200, r#"{"merged":true}"#)]);
    let retry = daemon
        .submit(
            &owner(),
            v1::RetryLandingRequest {
                meta: meta(node(LANE), 0),
                stage_receipt: Some(v1::Ref {
                    kind: "landing_stages".into(),
                    id: format!("{}:1", land_key()),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("retry landing");
    assert_accepted(&retry);
    settled(&daemon, "retried landing completes", || lane_done(&daemon)).await;
    worker.stop().await;
    let puts = mock.hits(Method::PUT, &merge_path());
    assert_eq!(puts.len(), 2, "{puts:?}");
    assert_merge_request(&puts[1]);
    assert_landed(&daemon);
    shutdown(daemon);
    mock.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_405_for_an_already_merged_head_settles_idempotently() {
    let (_dir, daemon) = landable("land-405").await;
    let mock = MockGithub::start().await;
    mock.on(
        Method::PUT,
        &merge_path(),
        &[(405, r#"{"message":"already merged"}"#)],
    );
    mock.on(
        Method::GET,
        &format!("/repos/{SLUG}/pulls/{NUMBER}"),
        &[(200, &pull_json(HEAD, true))],
    );
    assert_accepted(&land(&daemon).await);
    let worker = Worker::spawn(
        &daemon,
        &mock,
        vault_with_forge_token().await,
        Duration::from_millis(10),
    );
    settled(&daemon, "landing done", || lane_done(&daemon)).await;
    worker.stop().await;
    assert_eq!(mock.hits(Method::PUT, &merge_path()).len(), 1);
    assert!(
        !mock
            .hits(Method::GET, &format!("/repos/{SLUG}/pulls/{NUMBER}"))
            .is_empty(),
        "the forge was asked whether the head already merged"
    );
    assert_landed(&daemon);
    shutdown(daemon);
    mock.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transient_503_is_retried_until_the_merge_lands() {
    let (_dir, daemon) = landable("land-503").await;
    let mock = MockGithub::start().await;
    mock.on(
        Method::PUT,
        &merge_path(),
        &[(503, "{}"), (200, r#"{"merged":true}"#)],
    );
    assert_accepted(&land(&daemon).await);
    let worker = Worker::spawn(
        &daemon,
        &mock,
        vault_with_forge_token().await,
        Duration::from_millis(10),
    );
    settled(&daemon, "landing done after the retry", || {
        lane_done(&daemon)
    })
    .await;
    worker.stop().await;
    let puts = mock.hits(Method::PUT, &merge_path());
    assert_eq!(puts.len(), 2, "{puts:?}");
    puts.iter().for_each(assert_merge_request);
    assert_landed(&daemon);
    shutdown(daemon);
    mock.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_202_merge_is_observed_merged_on_the_next_drain() {
    let (_dir, daemon) = landable("land-202").await;
    let mock = MockGithub::start().await;
    mock.on(
        Method::PUT,
        &merge_path(),
        &[(202, r#"{"message":"queued"}"#)],
    );
    mock.on(
        Method::GET,
        &format!("/repos/{SLUG}/pulls/{NUMBER}"),
        &[(200, &pull_json(HEAD, false))],
    );
    assert_accepted(&land(&daemon).await);
    let vault = vault_with_forge_token().await;
    let worker = Worker::spawn(&daemon, &mock, vault.clone(), Duration::from_secs(3600));
    settled(&daemon, "merge queued", || {
        fpr_queue(&daemon) == Some(v1::MergeQueueState::Queued)
    })
    .await;
    assert_eq!(
        stage_states_of(&daemon),
        vec![
            Some(v1::LandingStageState::Succeeded),
            Some(v1::LandingStageState::Running),
            Some(v1::LandingStageState::Pending),
        ]
    );
    assert!(!lane_done(&daemon));
    assert_eq!(land_state(&daemon).as_deref(), Some("pending"));

    mock.on(
        Method::GET,
        &format!("/repos/{SLUG}/pulls/{NUMBER}"),
        &[(200, &pull_json(HEAD, true))],
    );
    let sync = PrSync::new(mock.client(), vault);
    let report = sync.drain_outbox(&daemon).await.expect("next drain");
    assert_eq!(report.completed, 1, "{report:?}");
    worker.stop().await;
    assert_eq!(
        mock.hits(Method::PUT, &merge_path()).len(),
        1,
        "the queued merge is observed, never re-sent"
    );
    assert_landed(&daemon);
    shutdown(daemon);
    mock.stop();
}

// ---- Attachments from the owner and a paired device ----

async fn idle_coordinator(daemon: &AkortDaemon) {
    host(daemon, |tx| {
        let backlog: Vec<String> = tx
            .rows::<v1::QueueItem>()
            .iter()
            .filter(|(_, item)| item.thread_id == ids::THREAD_COORDINATOR)
            .map(|(id, _)| id.clone())
            .collect();
        for id in backlog {
            tx.remove::<v1::QueueItem>(&id);
        }
        let waves: Vec<String> = tx
            .rows::<v1::Wave>()
            .iter()
            .filter(|(_, wave)| wave.parent_id == ids::AGENT_COORDINATOR)
            .map(|(id, _)| id.clone())
            .collect();
        for id in waves {
            tx.remove::<v1::Wave>(&id);
        }
    })
    .await;
}

fn coordinator_target() -> v1::Target {
    v1::Target {
        mission_id: Some(ids::MISSION_LIVE.into()),
        thread_id: Some(ids::THREAD_COORDINATOR.into()),
        entity_id: Some(ids::AGENT_COORDINATOR.into()),
        ..local()
    }
}

fn meta_for(caller: &Caller, target: v1::Target) -> Option<v1::CommandMeta> {
    meta(target, 0).map(|mut m| {
        m.device_id = caller.device.clone();
        m
    })
}

async fn send_with_attachment(
    grpc: &Grpc,
    caller: &Caller,
    text: &str,
    filename: &str,
    data: &[u8],
) -> (String, v1::UploadArtifactResponse) {
    let uploaded = grpc
        .artifacts(caller)
        .upload_artifact(v1::UploadArtifactRequest {
            target: Some(local()),
            media_type: "text/plain".into(),
            filename: filename.into(),
            data: data.to_vec(),
            thread_id: None,
            mission_id: None,
        })
        .await
        .expect("upload")
        .into_inner();
    let mut missions = grpc.missions(caller);
    let staged = missions
        .stage_batch(v1::StageBatchRequest {
            meta: meta_for(caller, coordinator_target()),
            batch_id: rid(),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
            chunk: text.as_bytes().to_vec(),
            final_chunk: true,
        })
        .await
        .expect("stage")
        .into_inner()
        .result
        .expect("staged ref");
    let receipt = missions
        .send(v1::SendRequest {
            meta: meta_for(caller, coordinator_target()),
            message_ref: Some(staged),
            attachment_refs: vec![uploaded.artifact_ref.clone().expect("artifact ref")],
            ..Default::default()
        })
        .await
        .expect("send with attachments")
        .into_inner();
    assert!(
        matches!(
            phase(&receipt),
            v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed
        ),
        "send by {} refused: {receipt:?}",
        caller.device
    );
    (receipt.result.expect("transcript ref").id, uploaded)
}

#[tokio::test(flavor = "multi_thread")]
async fn owner_and_device_attachments_are_readable_by_the_mission_only_and_emit_one_event() {
    let (_dir, daemon) = seeded("attachments-owner-device").await;
    idle_coordinator(&daemon).await;
    let grpc = Grpc::start(&daemon).await;
    let owner_caller = Caller::owner(&daemon);
    let phone = Caller::phone();
    assert!(
        daemon.read(|s| s.get::<v1::Device>(ids::DEVICE_PHONE).is_some()),
        "the phone is a paired device row"
    );

    let (owner_item, owner_art) = send_with_attachment(
        &grpc,
        &owner_caller,
        "from the owner",
        "owner.txt",
        b"owner bytes",
    )
    .await;
    daemon.drain_agent_outbox(&IdleRunner).await.expect("drain");
    host(&daemon, |tx| {
        let mut agent = tx
            .get::<v1::Agent>(ids::AGENT_COORDINATOR)
            .cloned()
            .expect("coordinator");
        agent.state = Some(v1::AgentState::Waiting as i32);
        if let Some(r) = agent.r#ref.as_mut() {
            r.revision += 1;
        }
        tx.put(agent);
    })
    .await;
    let (device_item, device_art) = send_with_attachment(
        &grpc,
        &phone,
        "from the phone",
        "phone.txt",
        b"device bytes",
    )
    .await;
    let owner_id = owner_art.artifact_ref.as_ref().expect("ref").id.clone();
    let device_id = device_art.artifact_ref.as_ref().expect("ref").id.clone();

    let member = Caller::agent(&daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    assert_eq!(
        grpc.fetch(&member, &owner_id)
            .await
            .expect("mission agent reads owner file"),
        b"owner bytes"
    );
    assert_eq!(
        grpc.fetch(&member, &device_id)
            .await
            .expect("mission agent reads device file"),
        b"device bytes"
    );
    let foreign = Caller::agent(&daemon, "agent-sr-root", "coordinator").await;
    for id in [&owner_id, &device_id] {
        let denied = grpc.fetch(&foreign, id).await.expect_err("foreign mission");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied, "{denied:?}");
    }

    let events = stored::all_events(&daemon, 100_000).await;
    for (item_id, artifact_id, size) in
        [(&owner_item, &owner_id, 11), (&device_item, &device_id, 12)]
    {
        let emitted: Vec<&v1::TranscriptItem> = events
            .iter()
            .filter_map(|(_, event, _)| match &event.change {
                Some(v1::event::Change::TranscriptItem(item))
                    if item.r#ref.as_ref().is_some_and(|r| &r.id == item_id) =>
                {
                    Some(item)
                }
                _ => None,
            })
            .collect();
        assert_eq!(emitted.len(), 1, "one event for {item_id}: {emitted:?}");
        assert_eq!(emitted[0].attachments.len(), 1, "{:?}", emitted[0]);
        assert_eq!(&emitted[0].attachments[0].id, artifact_id);
        assert_eq!(emitted[0].attachments[0].byte_size, size);
    }

    grpc.stop().await;
    shutdown(daemon);
}

// ---- Round 1 review regressions ----

/// Normalises an agent submit outcome: a transport status or a rejected receipt both become the refusing code.
fn refusal(outcome: Result<v1::Receipt, tonic::Status>) -> v1::IssueCode {
    match outcome {
        Err(status) => match status.code() {
            tonic::Code::PermissionDenied => v1::IssueCode::PermissionDenied,
            tonic::Code::InvalidArgument => v1::IssueCode::InvalidArgument,
            other => panic!("unexpected status {other:?}: {status:?}"),
        },
        Ok(receipt) => {
            assert_eq!(phase(&receipt), v1::ReceiptPhase::Rejected, "{receipt:?}");
            issue(&receipt).expect("rejection carries an issue")
        }
    }
}

async fn seed_chunked_artifact(daemon: &AkortDaemon, id: &str, author: Option<&str>, text: &str) {
    let (id, author, data) = (
        id.to_owned(),
        author.map(str::to_owned),
        text.as_bytes().to_vec(),
    );
    host(daemon, move |tx| {
        if let Some(author_id) = author {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", &id, 1)),
                media_type: "text/plain".into(),
                size_bytes: data.len() as u64,
                author_id,
                ..Default::default()
            });
        }
        let chunk_id = format!("{id}/0");
        tx.put(v1::Chunk {
            r#ref: Some(tx.make_ref("chunks", &chunk_id, 1)),
            ordinal: 0,
            data,
            ..Default::default()
        });
    })
    .await;
}

async fn stage_as(daemon: &AkortDaemon, agent: &Actor, target: v1::Target, text: &str) -> v1::Ref {
    let mut m = meta(target, 0);
    if let Some(m) = m.as_mut() {
        m.device_id = agent.device.clone();
    }
    daemon
        .submit(
            agent,
            v1::StageBatchRequest {
                meta: m,
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
                chunk: text.as_bytes().to_vec(),
                final_chunk: true,
            },
        )
        .await
        .expect("agent stage")
        .result
        .expect("staged ref")
}

fn artifact_ref(id: &str, environment_id: &str) -> v1::Ref {
    v1::Ref {
        kind: "artifacts".into(),
        id: id.into(),
        environment_id: environment_id.into(),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn reply_never_exfiltrates_foreign_orphan_off_env_or_oversized_bodies_but_sends_a_readable_one()
 {
    let (_dir, daemon) = forge_linked("reply-exfil").await;
    put_thread_of(&daemon, "501", false).await;
    seed_chunked_artifact(
        &daemon,
        "foreign-art",
        Some("agent-sr-root"),
        "foreign mission secret",
    )
    .await;
    seed_chunked_artifact(&daemon, "orphan-art", None, "orphan chunk secret").await;
    seed_chunked_artifact(
        &daemon,
        "same-art",
        Some(ids::AGENT_EVENTS),
        "same mission body",
    )
    .await;
    let big = "x".repeat(64 * 1024 + 1);
    seed_chunked_artifact(&daemon, "big-art", Some(ids::AGENT_EVENTS), &big).await;

    let agent = mint_pr_agent(
        &daemon,
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
    )
    .await;
    let mock = MockGithub::start().await;
    mock.on(
        Method::POST,
        &format!("/repos/{SLUG}/pulls/{NUMBER}/comments/501/replies"),
        &[(201, "{}")],
    );
    let reply_with = |message_ref: v1::Ref| {
        let mut m = meta(entity("501"), 0);
        if let Some(m) = m.as_mut() {
            m.device_id = agent.device.clone();
        }
        daemon.submit(
            &agent,
            v1::ReplyRequest {
                meta: m,
                thread_id: "501".into(),
                head_sha: HEAD.into(),
                message_ref: Some(message_ref),
            },
        )
    };
    let reply_outbox = || {
        count(
            &daemon,
            "SELECT COUNT(*) FROM outbox WHERE kind = 'forge_reply'",
        )
    };

    assert_eq!(
        refusal(reply_with(artifact_ref("foreign-art", "")).await),
        v1::IssueCode::PermissionDenied
    );
    assert_eq!(
        refusal(reply_with(artifact_ref("orphan-art", "")).await),
        v1::IssueCode::PermissionDenied
    );
    assert_eq!(
        refusal(reply_with(artifact_ref("same-art", "other-env")).await),
        v1::IssueCode::InvalidArgument
    );
    assert_eq!(
        refusal(reply_with(artifact_ref("big-art", "")).await),
        v1::IssueCode::InvalidArgument
    );
    let staged_big = stage_as(&daemon, &agent, entity("501"), &big).await;
    assert_eq!(
        refusal(reply_with(staged_big).await),
        v1::IssueCode::InvalidArgument
    );
    assert_eq!(reply_outbox(), 0, "no refused reply was enqueued");
    assert!(mock.seen().is_empty(), "GitHub saw nothing");

    assert_accepted(
        &reply_with(artifact_ref("same-art", ""))
            .await
            .expect("readable artifact reply"),
    );
    let staged = stage_as(&daemon, &agent, entity("501"), "same mission staged").await;
    assert_accepted(&reply_with(staged).await.expect("staged reply"));
    assert_eq!(reply_outbox(), 2);

    let worker = Worker::spawn(
        &daemon,
        &mock,
        vault_with_forge_token().await,
        Duration::from_millis(10),
    );
    settled(&daemon, "both readable replies delivered", || {
        forge_outbox_done(&daemon) == 2
    })
    .await;
    worker.stop().await;
    let bodies: Vec<_> = mock.seen().iter().map(|s| s.body["body"].clone()).collect();
    assert_eq!(
        bodies,
        vec![
            serde_json::json!("same mission body"),
            serde_json::json!("same mission staged")
        ]
    );
    shutdown(daemon);
    mock.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_merge_is_refused_once_a_202_merge_is_dispatched_and_the_landing_still_completes()
{
    let (_dir, daemon) = landable("land-202-withdraw").await;
    let mock = MockGithub::start().await;
    let pull = format!("/repos/{SLUG}/pulls/{NUMBER}");
    mock.on(
        Method::PUT,
        &merge_path(),
        &[(202, r#"{"message":"queued"}"#)],
    );
    mock.on(Method::GET, &pull, &[(200, &pull_json(HEAD, false))]);
    assert_accepted(&land(&daemon).await);
    let vault = vault_with_forge_token().await;
    let worker = Worker::spawn(&daemon, &mock, vault.clone(), Duration::from_secs(3600));
    settled(&daemon, "merge queued", || {
        fpr_queue(&daemon) == Some(v1::MergeQueueState::Queued)
    })
    .await;
    let before = stage_states_of(&daemon);
    assert_eq!(
        before,
        vec![
            Some(v1::LandingStageState::Succeeded),
            Some(v1::LandingStageState::Running),
            Some(v1::LandingStageState::Pending),
        ]
    );
    assert_eq!(land_state(&daemon).as_deref(), Some("pending"));

    let withdrawn = daemon
        .submit(
            &owner(),
            v1::WithdrawMergeRequest {
                meta: meta(entity(FPR), pr_revision_of(&daemon)),
                head_sha: HEAD.into(),
            },
        )
        .await
        .expect("withdraw");
    assert_rejected(&withdrawn, v1::IssueCode::GateBlocked);
    assert_eq!(stage_states_of(&daemon), before, "stages are untouched");
    assert_eq!(land_state(&daemon).as_deref(), Some("pending"));
    assert_eq!(fpr_queue(&daemon), Some(v1::MergeQueueState::Queued));

    mock.on(Method::GET, &pull, &[(200, &pull_json(HEAD, true))]);
    let report = PrSync::new(mock.client(), vault)
        .drain_outbox(&daemon)
        .await
        .expect("next drain");
    assert_eq!(report.completed, 1, "{report:?}");
    worker.stop().await;
    assert_eq!(mock.hits(Method::PUT, &merge_path()).len(), 1);
    assert_landed(&daemon);
    shutdown(daemon);
    mock.stop();
}

#[tokio::test(flavor = "multi_thread")]
async fn unlinking_one_pr_keeps_a_pr_hunk_artifact_another_pr_still_references() {
    let (_dir, daemon) = seeded("unlink-shared-hunk").await;
    add_lane(&daemon, OTHER_LANE).await;
    assert_accepted(&link_as(&daemon, LANE, SLUG, NUMBER).await);
    assert_accepted(&link_as(&daemon, OTHER_LANE, SLUG, NUMBER + 1).await);
    let second = format!("pr-{SLUG}-{}", NUMBER + 1);
    let shared = "pr-hunk-shared";
    seed_chunked_artifact(&daemon, shared, Some("host"), "@@ -1 +1 @@\n-a\n+b\n").await;
    host(&daemon, move |tx| {
        let mut artifact = tx.get::<v1::Artifact>(shared).cloned().expect("artifact");
        artifact.media_type = "text/x-diff".into();
        tx.put(artifact);
        for (pr_id, n) in [(FPR.to_owned(), 1), (second, 2)] {
            tx.sql()
                .execute(
                    "INSERT INTO pr_changes (file_id, pr_id, path, change_kind, hunk_count, updated_at_ms)
                     VALUES (?1, ?2, 'src/lib.rs', 'modified', 1, 1)",
                    rusqlite::params![format!("file-{n}"), pr_id],
                )
                .expect("change");
            tx.sql()
                .execute(
                    "INSERT INTO pr_hunks (hunk_id, file_id, pr_id, ordinal, old_start, old_lines, new_start, new_lines, body_ref_kind, body_ref_id, updated_at_ms)
                     VALUES (?1, ?2, ?3, 0, 1, 1, 1, 1, 'artifacts', ?4, 1)",
                    rusqlite::params![format!("hunk-{n}"), format!("file-{n}"), pr_id, shared],
                )
                .expect("hunk");
        }
    })
    .await;

    assert_accepted(&unlink_at(&daemon, entity(FPR), pr_revision_of(&daemon)).await);
    assert!(fpr_row(&daemon).is_none());
    assert_eq!(
        count(
            &daemon,
            &format!("SELECT COUNT(*) FROM pr_hunks WHERE pr_id = '{FPR}'")
        ),
        0
    );
    daemon.read(|s| {
        assert!(s.get::<v1::Artifact>(shared).is_some(), "artifact survives");
        assert!(
            s.get::<v1::Chunk>(&format!("{shared}/0")).is_some(),
            "chunk survives"
        );
    });
    assert_eq!(
        count(
            &daemon,
            &format!("SELECT COUNT(*) FROM pr_hunks WHERE body_ref_id = '{shared}'")
        ),
        1
    );
    let grpc = Grpc::start(&daemon).await;
    let body = grpc
        .fetch(&Caller::owner(&daemon), shared)
        .await
        .expect("second PR's hunk body stays readable");
    assert_eq!(body, b"@@ -1 +1 @@\n-a\n+b\n");
    grpc.stop().await;
    shutdown(daemon);
}
