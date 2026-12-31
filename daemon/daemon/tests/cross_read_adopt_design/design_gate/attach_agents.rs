// SPDX-License-Identifier: AGPL-3.0-only
//! Agents that attach a design, at admission and in the command; `authz/tests/attach_design.rs` covers who is authorized.

use std::sync::atomic::Ordering;

use akort_daemon_authz::authz::CommandAction;
use akort_daemon_kernel::error::Rejection;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::state::AgentMeta;
use akort_daemon_runtime::daemon::Command;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::design::gate::{
    AdmittedDesignAttachment, VerifiedDesign, attach_design_command,
};
use akort_proto::v1::{self, IssueCode};

use super::super::adopt_gate::{code, host, ui_lane};
use super::support::{FILES, PATH, Workspace, attach_request};

pub(super) const LANE: &str = "attach";
pub(super) const LEAD: &str = "agent-attach-lead";
pub(super) const OTHER_LEAD: &str = "agent-other-lead";
pub(super) const WORKER: &str = "agent-attach-worker";
const OTHER_WORKER: &str = "agent-other-worker";

async fn seed_agent(workspace: &Workspace, id: &'static str, parent: &'static str, role: &str) {
    let role_key = role.to_owned();
    host(&workspace.daemon, move |tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", id, 1)),
            parent_id: Some(parent.into()),
            thread_id: format!("thread-{id}"),
            title: id.into(),
            role_key,
            state: Some(v1::AgentState::Running as i32),
            execution_environment_id: tx.env.to_owned(),
            ..Default::default()
        });
        let meta = AgentMeta {
            mission_id: ids::MISSION_LIVE.into(),
            ..Default::default()
        };
        tx.internal().agents.insert(id.into(), meta);
        Ok(())
    })
    .await
    .expect("seed agent");
}

async fn set_owner(workspace: &Workspace, owner: &'static str) {
    host(&workspace.daemon, move |tx| {
        let mut node = tx.get::<v1::PlanNode>(LANE).cloned().expect("lane");
        node.owner = owner.into();
        tx.put(node);
        Ok(())
    })
    .await
    .expect("set owner");
}

/// [`LANE`] belongs to [`WORKER`], who works for [`LEAD`].
pub(super) async fn workspace(name: &str) -> Workspace {
    let workspace = Workspace::new(name, &FILES);
    ui_lane(&workspace.daemon, LANE).await;
    for (id, parent, role) in [
        (LEAD, ids::AGENT_COORDINATOR, "lead"),
        (OTHER_LEAD, ids::AGENT_COORDINATOR, "lead"),
        (WORKER, LEAD, "implementer"),
        (OTHER_WORKER, LEAD, "implementer"),
    ] {
        seed_agent(&workspace, id, parent, role).await;
    }
    set_owner(&workspace, WORKER).await;
    workspace
}

pub(super) async fn admit(
    workspace: &Workspace,
    agent_id: &str,
    request: &v1::AttachDesignRequest,
) -> AdmittedDesignAttachment {
    let actor = Actor::agent("token", agent_id, "any", ids::MISSION_LIVE, 1, 1);
    let daemon = &workspace.daemon;
    daemon.admit_design_attachment(&actor, request).await
}

pub(super) async fn commit(
    workspace: &Workspace,
    request: v1::AttachDesignRequest,
    admitted: AdmittedDesignAttachment,
) -> Result<(), Rejection> {
    host(&workspace.daemon, move |tx| {
        attach_design_command(tx, &request, admitted).map(drop)
    })
    .await
}

fn assert_denied<T>(result: Result<T, Rejection>, what: &str) {
    let Err(refused) = result else {
        panic!("{what} was allowed");
    };
    assert_eq!(code(&refused), Some(IssueCode::PermissionDenied), "{what}");
}

#[test]
fn an_attach_is_authorized_by_the_rule_for_agents() {
    let request = attach_request(LANE, PATH, "");
    let identity = request.identity(ids::ENV_LOCAL).expect("identity");
    assert_eq!(identity.target.node_id.as_deref(), Some(LANE));
    assert_eq!(request.auth_action(&identity), CommandAction::AttachDesign);
}

#[tokio::test]
async fn agents_attach_what_the_daemon_reads_to_steps_they_own_or_coordinate() {
    let workspace = workspace("agent-attach-allowed").await;
    let digest = workspace.capture(PATH).bundle.digest();
    let allowed = [ids::AGENT_COORDINATOR, LEAD, WORKER];
    for agent_id in allowed {
        let request = attach_request(LANE, PATH, "");
        let admitted = admit(&workspace, agent_id, &request).await;
        assert!(admitted.result.is_ok(), "{agent_id}");
        let attached = commit(&workspace, request, admitted).await;
        attached.expect("attach");
    }
    let stored: Vec<_> = workspace.daemon.read(|state| {
        (1..=allowed.len())
            .map(|revision| {
                let artifact = state.get::<v1::Artifact>(&format!("{LANE}@{revision}"));
                artifact.expect("row").digest.clone()
            })
            .collect()
    });
    assert_eq!(stored, vec![format!("sha256:{digest}"); allowed.len()]);
    assert_eq!(workspace.stored(), ["blob"]);

    let request = attach_request(LANE, PATH, &"0".repeat(64));
    let admitted = admit(&workspace, WORKER, &request).await;
    let Err(refused) = admitted.result else {
        panic!("another digest was accepted");
    };
    assert_eq!(code(&refused), Some(IssueCode::RevisionConflict));
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn an_agent_without_the_right_is_refused_before_a_file_is_opened() {
    let workspace = workspace("agent-attach-denied").await;
    let captures = workspace.count_captures();
    for agent_id in [OTHER_LEAD, OTHER_WORKER, "agent-unknown"] {
        let request = attach_request(LANE, PATH, "");
        let admitted = admit(&workspace, agent_id, &request).await;
        assert_denied(admitted.result, agent_id);
    }
    let missing = attach_request("no-such-step", PATH, "");
    assert_denied(
        admit(&workspace, LEAD, &missing).await.result,
        "a missing step",
    );
    assert_eq!(captures.load(Ordering::SeqCst), 0);
    assert!(workspace.stored().is_empty());

    let allowed = admit(&workspace, WORKER, &attach_request(LANE, PATH, "")).await;
    assert!(allowed.result.is_ok());
    assert_eq!(captures.load(Ordering::SeqCst), 1, "the counter works");
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn an_agent_cannot_attach_an_external_reference() {
    let workspace = workspace("agent-attach-external").await;
    let request = v1::AttachDesignRequest {
        source: Some(v1::attach_design_request::Source::ExternalRef(
            "figma:map".into(),
        )),
        ..attach_request(LANE, PATH, &"0".repeat(64))
    };
    let admitted = admit(&workspace, WORKER, &request).await;
    assert_denied(admitted.result, "admission");

    let admitted = AdmittedDesignAttachment {
        agent_id: Some(WORKER.into()),
        fence: None,
        result: Ok(VerifiedDesign::External),
    };
    assert_denied(commit(&workspace, request, admitted).await, "the command");
    assert_eq!(workspace.attached(), 0);
    workspace.daemon.shutdown();
}

#[tokio::test]
async fn an_agent_that_loses_the_step_after_admission_attaches_nothing() {
    let workspace = workspace("agent-attach-lost").await;
    let request = attach_request(LANE, PATH, "");
    let admitted = admit(&workspace, WORKER, &request).await;
    assert!(admitted.result.is_ok());
    assert_eq!(workspace.stored(), ["claim", "data"]);

    set_owner(&workspace, OTHER_WORKER).await;
    assert_denied(commit(&workspace, request, admitted).await, "the command");
    assert_eq!(workspace.attached(), 0);
    assert!(workspace.stored().is_empty());
    workspace.daemon.shutdown();
}
