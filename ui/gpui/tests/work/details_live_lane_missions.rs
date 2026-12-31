//! Ownership and Stages place a lane by the host's own node list, not by who owns it.

use std::sync::Arc;

use crate::details_support::Harness;
use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_LIVE};
use akort_client::v1;

const LANE: &str = "lane-of-the-owner";
const LANE_TITLE: &str = "Fresh commit dag lane";
const FILE: &str = "src/live/fresh.rs";
const RELEASE: &str = "details-files-release-grant-fresh";
const UNRESOLVED_FILES: &str = "Files with an unresolved owner";
const UNRESOLVED_WORKTREES: &str = "Worktrees of an unresolved thread";
const UNRESOLVED_STAGES: &str = "Stages of an unresolved thread";
const CUT: &str = "Only the first 10 plan nodes of this thread were read";

fn reference(kind: &str, id: &str) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision: 1,
        environment_id: ENV_LOCAL.to_owned(),
    })
}

/// A lane as `commit_dag` makes it for the owner: its owner is a principal, not an agent.
fn lane() -> v1::PlanNode {
    v1::PlanNode {
        id: LANE.to_owned(),
        title: Some(LANE_TITLE.to_owned()),
        owner: "owner-test".to_owned(),
        worktree_ref: reference("worktree", "wt-fresh"),
        ownership_version: 1,
        ..Default::default()
    }
}

/// `LANE` is loaded, holds `FILE` and has a stage; the host lists it as the mission's when `listed`.
fn open(listed: bool) -> Harness {
    let mut h = Harness::open(false);
    let mut rows = h.session.read_with(&h.vcx, |s, _| {
        let nodes = s.snapshot.plan_nodes.values();
        nodes.cloned().collect::<Vec<_>>()
    });
    rows.extend(listed.then(lane));
    h.change(|s| {
        assert_eq!(s.active_mission_id, MISSION_LIVE);
        let mut snapshot = (*s.snapshot).clone();
        Arc::make_mut(&mut snapshot.plan_nodes).insert(LANE.to_owned(), lane());
        s.snapshot = Arc::new(snapshot);
    });
    h.scripts.list_nodes.reply(v1::ListNodesResponse {
        rows,
        ..Default::default()
    });
    h.scripts.list_file_locks.reply(v1::ListFileLocksResponse {
        rows: vec![v1::FileLock {
            r#ref: reference("file_locks", FILE),
            repo_id: "repo-live".to_owned(),
            canonical_path: FILE.to_owned(),
            holder_lane_id: LANE.to_owned(),
            ownership_version: 1,
            grant_ref: reference("grants", "grant-fresh"),
            acquired_at: None,
        }],
        ..Default::default()
    });
    h.scripts.list_stages.reply(v1::ListStagesResponse {
        rows: vec![v1::Stage {
            r#ref: reference("stages", "stage-fresh"),
            owner: reference("plan_nodes", LANE),
            name: "Fresh stage".to_owned(),
            ..Default::default()
        }],
        ..Default::default()
    });
    h
}

fn show(h: &mut Harness, tab: &'static str) {
    h.open_tab(tab);
    h.redraw();
}

#[test]
fn a_lane_owned_by_the_owner_principal_belongs_to_its_mission() {
    let mut h = open(true);
    show(&mut h, "details-tab-Ownership");
    assert!(h.shown(FILE) && h.shown(LANE_TITLE) && h.shown("wt-fresh"));
    assert!(!h.shown(UNRESOLVED_FILES) && !h.shown(UNRESOLVED_WORKTREES));
    assert!(h.has(RELEASE));
    let asked = h.scripts.list_nodes.calls();
    let target = asked
        .last()
        .unwrap()
        .window
        .as_ref()
        .unwrap()
        .target
        .as_ref()
        .unwrap();
    assert_eq!(target.mission_id.as_deref(), Some(MISSION_LIVE));

    show(&mut h, "details-tab-Stages");
    assert!(h.shown("Fresh stage") && h.shown(LANE_TITLE));
    assert!(!h.shown(UNRESOLVED_STAGES));
    h.close();
}

#[test]
fn a_lane_the_host_does_not_list_stays_unresolved() {
    let mut h = open(false);
    show(&mut h, "details-tab-Ownership");
    assert!(h.shown(FILE) && h.shown(UNRESOLVED_FILES) && h.shown(UNRESOLVED_WORKTREES));
    assert!(!h.has(RELEASE));
    show(&mut h, "details-tab-Stages");
    assert!(!h.shown("Fresh stage"));
    assert!(h.shown(UNRESOLVED_STAGES));
    h.close();
}

#[test]
fn a_cut_node_list_says_so_in_both_tabs() {
    let mut h = open(false);
    h.scripts.list_nodes.with(|request| {
        let page = request.window.and_then(|w| w.page).unwrap_or_default();
        let index: u64 = page.page_token.parse().unwrap_or(0);
        Box::pin(async move {
            Ok(v1::ListNodesResponse {
                rows: vec![v1::PlanNode {
                    id: format!("lane-page-{index}"),
                    ..Default::default()
                }],
                page: Some(v1::PageInfo {
                    next_page_token: (index + 1).to_string(),
                    has_more: true,
                    ..Default::default()
                }),
                ..Default::default()
            })
        })
    });
    for tab in ["details-tab-Ownership", "details-tab-Stages"] {
        show(&mut h, tab);
        assert!(h.shown(CUT), "{tab}");
    }
    h.close();
}

#[test]
fn details_action_retry_clears_last_error_after_visiting_another_mission() {
    const CONFIRM: &str = "details-files-confirm-grant-fresh";
    let mut h = open(true);
    show(&mut h, "details-tab-Ownership");
    h.scripts.release_files.settle(v1::Receipt {
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        issue: Some(v1::Issue {
            code: Some(v1::IssueCode::OwnershipUncertain as i32),
            ..Default::default()
        }),
        ..Default::default()
    });
    h.click(RELEASE);
    h.click(CONFIRM);
    h.redraw();
    let error = h.session.read_with(&h.vcx, |s, _| s.last_error.clone());
    assert_eq!(error.as_deref(), Some("release files: ownership uncertain"));

    // Visiting another mission drops `slot.action_error` for MISSION_LIVE.
    h.change(|s| s.active_mission_id = "mission-other".to_owned());
    h.redraw();
    h.change(|s| s.active_mission_id = MISSION_LIVE.to_owned());
    h.redraw();

    h.scripts.release_files.settle(v1::Receipt {
        phase: Some(v1::ReceiptPhase::Completed as i32),
        ..Default::default()
    });
    h.click(RELEASE);
    h.click(CONFIRM);
    h.redraw();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(s.last_error, None);
    });
    h.close();
}

#[test]
fn grant_and_release_with_matching_id_do_not_clear_each_others_error() {
    const SHARED_ID: &str = "grant-fresh";
    const CONFIRM: &str = "details-files-confirm-grant-fresh";
    const ADD: &str = "details-files-add-grant-fresh";
    const SEND_GRANT: &str = "details-files-grant";
    let mut h = Harness::open(false);
    let node = v1::PlanNode {
        id: SHARED_ID.to_owned(),
        title: Some("Colliding lane".to_owned()),
        owner: "owner-test".to_owned(),
        worktree_ref: reference("worktree", "wt-fresh"),
        ownership_version: 1,
        ..Default::default()
    };
    let mut rows = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.plan_nodes.values().cloned().collect::<Vec<_>>()
    });
    rows.push(node.clone());
    h.change(|s| {
        let mut snapshot = (*s.snapshot).clone();
        Arc::make_mut(&mut snapshot.plan_nodes).insert(SHARED_ID.to_owned(), node);
        s.snapshot = Arc::new(snapshot);
    });
    h.scripts.list_nodes.reply(v1::ListNodesResponse {
        rows,
        ..Default::default()
    });
    h.scripts.list_file_locks.reply(v1::ListFileLocksResponse {
        rows: vec![v1::FileLock {
            r#ref: reference("file_locks", FILE),
            repo_id: "repo-live".to_owned(),
            canonical_path: FILE.to_owned(),
            holder_lane_id: SHARED_ID.to_owned(),
            ownership_version: 1,
            grant_ref: reference("grants", SHARED_ID),
            acquired_at: None,
        }],
        ..Default::default()
    });

    show(&mut h, "details-tab-Ownership");
    h.scripts.release_files.settle(v1::Receipt {
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        issue: Some(v1::Issue {
            code: Some(v1::IssueCode::OwnershipUncertain as i32),
            ..Default::default()
        }),
        ..Default::default()
    });
    h.click(RELEASE);
    h.click(CONFIRM);
    h.redraw();
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(
            s.last_error.as_deref(),
            Some("release files: ownership uncertain")
        );
    });

    h.scripts.grant_files.settle(v1::Receipt {
        phase: Some(v1::ReceiptPhase::Completed as i32),
        ..Default::default()
    });
    h.click(ADD);
    h.vcx.simulate_input("src/live/other.rs");
    h.click(SEND_GRANT);
    h.redraw();
    assert_eq!(h.scripts.grant_files.calls().len(), 1);
    h.session.read_with(&h.vcx, |s, _| {
        assert_eq!(
            s.last_error.as_deref(),
            Some("release files: ownership uncertain"),
            "granting a file on a lane with the same id must not clear the release error"
        );
    });
    h.close();
}
