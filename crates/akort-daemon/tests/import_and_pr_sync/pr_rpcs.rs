// SPDX-License-Identifier: AGPL-3.0-only
//! `UnlinkPr`, `WithdrawMerge` and `GenerateGuide`: the reverse states of PR linking and landing, and the deterministic review guide.

use akort_daemon::fixture::ids;
use akort_daemon::storage::{LaneCompletionWitness, Tx, record_lane_completion_witness};
use akort_daemon::v1;
use akort_daemon::v1::pr_service_client::PrServiceClient;
use akort_daemon::{Actor, AkortDaemon, mission};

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
        assert!(
            akort_daemon::plan_engine::review_gates::lane_pr(s, LANE).is_none(),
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
        let viewer = akort_daemon::authz::Viewer::new(&outsider, None, None);
        let visible = |pr_id: &str| akort_daemon::authz::agent_can_see_pr_id(s, &viewer, pr_id);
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
    let server = tokio::spawn(akort_daemon::serve_with_shutdown(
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
            let viewer = akort_daemon::authz::Viewer::new(actor, None, None);
            s.rows::<v1::GuideEntry>()
                .values()
                .filter(|e| akort_daemon::authz::agent_can_see_pr_id(s, &viewer, &e.pr_id))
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
    let minted = akort_daemon::mcp::McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            akort_daemon::mcp::MintTokenSpec {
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
