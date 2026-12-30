// SPDX-License-Identifier: AGPL-3.0-only
//! `run_ready` over designs that together need more disk checks than one request may make.

use akort_daemon::v1::{IssueCode, ReceiptPhase, Ref};
use akort_daemon_plan_engine::plan_engine::launch_ready;

use super::super::adopt_gate::host;
use super::support::{Workspace, run_request};
use crate::common::*;

const LANES: usize = 4;
const MAX_HASHED_BYTES: u64 = 32 * 1024 * 1024;
const MAX_OPERATIONS: u64 = 8_192;

fn lane(index: usize) -> String {
    format!("budget-{index}")
}

fn lanes(range: std::ops::Range<usize>) -> Vec<String> {
    range.map(lane).collect()
}

fn design(index: usize) -> String {
    format!("design-{index}.akd")
}

fn page(title: &str) -> String {
    format!(
        "frame \"{title}\" id=\"home\" w=100 h=100 {{\n  image \"logo\" id=\"i0\" w=10 h=10\n}}\n"
    )
}

/// One sparse image that every design hashes: three of them fit into 32 MiB.
fn share_big_image(workspace: &Workspace) {
    workspace.write("assets/logo.png", "");
    std::fs::File::options()
        .write(true)
        .open(workspace.root.join("assets/logo.png"))
        .and_then(|file| file.set_len(9 * 1024 * 1024))
        .expect("sparse image");
}

/// 3,000 entries that every design lists: two of them fit into 8,192 operations.
fn share_many_entries(workspace: &Workspace) {
    workspace.write("assets/logo.png", "logo");
    for folder in 0..12 {
        let folder = workspace.root.join(format!("assets/{folder}"));
        std::fs::create_dir(&folder).expect("folder");
        for file in 0..250 {
            std::fs::File::create(folder.join(file.to_string())).expect("entry");
        }
    }
}

/// Approves one design per lane and returns the bytes and operations that checking all of them needs.
async fn approve_lanes(workspace: &Workspace) -> (u64, u64) {
    let mut needed = (0, 0);
    for index in 0..LANES {
        let path = design(index);
        workspace.write(&path, &page(&format!("Page {index}")));
        let captured = workspace.capture(&path);
        needed.0 += captured.witness.hashed_bytes();
        needed.1 += captured.witness.max_operations();
        workspace
            .approved_lane(&lane(index), &path, &captured)
            .await;
    }
    needed
}

fn assert_running(workspace: &Workspace, expected: usize) {
    for index in 0..LANES {
        let is_running = workspace.is_running(&lane(index));
        assert_eq!(is_running, index < expected, "{}", lane(index));
    }
}

async fn assert_the_rest_runs_next_time(workspace: &Workspace, fitting: usize) {
    assert_eq!(workspace.launch(None).await, lanes(fitting..LANES));
    assert_running(workspace, fitting);
    assert!(workspace.launch(None).await.is_empty());
    assert_running(workspace, LANES);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn nodes_over_the_byte_budget_are_named_and_run_next_time() {
    let workspace = Workspace::new("gate-budget-bytes", &[]);
    share_big_image(&workspace);
    let (bytes, operations) = approve_lanes(&workspace).await;
    assert!(bytes > MAX_HASHED_BYTES && operations <= MAX_OPERATIONS);
    assert_the_rest_runs_next_time(&workspace, 3).await;
}

#[tokio::test]
async fn nodes_over_the_operation_budget_are_named_and_run_next_time() {
    let workspace = Workspace::new("gate-budget-operations", &[]);
    share_many_entries(&workspace);
    let (bytes, operations) = approve_lanes(&workspace).await;
    assert!(bytes <= MAX_HASHED_BYTES && operations > MAX_OPERATIONS);
    assert_the_rest_runs_next_time(&workspace, 2).await;
}

#[tokio::test]
async fn a_selected_node_launches_past_changed_designs_that_use_up_the_budget() {
    let workspace = Workspace::new("gate-budget-changed", &[]);
    share_big_image(&workspace);
    approve_lanes(&workspace).await;
    for index in 0..3 {
        workspace.write(&design(index), &page("Edited"));
    }
    for _ in 0..2 {
        assert_eq!(workspace.launch(None).await, lanes(3..4));
        assert_running(&workspace, 0);
    }
    assert!(workspace.launch(Some(&lane(3))).await.is_empty());
    assert!(workspace.is_running(&lane(3)));
    for index in 0..3 {
        assert!(!workspace.is_running(&lane(index)));
    }
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn stale_designs_that_stop_before_hashing_leave_the_budget_to_later_nodes() {
    let workspace = Workspace::new("gate-budget-stale", &[]);
    share_big_image(&workspace);
    approve_lanes(&workspace).await;
    for index in 0..3 {
        workspace.write(&design(index), &page("Another length"));
    }
    assert!(workspace.launch(None).await.is_empty());
    for index in 0..LANES {
        assert_eq!(workspace.is_running(&lane(index)), index == 3);
    }
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn a_run_that_cannot_read_the_ledger_fails_and_launches_nothing() {
    let workspace = Workspace::new("gate-ledger-error", &[]);
    share_big_image(&workspace);
    approve_lanes(&workspace).await;
    let request = run_request(Some(&lane(0)));
    let rejection = host(&workspace.daemon, move |tx| {
        tx.sql
            .execute_batch("DROP TABLE design_approvals")
            .expect("drop");
        launch_ready(tx, &request).map(|_| ())
    })
    .await
    .expect_err("ledger error");
    assert_eq!(rejection.code(), Some(IssueCode::GateBlocked));
    let blockers = rejection.issue().blockers.as_ref().expect("blockers");
    assert_eq!(
        (blockers.kind.as_str(), &blockers.id),
        ("design_ledger", &lane(0))
    );
    assert_running(&workspace, 0);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn lanes_with_the_same_design_share_one_check() {
    let workspace = Workspace::new("gate-budget-shared", &[]);
    share_big_image(&workspace);
    let path = design(0);
    workspace.write(&path, &page("Shared"));
    let captured = workspace.capture(&path);
    assert!(captured.witness.hashed_bytes() * LANES as u64 > MAX_HASHED_BYTES);
    for index in 0..LANES {
        workspace
            .approved_lane(&lane(index), &path, &captured)
            .await;
    }
    assert!(workspace.launch(None).await.is_empty());
    assert_running(&workspace, LANES);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn the_run_receipt_names_the_nodes_over_budget() {
    let workspace = Workspace::new("gate-budget-receipt", &[]);
    share_many_entries(&workspace);
    approve_lanes(&workspace).await;
    let running = || {
        workspace.daemon.read(|state| {
            let nodes = state.internal.nodes.values();
            nodes.filter(|meta| meta.running).count() as u64
        })
    };

    let before = running();
    let first = workspace
        .daemon
        .submit(&owner(), run_request(None))
        .await
        .expect("run");
    assert_eq!(phase(&first), ReceiptPhase::Accepted, "{first:?}");
    assert_eq!(first.revision, running() - before, "launch count");
    assert_running(&workspace, 2);
    assert_eq!(issue(&first), Some(IssueCode::GateBlocked));
    assert_eq!(blocker_count(&first), 2);
    let blockers: Option<Ref> = first.issue.and_then(|issue| issue.blockers);
    let blockers = blockers.expect("blockers");
    assert_eq!(blockers.kind, "design_verification_budget");
    let named: Vec<String> = serde_json::from_str(&blockers.id).expect("JSON array");
    assert_eq!(named, lanes(2..4));

    let second = workspace
        .daemon
        .submit(&owner(), run_request(None))
        .await
        .expect("run again");
    assert_eq!(phase(&second), ReceiptPhase::Accepted, "{second:?}");
    assert_eq!((second.revision, second.issue), (2, None));
    assert_running(&workspace, LANES);
    workspace.daemon.shutdown();
}
