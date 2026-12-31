//! Ownership and Contracts show the host's real rows for this mission, and the file actions send what was shown.

use std::sync::Arc;
use std::time::Duration;

use crate::details_support::Harness;
use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_SEARCH, NODE_MAP_VIEW};
use akort_client::{StoreSnapshot, v1};

const OTHER_NODE: &str = "node-other-mission";
const GRANT: &str = "grant-live-1";
const RELEASE: &str = "details-files-release-grant-live-1";
const CONFIRM: &str = "details-files-confirm-grant-live-1";
const ADD: &str = "details-files-add-node-map-view";
const SEND_GRANT: &str = "details-files-grant";
const NO_FILES: &str = "No files owned yet";
const NO_CONTRACTS: &str = "No contracts yet";
const GAP: Duration = Duration::from_secs(2);

fn reference(kind: &str, id: &str, revision: u64) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision,
        environment_id: ENV_LOCAL.to_owned(),
    })
}

fn lock(path: &str, holder: &str, grant: &str, version: u64) -> v1::FileLock {
    v1::FileLock {
        r#ref: reference("file_locks", &format!("repo-live:{path}"), 1),
        repo_id: "repo-live".to_owned(),
        canonical_path: path.to_owned(),
        holder_lane_id: holder.to_owned(),
        ownership_version: version,
        grant_ref: reference("grants", grant, 1),
        acquired_at: Some((std::time::SystemTime::now() - Duration::from_secs(372)).into()),
    }
}

fn contract(name: &str, version: u64, publisher: &str, mission: &str) -> v1::Contract {
    v1::Contract {
        r#ref: reference("contracts", &format!("{mission}:{name}:{version}"), version),
        name: name.to_owned(),
        signature_ref: reference("signature", &format!("sig-{name}-{version}"), 5),
        publisher_node_id: publisher.to_owned(),
        version,
        mission_id: mission.to_owned(),
    }
}

fn receipt(phase: v1::ReceiptPhase, code: Option<v1::IssueCode>) -> v1::Receipt {
    v1::Receipt {
        phase: Some(phase as i32),
        issue: code.map(|code| v1::Issue {
            code: Some(code as i32),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn set_locks(h: &Harness, rows: Vec<v1::FileLock>) {
    h.scripts.list_file_locks.reply(v1::ListFileLocksResponse {
        rows,
        ..Default::default()
    });
}

fn set_contracts(h: &Harness, rows: Vec<v1::Contract>) {
    h.scripts.list_contracts.reply(v1::ListContractsResponse {
        rows,
        ..Default::default()
    });
}

/// Refetches after a snapshot change and draws anew.
fn refresh(h: &mut Harness) {
    h.change(|s| {
        s.snapshot = Arc::new(StoreSnapshot {
            revision: s.snapshot.revision + 1,
            ..(*s.snapshot).clone()
        });
    });
    h.advance(GAP);
    h.redraw();
}

/// Adds a node with a worktree that the search mission's Coordinator owns.
fn add_other_mission_node(h: &mut Harness) {
    h.change(|s| {
        let mut snapshot = (*s.snapshot).clone();
        let root = snapshot.missions[MISSION_SEARCH].root_id.clone();
        Arc::make_mut(&mut snapshot.agents)
            .entry(root.clone())
            .or_default();
        Arc::make_mut(&mut snapshot.plan_nodes).insert(
            OTHER_NODE.to_owned(),
            v1::PlanNode {
                id: OTHER_NODE.to_owned(),
                title: Some("Other mission node".to_owned()),
                owner: root,
                worktree_ref: reference("worktree", "wt-other", 1),
                ..Default::default()
            },
        );
        assert_eq!(
            snapshot.agent_mission(&snapshot.plan_nodes[OTHER_NODE].owner),
            Some(MISSION_SEARCH.to_owned())
        );
        s.snapshot = Arc::new(snapshot);
    });
}

/// A live panel on Ownership whose host holds `rows`.
fn open_ownership(rows: Vec<v1::FileLock>) -> Harness {
    let mut h = Harness::open(false);
    set_locks(&h, rows);
    h.open_tab("details-tab-Ownership");
    h.redraw();
    h
}

fn map_view_title(h: &Harness) -> String {
    h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.plan_nodes[NODE_MAP_VIEW].title.clone().unwrap()
    })
}

#[test]
fn file_owners_render_their_real_values_for_this_mission_only() {
    let mut h = Harness::open(false);
    add_other_mission_node(&mut h);
    set_locks(
        &h,
        vec![
            lock("src/live/a.rs", NODE_MAP_VIEW, GRANT, 7),
            lock("src/live/shared.rs", NODE_MAP_VIEW, GRANT, 7),
            lock("src/live/shared.rs", OTHER_NODE, "grant-other", 2),
            lock("src/live/other.rs", OTHER_NODE, "grant-other", 2),
            lock("src/live/lost.rs", "node-nobody-knows", "grant-lost", 3),
        ],
    );
    h.open_tab("details-tab-Ownership");
    h.redraw();
    let title = map_view_title(&h);
    for text in [
        "src/live/a.rs",
        &title,
        "repo-live",
        "ownership v7",
        "held 6m",
        "grant grant-live-1",
        "Conflict",
        "src/live/lost.rs",
        "node-nobody-knows",
        "Unresolved",
        "Worktrees",
        "Conflict on src/live/shared.rs",
    ] {
        assert!(h.shown(text), "missing {text:?}");
    }
    for text in ["src/live/other.rs", "Other mission node", "wt-other"] {
        assert!(!h.shown(text), "another mission's {text:?}");
    }
    assert!(h.has(RELEASE));
    assert!(!h.has("details-files-release-grant-lost"));
    assert!(!h.shown(NO_FILES));
    h.close();
}

#[test]
fn release_needs_a_second_click_and_sends_the_shown_grant_and_the_lanes_version() {
    let mut h = open_ownership(vec![
        lock("src/live/a.rs", NODE_MAP_VIEW, GRANT, 7),
        lock("src/live/b.rs", NODE_MAP_VIEW, GRANT, 8),
    ]);
    let version = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.plan_nodes[NODE_MAP_VIEW].ownership_version
    });
    h.scripts.release_files.settle(receipt(
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::OwnershipUncertain),
    ));
    h.click(RELEASE);
    assert!(h.shown("all 2 files of this grant"));
    assert!(h.scripts.release_files.calls().is_empty());
    h.click(CONFIRM);
    let sent = h.scripts.release_files.calls();
    assert_eq!(sent.len(), 1);
    let grant = sent[0].grant_ref.as_ref().unwrap();
    assert_eq!(
        (grant.kind.as_str(), grant.id.as_str(), grant.revision),
        ("grants", GRANT, 1)
    );
    assert_eq!(
        (sent[0].repo_id.as_str(), sent[0].ownership_version),
        ("repo-live", version)
    );
    let target = sent[0].meta.as_ref().unwrap().target.as_ref().unwrap();
    assert_eq!(target.node_id.as_deref(), Some(NODE_MAP_VIEW));
    h.redraw();
    assert!(h.shown("release files: ownership uncertain"));
    assert!(h.shown("src/live/a.rs"));

    h.scripts
        .release_files
        .settle(receipt(v1::ReceiptPhase::Completed, None));
    h.click(RELEASE);
    set_locks(&h, Vec::new());
    h.click(CONFIRM);
    h.redraw();
    assert!(!h.shown("src/live/a.rs"), "refetched after the action");
    assert!(!h.shown("release files:"));
    h.close();
}

/// The host then refuses the release, since the grant may hold a file this panel never showed.
#[test]
fn a_grant_made_while_the_files_are_read_leaves_the_older_version_to_send() {
    let node = |version| v1::ListNodesResponse {
        rows: vec![v1::PlanNode {
            id: NODE_MAP_VIEW.to_owned(),
            ownership_version: version,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut h = Harness::open(false);
    h.scripts.list_nodes.reply(node(8));
    let scripts = h.scripts.clone();
    h.scripts.list_file_locks.with(move |_| {
        scripts.list_nodes.reply(node(9));
        Box::pin(async {
            Ok(v1::ListFileLocksResponse {
                rows: vec![lock("src/live/late.rs", NODE_MAP_VIEW, GRANT, 9)],
                ..Default::default()
            })
        })
    });
    h.scripts
        .release_files
        .settle(receipt(v1::ReceiptPhase::Completed, None));
    h.open_tab("details-tab-Ownership");
    h.redraw();
    h.click(RELEASE);
    h.click(CONFIRM);
    assert_eq!(h.scripts.release_files.calls()[0].ownership_version, 8);
    h.close();
}

#[test]
fn a_changed_grant_disarms_the_confirmation() {
    let mut h = open_ownership(vec![lock("src/live/a.rs", NODE_MAP_VIEW, GRANT, 7)]);
    h.click(RELEASE);
    assert!(h.has(CONFIRM));
    set_locks(
        &h,
        vec![
            lock("src/live/a.rs", NODE_MAP_VIEW, GRANT, 7),
            lock("src/live/b.rs", NODE_MAP_VIEW, GRANT, 8),
        ],
    );
    refresh(&mut h);
    assert!(!h.has(CONFIRM));
    assert!(h.has(RELEASE));
    h.close();
}

#[test]
fn a_cut_list_offers_no_release_and_says_why() {
    let why = "Files can't be released here while this list is incomplete";
    let rows = vec![lock("src/live/a.rs", NODE_MAP_VIEW, GRANT, 7)];
    let mut h = open_ownership(rows.clone());
    h.click(RELEASE);
    assert!(h.has(CONFIRM) && !h.shown(why));
    h.scripts.list_file_locks.reply(v1::ListFileLocksResponse {
        rows,
        page: Some(v1::PageInfo {
            has_more: true,
            ..Default::default()
        }),
        ..Default::default()
    });
    refresh(&mut h);
    assert!(h.shown("src/live/a.rs") && h.shown(why));
    assert!(h.shown("only the first 1 file locks on this host were read"));
    assert!(!h.has(RELEASE) && !h.has(CONFIRM));
    assert!(h.has(ADD));
    h.close();
}

#[test]
fn adding_a_file_sends_the_lanes_repo_and_current_version_and_shows_a_rejection() {
    let mut h = open_ownership(vec![lock("src/live/a.rs", NODE_MAP_VIEW, GRANT, 7)]);
    let version = h.session.read_with(&h.vcx, |s, _| {
        s.snapshot.plan_nodes[NODE_MAP_VIEW].ownership_version
    });
    h.scripts.grant_files.settle(receipt(
        v1::ReceiptPhase::Rejected,
        Some(v1::IssueCode::GateBlocked),
    ));
    h.click(ADD);
    h.click(SEND_GRANT);
    assert!(h.scripts.grant_files.calls().is_empty(), "no path typed");
    h.redraw();
    assert!(h.shown("Type a path to grant."));
    assert!(
        h.session.read_with(&h.vcx, |s, _| s.center.log.is_empty()
            && s.toasts.is_empty()),
        "rejected input is neither logged nor toasted"
    );
    h.vcx.simulate_input("src/live/new.rs");
    h.settle();
    h.click(SEND_GRANT);
    let sent = h.scripts.grant_files.calls();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].paths, ["src/live/new.rs"]);
    assert_eq!(
        (sent[0].repo_id.as_str(), sent[0].ownership_version),
        ("repo-live", version)
    );
    let target = sent[0].meta.as_ref().unwrap().target.as_ref().unwrap();
    assert_eq!(target.node_id.as_deref(), Some(NODE_MAP_VIEW));
    h.redraw();
    assert!(h.shown("grant files: blocked"));
    h.close();
}

#[test]
fn contracts_render_their_real_values_with_the_latest_version_marked() {
    let mut h = Harness::open(false);
    let mission = h
        .session
        .read_with(&h.vcx, |s, _| s.active_mission_id.clone());
    set_contracts(
        &h,
        vec![
            contract("LiveFrame", 2, NODE_MAP_VIEW, &mission),
            contract("LiveFrame", 3, NODE_MAP_VIEW, &mission),
            contract("LiveSolo", 4, "node-gone", &mission),
            contract("OtherFrame", 9, NODE_MAP_VIEW, MISSION_SEARCH),
        ],
    );
    h.open_tab("details-tab-Contracts");
    h.redraw();
    let published = format!("Published by {}", map_view_title(&h));
    for text in [
        "LiveFrame",
        "Latest · v3",
        "Older · v2",
        &published,
        "signature sig-LiveFrame-3 · revision 5",
        "LiveSolo",
        "v4",
        "node-gone",
    ] {
        assert!(h.shown(text), "missing {text:?}");
    }
    for text in ["OtherFrame", "Latest · v4", "Verified", "Artifacts"] {
        assert!(!h.shown(text), "shown {text:?}");
    }
    h.close();
}

#[test]
fn only_a_loaded_and_empty_list_gives_the_empty_state() {
    let mut h = Harness::open(false);
    h.scripts.list_file_locks.fail("host down");
    h.scripts.list_contracts.fail("host down");
    h.change(|s| {
        s.snapshot = Arc::new(StoreSnapshot {
            plan_nodes: Arc::default(),
            ..(*s.snapshot).clone()
        });
    });
    for (tab, error, empty) in [
        (
            "details-tab-Ownership",
            "Couldn't load file owners",
            NO_FILES,
        ),
        (
            "details-tab-Contracts",
            "Couldn't load contracts",
            NO_CONTRACTS,
        ),
    ] {
        h.open_tab(tab);
        h.redraw();
        assert!(h.shown(error), "{tab}");
        assert!(!h.shown(empty), "{tab} passed an error off as empty");
        set_locks(&h, Vec::new());
        set_contracts(&h, Vec::new());
        h.click("details-live-retry");
        h.redraw();
        assert!(h.shown(empty), "{tab}");
        assert!(!h.shown(error), "{tab}");
        h.scripts.list_contracts.fail("host down");
    }
    h.close();
}
