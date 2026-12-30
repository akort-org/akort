// SPDX-License-Identifier: AGPL-3.0-only
//! Wave 4B.6: red-first TDD in the built-in role guidelines and `red_before_green` evidence.

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_kernel::storage::{LaneCompletionWitness, read_lane_completion_witness};
use akort_daemon_mcp::mcp::{
    MAX_COORDINATOR_SCHEMA_TOKENS, MAX_WORKER_SCHEMA_TOKENS, build_role_instructions,
    estimate_schema_tokens, list_tools_for_role,
};
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use serde_json::json;

use crate::common::{
    TestDir, assert_accepted, assert_rejected, clock, count, meta, node, node_revision,
    open_seeded, owner, phase,
};

const TEST_ID: &str = "sentinel_test_id::case_7";
const DIFFSTAT: &str = " 7 files changed, SENTINEL_DIFFSTAT";

const RED_FIRST_ROLES: [CanonicalRole; 5] = [
    CanonicalRole::Lead,
    CanonicalRole::Implementer,
    CanonicalRole::HighReasoningImplementer,
    CanonicalRole::Tester,
    CanonicalRole::Reviewer,
];

fn contract(role: CanonicalRole) -> String {
    let instructions = build_role_instructions(role);
    instructions.verify_bounds().expect("sections stay bounded");
    instructions
        .sections
        .iter()
        .filter(|section| section.id.starts_with("role_contract"))
        .map(|section| section.body.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_red_first_role_states_the_default_rules() {
    for role in RED_FIRST_ROLES {
        let text = contract(role).to_lowercase();
        for needle in [
            "red-first",
            "failing",
            "before editing production",
            "never prove test sensitivity afterwards",
            "reverting, mutating or toggling",
            "minimal",
        ] {
            assert!(text.contains(needle), "{role:?} lacks {needle:?}: {text}");
        }
        assert!(text.contains("red_before_green"), "{role:?}: {text}");
    }
}

#[test]
fn reviewers_read_the_evidence_and_never_recreate_failures() {
    let reviewer = contract(CanonicalRole::Reviewer);
    assert!(
        reviewer.contains("instead of re-creating failures"),
        "{reviewer}"
    );
    for role in [
        CanonicalRole::Lead,
        CanonicalRole::Implementer,
        CanonicalRole::HighReasoningImplementer,
        CanonicalRole::Tester,
    ] {
        assert!(
            !contract(role).contains("instead of re-creating failures"),
            "{role:?}"
        );
    }
}

#[test]
fn red_first_text_stays_short() {
    for role in RED_FIRST_ROLES {
        let text = contract(role);
        assert!(
            text.len() < 1_400,
            "{role:?} contract grew to {} bytes",
            text.len()
        );
    }
}

#[test]
fn guideline_text_leaves_every_tool_schema_budget_alone() {
    for role in CanonicalRole::ALL {
        let tokens = estimate_schema_tokens(&list_tools_for_role(role));
        let cap = match role {
            CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead => {
                MAX_COORDINATOR_SCHEMA_TOKENS
            }
            _ => MAX_WORKER_SCHEMA_TOKENS,
        };
        assert!(tokens <= cap, "{role:?}: {tokens} > {cap}");
    }
    assert!(
        estimate_schema_tokens(&list_tools_for_role(CanonicalRole::Lead)) <= 2_750,
        "the Lead schema budget is capped at <=2750 by F183"
    );
}

async fn add_lane(daemon: &akort_daemon_runtime::daemon::AkortDaemon, id: &str, requires_pr: bool) {
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            "atlas-app",
            v1::PlanNode {
                id: id.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                requires_pr: Some(requires_pr),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add node");
}

fn evidence() -> v1::RedBeforeGreen {
    let sha = "a".repeat(40);
    v1::RedBeforeGreen {
        test_command: "cargo test -p akort-daemon --lib x".into(),
        test_ids: vec![TEST_ID.into()],
        red_at_sha: sha.clone(),
        red_exit_code: 101,
        red_output_digest: "sha256:red".into(),
        red_excerpt: "panicked".into(),
        green_at_sha: sha,
        green_exit_code: 0,
        green_output_digest: "sha256:green".into(),
        green_excerpt: "ok".into(),
    }
}

fn attestation(red_before_green: Option<v1::RedBeforeGreen>) -> v1::LaneAttestation {
    v1::LaneAttestation {
        head_sha: "a".repeat(40),
        diffstat: DIFFSTAT.into(),
        tests_passed: 3,
        red_before_green,
        ..Default::default()
    }
}

fn witness(
    daemon: &akort_daemon_runtime::daemon::AkortDaemon,
    lane: &str,
) -> Option<LaneCompletionWitness> {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    read_lane_completion_witness(&conn, ids::MISSION_LIVE, lane, 1).expect("read witness")
}

fn stored_requests(daemon: &akort_daemon_runtime::daemon::AkortDaemon) -> Vec<Vec<u8>> {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    let mut statement = conn
        .prepare("SELECT request FROM receipts WHERE method LIKE '%MarkDone%'")
        .expect("prepare");
    statement
        .query_map([], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

fn contains(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

async fn submit_mark_done(
    daemon: &akort_daemon_runtime::daemon::AkortDaemon,
    lane: &str,
    revision: u64,
    attestation: v1::LaneAttestation,
) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::MarkDoneRequest {
                meta: meta(node(lane), revision),
                attestation: Some(attestation),
            },
        )
        .await
        .expect("submit")
}

#[tokio::test]
async fn accepted_mark_done_persists_a_readable_red_before_green_witness() {
    let dir = TestDir::new("rbg-persist");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "rbg-lane", false).await;
    let revision = node_revision(&daemon, "rbg-lane");
    let receipt =
        submit_mark_done(&daemon, "rbg-lane", revision, attestation(Some(evidence()))).await;
    assert_accepted(&receipt);
    let stored = witness(&daemon, "rbg-lane").expect("witness persisted with the acceptance");
    let record = evidence();
    assert_eq!(stored.test_command, record.test_command);
    assert_eq!(stored.test_ids, record.test_ids);
    assert_eq!(stored.red_exit_code, 101);
    assert_eq!(stored.green_exit_code, 0);
    assert_eq!(stored.red_output_digest, record.red_output_digest);
    assert_eq!(stored.green_excerpt, record.green_excerpt);
    assert_eq!(stored.head_sha, "a".repeat(40));
    assert_eq!(stored.diffstat, DIFFSTAT);
    assert_eq!(stored.tests_passed, 3);
}

#[tokio::test]
async fn lane_complete_tool_persists_the_witness_on_mark_done() {
    let dir = TestDir::new("rbg-tool");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "rbg-tool-lane", false).await;
    let revision = node_revision(&daemon, "rbg-tool-lane");
    akort_daemon_mcp::mcp::dispatch_builtin_tool(
        &daemon,
        &owner(),
        "akort.lane_complete",
        json!({
            "action": "mark_done",
            "node_id": "rbg-tool-lane",
            "expected_revision": revision,
            "red_before_green": {
                "test_command": "cargo test x",
                "test_ids": [TEST_ID],
                "red_at_sha": "a".repeat(40),
                "red_exit_code": 101,
                "red_output_digest": "sha256:red",
                "green_at_sha": "b".repeat(40),
                "green_exit_code": 0,
                "green_output_digest": "sha256:green"
            }
        }),
    )
    .await
    .expect("mark_done with evidence");
    let stored = witness(&daemon, "rbg-tool-lane").expect("tool path persists the witness");
    assert_eq!(stored.test_ids, [TEST_ID]);
    assert_eq!(stored.head_sha, "b".repeat(40));
}

#[tokio::test]
async fn rejected_mark_done_writes_no_witness() {
    let dir = TestDir::new("rbg-rejected");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "needs-pr", true).await;
    add_lane(&daemon, "stale", false).await;
    let blocked = submit_mark_done(
        &daemon,
        "needs-pr",
        node_revision(&daemon, "needs-pr"),
        attestation(Some(evidence())),
    )
    .await;
    assert_eq!(phase(&blocked), v1::ReceiptPhase::Rejected, "{blocked:?}");
    let stale = submit_mark_done(
        &daemon,
        "stale",
        node_revision(&daemon, "stale") + 9,
        attestation(Some(evidence())),
    )
    .await;
    assert_eq!(phase(&stale), v1::ReceiptPhase::Rejected, "{stale:?}");
    assert!(witness(&daemon, "needs-pr").is_none());
    assert!(witness(&daemon, "stale").is_none());
    assert_eq!(
        count(&daemon, "SELECT COUNT(*) FROM lane_completion_witnesses"),
        0
    );
}

#[tokio::test]
async fn rejected_and_accepted_mark_done_receipts_keep_no_test_ids_or_diffstat() {
    let dir = TestDir::new("rbg-redact");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "needs-pr", true).await;
    add_lane(&daemon, "stale", false).await;
    add_lane(&daemon, "plain", false).await;
    add_lane(&daemon, "done", false).await;
    let sent = [
        ("needs-pr", 0, Some(evidence())),
        ("stale", 9, Some(evidence())),
        ("plain", 0, None),
        ("done", 0, Some(evidence())),
    ];
    for (lane, skew, record) in sent {
        let revision = node_revision(&daemon, lane) + skew;
        submit_mark_done(&daemon, lane, revision, attestation(record)).await;
    }
    let requests = stored_requests(&daemon);
    assert_eq!(requests.len(), 4, "every MarkDone left a ledger row");
    for request in &requests {
        for secret in [TEST_ID, "SENTINEL_DIFFSTAT"] {
            assert!(!contains(request, secret), "{secret} reached the receipt");
        }
    }
}

#[tokio::test]
async fn an_attestation_without_evidence_is_still_refused_not_dropped() {
    let dir = TestDir::new("rbg-no-evidence");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "bare", false).await;
    let receipt = submit_mark_done(
        &daemon,
        "bare",
        node_revision(&daemon, "bare"),
        attestation(None),
    )
    .await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Rejected, "{receipt:?}");
    assert!(witness(&daemon, "bare").is_none());
}

const PR_ID: &str = "pr-atlas-app-9";
const PR_HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

async fn link_pr_at(daemon: &akort_daemon_runtime::daemon::AkortDaemon, lane: &str, head: &str) {
    let receipt = daemon
        .submit(
            &owner(),
            v1::LinkPrRequest {
                meta: meta(node(lane), 0),
                repo_id: "atlas-app".into(),
                number: 9,
            },
        )
        .await
        .expect("link pr");
    assert_accepted(&receipt);
    let head = head.to_owned();
    daemon
        .host(move |tx| {
            let mut pr = tx.get::<v1::PullRequest>(PR_ID).cloned().expect("pr");
            pr.head_sha = head;
            if let Some(r) = pr.r#ref.as_mut() {
                r.revision += 1;
            }
            tx.put(pr);
            Ok(())
        })
        .await
        .expect("host")
        .expect("host decide");
}

#[tokio::test]
async fn mark_done_rejects_a_green_run_that_is_not_the_attested_head() {
    let dir = TestDir::new("rbg-green-head");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "split-head", false).await;
    let mut split = attestation(Some(evidence()));
    split
        .red_before_green
        .as_mut()
        .expect("record")
        .green_at_sha = "b".repeat(40);
    let receipt = submit_mark_done(
        &daemon,
        "split-head",
        node_revision(&daemon, "split-head"),
        split,
    )
    .await;
    assert_rejected(&receipt, v1::IssueCode::InvalidArgument);
    assert!(witness(&daemon, "split-head").is_none());
}

#[tokio::test]
async fn mark_done_rejects_evidence_for_a_head_other_than_the_linked_pr_head() {
    let dir = TestDir::new("rbg-pr-head");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "pr-head", false).await;
    link_pr_at(&daemon, "pr-head", PR_HEAD).await;
    let stale = submit_mark_done(
        &daemon,
        "pr-head",
        node_revision(&daemon, "pr-head"),
        attestation(Some(evidence())),
    )
    .await;
    assert_rejected(&stale, v1::IssueCode::InvalidArgument);
    assert!(witness(&daemon, "pr-head").is_none());
    let mut current = attestation(Some(evidence()));
    current.head_sha = PR_HEAD.into();
    let record = current.red_before_green.as_mut().expect("record");
    record.red_at_sha = "d".repeat(40);
    record.green_at_sha = PR_HEAD.into();
    let receipt = submit_mark_done(
        &daemon,
        "pr-head",
        node_revision(&daemon, "pr-head"),
        current,
    )
    .await;
    assert_accepted(&receipt);
    assert_eq!(witness(&daemon, "pr-head").expect("row").head_sha, PR_HEAD);
}

#[tokio::test]
async fn generate_guide_ignores_a_witness_whose_green_run_is_not_the_pr_head() {
    let dir = TestDir::new("rbg-guide-head");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "guide-head", false).await;
    link_pr_at(&daemon, "guide-head", PR_HEAD).await;
    daemon
        .host(|tx| {
            akort_daemon_kernel::storage::record_lane_completion_witness(
                tx.sql(),
                &LaneCompletionWitness {
                    plan_id: ids::MISSION_LIVE.into(),
                    node_id: "guide-head".into(),
                    attempt: 1,
                    test_command: "cargo test".into(),
                    test_ids: vec![],
                    red_at_sha: "d".repeat(40),
                    red_exit_code: 101,
                    red_output_digest: "sha256:red".into(),
                    red_excerpt: String::new(),
                    green_at_sha: "b".repeat(40),
                    green_exit_code: 0,
                    green_output_digest: "sha256:green".into(),
                    green_excerpt: String::new(),
                    head_sha: PR_HEAD.into(),
                    diffstat: String::new(),
                    tests_passed: 0,
                    tests_failed: 0,
                    recorded_at: 1,
                },
            )
            .expect("legacy row");
            Ok(())
        })
        .await
        .expect("host")
        .expect("host decide");
    let receipt = daemon
        .submit(
            &owner(),
            v1::GenerateGuideRequest {
                meta: meta(crate::common::entity(PR_ID), 0),
                head_sha: PR_HEAD.into(),
            },
        )
        .await
        .expect("guide");
    assert_accepted(&receipt);
    let witnessed = daemon.read(|state| {
        (0..12)
            .filter_map(|n| {
                state
                    .get::<v1::GuideEntry>(&format!("guide-{PR_ID}-{n:04}"))
                    .cloned()
            })
            .filter(|entry| entry.red_before_green.is_some())
            .count()
    });
    assert_eq!(
        witnessed, 0,
        "the guide shows evidence only for the PR head's green run"
    );
}

#[test]
fn red_before_green_evidence_stays_optional_in_the_guidelines() {
    for role in [
        CanonicalRole::Lead,
        CanonicalRole::Implementer,
        CanonicalRole::HighReasoningImplementer,
    ] {
        let text = contract(role);
        assert!(!text.contains("every lane"), "{role:?}: {text}");
        assert!(
            text.contains("docs-only or no-test lanes"),
            "{role:?}: {text}"
        );
    }
}
