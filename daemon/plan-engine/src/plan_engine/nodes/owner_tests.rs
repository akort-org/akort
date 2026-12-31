use akort_proto::v1::{self, PlanNodeKind};
use chrono::{TimeZone, Utc};

use super::edit_node;
use crate::state::{AgentCheckout, AgentMeta, CheckoutState, DaemonState};
use crate::storage::{Tx, run_detached};

fn checkout(path: &str, state: CheckoutState, adopted: bool) -> AgentCheckout {
    AgentCheckout {
        state,
        path: path.to_owned(),
        cwd: path.to_owned(),
        adopted,
        ..Default::default()
    }
}

fn seed_agent(tx: &mut Tx, id: &str, checkout: Option<AgentCheckout>, checkout_from: Option<&str>) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        role_key: "implementer".into(),
        state: Some(v1::AgentState::Running as i32),
        ..Default::default()
    });
    tx.internal().agents.insert(
        id.to_owned(),
        AgentMeta {
            mission_id: "m1".into(),
            checkout,
            checkout_from: checkout_from.map(str::to_owned),
            ..Default::default()
        },
    );
}

fn edit_owner(tx: &mut Tx, node_id: &str, expected_rev: u64, new_owner: &str) {
    let request = v1::EditNodeRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                node_id: Some(node_id.to_owned()),
                ..Default::default()
            }),
            expected_revision: expected_rev,
            ..Default::default()
        }),
        patch_ref: Some(v1::Ref {
            kind: "owner".into(),
            id: new_owner.to_owned(),
            ..Default::default()
        }),
    };
    edit_node(tx, &request).expect("edit owner");
}

fn run_owner_edit(
    kind: PlanNodeKind,
    initial_owner: &str,
    initial_worktree: Option<&str>,
    new_owner: &str,
) -> (Option<String>, u64) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        seed_agent(
            tx,
            "old-owner",
            Some(checkout("/wt/old-owner", CheckoutState::Ready, false)),
            None,
        );
        seed_agent(
            tx,
            "ready-owner",
            Some(checkout("/wt/ready-owner", CheckoutState::Ready, false)),
            None,
        );
        seed_agent(
            tx,
            "provisioning-owner",
            Some(checkout(
                "/wt/provisioning-owner",
                CheckoutState::Provisioning,
                false,
            )),
            None,
        );
        seed_agent(tx, "sharer-ready", None, Some("ready-owner"));
        seed_agent(tx, "sharer-provisioning", None, Some("provisioning-owner"));
        seed_agent(tx, "no-checkout", None, None);
        seed_agent(
            tx,
            "adopted-owner",
            Some(checkout("/wt/adopted", CheckoutState::Ready, true)),
            None,
        );

        let node = v1::PlanNode {
            id: "n1".into(),
            kind: Some(kind as i32),
            revision: 1,
            structural_revision: 1,
            owner: initial_owner.into(),
            worktree_ref: initial_worktree.map(|path| tx.make_ref("worktree", path, 0)),
            ..Default::default()
        };
        tx.put(node);

        edit_owner(tx, "n1", 1, new_owner);
        let updated = tx.get::<v1::PlanNode>("n1").expect("node");
        Ok((
            updated.worktree_ref.as_ref().map(|r| r.id.clone()),
            updated.structural_revision,
        ))
    })
    .expect("ledger")
    .expect("decision")
}

#[test]
fn akort_worktree_ref_updates_for_new_owner_checkout_state() {
    let (wt, rev) = run_owner_edit(
        PlanNodeKind::Lane,
        "old-owner",
        Some("/wt/old-owner"),
        "ready-owner",
    );
    assert_eq!(wt.as_deref(), Some("/wt/ready-owner"));
    assert_eq!(rev, 2);

    let (wt, rev) = run_owner_edit(
        PlanNodeKind::Lane,
        "old-owner",
        Some("/wt/old-owner"),
        "provisioning-owner",
    );
    assert_eq!(wt, None);
    assert_eq!(rev, 2);

    let (wt, rev) = run_owner_edit(
        PlanNodeKind::Lane,
        "old-owner",
        Some("/wt/old-owner"),
        "sharer-ready",
    );
    assert_eq!(wt.as_deref(), Some("/wt/ready-owner"));
    assert_eq!(rev, 2);

    let (wt, rev) = run_owner_edit(
        PlanNodeKind::Lane,
        "old-owner",
        Some("/wt/old-owner"),
        "sharer-provisioning",
    );
    assert_eq!(wt, None);
    assert_eq!(rev, 2);

    let (wt, rev) = run_owner_edit(
        PlanNodeKind::Lane,
        "old-owner",
        Some("/wt/old-owner"),
        "no-checkout",
    );
    assert_eq!(wt, None);
    assert_eq!(rev, 2);
}

#[test]
fn person_named_and_adopted_worktree_refs_stay_unchanged() {
    let (wt, rev) = run_owner_edit(
        PlanNodeKind::Lane,
        "old-owner",
        Some("/custom/person-worktree"),
        "ready-owner",
    );
    assert_eq!(wt.as_deref(), Some("/custom/person-worktree"));
    assert_eq!(rev, 2);

    let (wt, rev) = run_owner_edit(
        PlanNodeKind::Lane,
        "adopted-owner",
        Some("/wt/adopted"),
        "ready-owner",
    );
    assert_eq!(wt.as_deref(), Some("/wt/adopted"));
    assert_eq!(rev, 2);
}

#[test]
fn empty_worktree_ref_fills_only_when_new_owner_checkout_is_ready() {
    let (wt, rev) = run_owner_edit(PlanNodeKind::Lane, "old-owner", None, "ready-owner");
    assert_eq!(wt.as_deref(), Some("/wt/ready-owner"));
    assert_eq!(rev, 2);

    let (wt, rev) = run_owner_edit(PlanNodeKind::Lane, "old-owner", None, "sharer-ready");
    assert_eq!(wt.as_deref(), Some("/wt/ready-owner"));
    assert_eq!(rev, 2);

    let (wt, rev) = run_owner_edit(PlanNodeKind::Lane, "old-owner", None, "provisioning-owner");
    assert_eq!(wt, None);
    assert_eq!(rev, 2);

    let (wt, rev) = run_owner_edit(PlanNodeKind::Lane, "old-owner", None, "no-checkout");
    assert_eq!(wt, None);
    assert_eq!(rev, 2);
}

#[test]
fn non_lane_nodes_never_receive_or_clear_worktree_ref() {
    let (wt, rev) = run_owner_edit(PlanNodeKind::Build, "old-owner", None, "ready-owner");
    assert_eq!(wt, None);
    assert_eq!(rev, 2);

    let (wt, rev) = run_owner_edit(
        PlanNodeKind::Build,
        "old-owner",
        Some("/wt/old-owner"),
        "no-checkout",
    );
    assert_eq!(wt.as_deref(), Some("/wt/old-owner"));
    assert_eq!(rev, 2);
}

#[test]
fn same_owner_with_existing_worktree_is_noop_for_structural_revision() {
    let (wt, rev) = run_owner_edit(
        PlanNodeKind::Lane,
        "ready-owner",
        Some("/wt/ready-owner"),
        "ready-owner",
    );
    assert_eq!(wt.as_deref(), Some("/wt/ready-owner"));
    assert_eq!(rev, 1);

    let (wt, rev) = run_owner_edit(PlanNodeKind::Lane, "ready-owner", None, "ready-owner");
    assert_eq!(wt.as_deref(), Some("/wt/ready-owner"));
    assert_eq!(rev, 2);
}
