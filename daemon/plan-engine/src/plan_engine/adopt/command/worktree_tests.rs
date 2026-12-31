use akort_proto::v1::{self, AgentState, PlanNodeKind};
use chrono::{TimeZone, Utc};

use super::{AdoptEvidence, AdoptRequest, adopt_agent, workspace_shared};
use crate::daemon::Actor;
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

fn seed_mission(tx: &mut Tx, project_id: &str, workspace_id: Option<&str>, mission_id: &str) {
    tx.put(v1::Project {
        r#ref: Some(tx.make_ref("projects", project_id, 1)),
        workspace_ref: workspace_id.map(|id| tx.make_ref("workspaces", id, 1)),
        ..Default::default()
    });
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", mission_id, 1)),
        project_id: project_id.into(),
        root_id: "root".into(),
        ..Default::default()
    });
}

fn seed_agent(
    tx: &mut Tx,
    id: &str,
    parent_id: Option<&str>,
    role: &str,
    state: AgentState,
    checkout: Option<AgentCheckout>,
    checkout_from: Option<&str>,
) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        parent_id: parent_id.map(str::to_owned),
        role_key: role.into(),
        state: Some(state as i32),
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

fn run_adopt_case(
    initial_owner: &str,
    initial_worktree: Option<&str>,
    adopter: &str,
) -> (Option<String>, u64) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        seed_mission(tx, "p1", Some("ws"), "m1");
        seed_agent(tx, "root", None, "root", AgentState::Running, None, None);
        seed_agent(
            tx,
            "old-owner",
            Some("root"),
            "lead",
            AgentState::Waiting,
            Some(checkout("/wt/old-owner", CheckoutState::Ready, false)),
            None,
        );
        seed_agent(
            tx,
            "ready-lead",
            Some("root"),
            "lead",
            AgentState::Running,
            Some(checkout("/wt/ready-lead", CheckoutState::Ready, false)),
            None,
        );
        seed_agent(
            tx,
            "prov-lead",
            Some("root"),
            "lead",
            AgentState::Running,
            Some(checkout(
                "/wt/prov-lead",
                CheckoutState::Provisioning,
                false,
            )),
            None,
        );
        seed_agent(
            tx,
            "sharing-lead",
            Some("root"),
            "lead",
            AgentState::Running,
            None,
            Some("ready-lead"),
        );
        seed_agent(
            tx,
            "plain-lead",
            Some("root"),
            "lead",
            AgentState::Running,
            None,
            None,
        );

        tx.put(v1::PlanNode {
            id: "n1".into(),
            kind: Some(PlanNodeKind::Lane as i32),
            revision: 1,
            structural_revision: 3,
            owner: initial_owner.into(),
            worktree_ref: initial_worktree.map(|path| tx.make_ref("worktree", path, 0)),
            ..Default::default()
        });
        tx.internal()
            .nodes
            .entry("n1".into())
            .or_default()
            .mission_id = "m1".into();

        let request = AdoptRequest {
            agent_id: adopter,
            node_id: "n1",
            mission_id: "m1",
        };
        let evidence = AdoptEvidence {
            head_sha: "a".repeat(40),
            dirty_paths: Vec::new(),
            workspace_id: Some("ws".into()),
            workspace_path: None,
            git_dir: None,
            snapshot_fingerprint: None,
            tree_fingerprint: None,
            observed_node_revision: None,
            observed_agent_stamp: None,
            fence_required: false,
        };
        adopt_agent(tx, &Actor::owner(), &request, &evidence)?;
        let node = tx.get::<v1::PlanNode>("n1").expect("node");
        Ok((
            node.worktree_ref.as_ref().map(|r| r.id.clone()),
            node.structural_revision,
        ))
    })
    .expect("ledger")
    .expect("adopt")
}

#[test]
fn adopt_updates_worktree_ref_without_bumping_structural_revision() {
    let (wt, rev) = run_adopt_case("old-owner", Some("/wt/old-owner"), "ready-lead");
    assert_eq!(wt.as_deref(), Some("/wt/ready-lead"));
    assert_eq!(rev, 3);

    let (wt, rev) = run_adopt_case("old-owner", Some("/wt/old-owner"), "prov-lead");
    assert_eq!(wt, None);
    assert_eq!(rev, 3);

    let (wt, rev) = run_adopt_case("old-owner", Some("/wt/old-owner"), "sharing-lead");
    assert_eq!(wt.as_deref(), Some("/wt/ready-lead"));
    assert_eq!(rev, 3);

    let (wt, rev) = run_adopt_case("old-owner", Some("/wt/old-owner"), "plain-lead");
    assert_eq!(wt, None);
    assert_eq!(rev, 3);

    let (wt, rev) = run_adopt_case("old-owner", Some("/custom/person"), "ready-lead");
    assert_eq!(wt.as_deref(), Some("/custom/person"));
    assert_eq!(rev, 3);

    let (wt, rev) = run_adopt_case("old-owner", None, "ready-lead");
    assert_eq!(wt.as_deref(), Some("/wt/ready-lead"));
    assert_eq!(rev, 3);
}

#[test]
fn workspace_shared_tracks_own_checkout_sharers_and_project_folder() {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        seed_mission(tx, "p1", Some("ws"), "m1");
        seed_agent(
            tx,
            "own-alone",
            None,
            "lead",
            AgentState::Running,
            Some(checkout("/wt/own-alone", CheckoutState::Ready, false)),
            None,
        );
        seed_agent(
            tx,
            "done-sharer",
            Some("own-alone"),
            "reviewer",
            AgentState::Done,
            None,
            Some("own-alone"),
        );
        seed_agent(
            tx,
            "own-shared",
            None,
            "lead",
            AgentState::Running,
            Some(checkout("/wt/own-shared", CheckoutState::Ready, false)),
            None,
        );
        seed_agent(
            tx,
            "live-sharer",
            Some("own-shared"),
            "reviewer",
            AgentState::Running,
            None,
            Some("own-shared"),
        );
        seed_agent(
            tx,
            "project-solo",
            None,
            "lead",
            AgentState::Running,
            None,
            None,
        );

        assert!(
            !workspace_shared(tx.state(), "own-alone"),
            "own checkout with only a Done sharer is not shared"
        );
        assert!(
            workspace_shared(tx.state(), "own-shared"),
            "own checkout with a live sharer is shared"
        );
        assert!(
            workspace_shared(tx.state(), "live-sharer"),
            "sharer with a live owner is shared"
        );
        assert!(
            !workspace_shared(tx.state(), "project-solo"),
            "agents with their own worktrees do not count as sharing the project folder"
        );

        seed_agent(
            tx,
            "project-peer",
            None,
            "lead",
            AgentState::Waiting,
            None,
            None,
        );
        assert!(
            workspace_shared(tx.state(), "project-solo"),
            "two live agents without checkouts share the project folder"
        );
        assert!(
            !workspace_shared(tx.state(), "own-alone"),
            "extra project-folder agents do not make an isolated checkout shared"
        );
        Ok(())
    })
    .expect("ledger")
    .expect("check");
}

#[test]
fn workspace_shared_returns_true_when_unisolated_agent_has_no_workspace() {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        seed_mission(tx, "p1", None, "m1");
        seed_agent(
            tx,
            "unresolvable",
            None,
            "lead",
            AgentState::Running,
            None,
            None,
        );
        assert!(workspace_shared(tx.state(), "unresolvable"));
        Ok(())
    })
    .expect("ledger")
    .expect("check");
}
