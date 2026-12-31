// SPDX-License-Identifier: AGPL-3.0-only
//! Design attachment and the design command handlers.

use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::params;

use super::agent_may_attach;
use super::decide::{decide_rev, waive_design_gate};
use super::folders::FolderView;
use super::native::{NativeBindingMeta, Runner, write_native_binding};
use super::pass::WitnessPass;
use super::snapshot::register_design_snapshot;
use super::{bind, next_revision, node_meta, sql_failed, sql_revision};
use crate::artifacts::staged::StagedBlob;
use crate::error::{Rejection, gate_blocked, invalid, issue, not_found, revision_conflict};
use crate::harness::workspace::{CheckoutFence, agent_checkout_fence};
use crate::state::{DesignBinding, DesignDecision, NodeMeta};
use crate::storage::{Accepted, Decision, Tx};

const WORKTREE_CHANGED_REASON: &str =
    "your worktree changed while the design was read; attach it again";

pub enum DesignSource<'a> {
    /// A repo-relative `.akd`, `.akdesign` or `.fig` file.
    Path(&'a str),
    /// A user-integrated reference such as a `.fig` file.
    External(&'a str),
}

/// Records a new pending design revision for `node_id`; returns its revision.
pub fn attach_design(
    tx: &mut Tx,
    node_id: &str,
    source: DesignSource<'_>,
    content_digest: &str,
) -> Result<u64, Rejection> {
    let (node, meta) = node_meta(tx, node_id)?;
    akort_proto::validate_sha256("content_digest", content_digest).map_err(|_| invalid())?;
    let (kind, reference) = match source {
        DesignSource::Path(path) if akort_proto::design_path_stem(path).is_some() => {
            ("akort_design", path)
        }
        DesignSource::Path(_) => return Err(invalid()),
        DesignSource::External(reference) if !reference.is_empty() => ("external_fig", reference),
        DesignSource::External(_) => return Err(invalid()),
    };
    let revision = next_revision(tx, &meta.mission_id, node_id)?;
    tx.sql
        .execute(
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
            params![
                meta.mission_id,
                node_id,
                sql_revision(revision)?,
                kind,
                reference,
                content_digest,
                tx.now.timestamp_millis()
            ],
        )
        .map_err(sql_failed)?;
    bind(
        tx,
        node_id,
        DesignBinding {
            revision,
            content_digest: Some(content_digest.to_owned()),
            decision: DesignDecision::Pending,
            node_revision: node.structural_revision,
        },
    );
    Ok(revision)
}

#[doc(hidden)]
pub fn command_node_and_mission(
    tx: &Tx,
    meta_field: &Option<v1::CommandMeta>,
) -> Result<(String, NodeMeta), Rejection> {
    let tgt = akort_daemon_kernel::ledger::target(meta_field)?;
    let node_id = akort_daemon_kernel::ledger::node_target(meta_field)?;
    let (_, meta) = node_meta(tx, &node_id)?;
    if tgt
        .mission_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .is_some_and(|mission_id| mission_id != meta.mission_id)
    {
        return Err(not_found());
    }
    Ok((node_id, meta))
}

fn owner_actor_from_tx(tx: &Tx) -> Result<Actor, Rejection> {
    if tx.get::<v1::Agent>(tx.actor).is_some()
        || crate::authz::canonical_agent_mission(tx.state(), tx.actor).is_some()
    {
        return Err(issue(IssueCode::PermissionDenied));
    }
    Ok(Actor::owner_with(tx.actor, tx.device))
}

#[doc(hidden)]
pub enum VerifiedDesign {
    /// The request had a receipt already, so nothing was read; the writer replays it.
    Answered,
    External,
    /// `blob` holds the bundle of `binding.witness`, and its digest is the design's.
    Local {
        binding: Box<NativeBindingMeta>,
        blob: StagedBlob,
        bundle_bytes: u64,
    },
}

#[doc(hidden)]
pub struct AdmittedDesignAttachment {
    /// The agent that asks; `None` for the owner or a device.
    #[doc(hidden)]
    pub agent_id: Option<String>,
    /// The worktree fence captured at admission; `None` for owner, devices, or agents in the mission's folder.
    #[doc(hidden)]
    pub fence: Option<CheckoutFence>,
    #[doc(hidden)]
    pub result: Result<VerifiedDesign, Rejection>,
}

/// The host failed to capture or store a design, and a retry can work.
#[doc(hidden)]
pub fn design_capture_blocked(code: &str) -> Rejection {
    gate_blocked(
        v1::Ref {
            kind: "design_capture".into(),
            id: code.into(),
            ..Default::default()
        },
        1,
    )
}

#[doc(hidden)]
pub fn attach_design_command(
    tx: &mut Tx,
    request: &v1::AttachDesignRequest,
    admitted: AdmittedDesignAttachment,
) -> Decision {
    let (node_id, meta) = command_node_and_mission(tx, &request.meta)?;
    let verified = admitted.result?;
    if let Some(agent_id) = &admitted.agent_id {
        let may_attach = tx
            .get::<v1::PlanNode>(&node_id)
            .is_some_and(|node| agent_may_attach(tx.state(), agent_id, &meta.mission_id, node));
        if !may_attach || matches!(verified, VerifiedDesign::External) {
            return Err(issue(IssueCode::PermissionDenied));
        }
    }
    let rev = match (request.source.as_ref(), verified) {
        (_, VerifiedDesign::Answered) => {
            tracing::warn!(
                code = "design_attach_replay_lost",
                %node_id,
                "the receipt that admission found is gone; the design has to be attached again"
            );
            return Err(revision_conflict(0));
        }
        (
            Some(v1::attach_design_request::Source::Path(path)),
            VerifiedDesign::Local {
                binding,
                blob,
                bundle_bytes,
            },
        ) => {
            if let Some(agent_id) = &admitted.agent_id {
                match agent_checkout_fence(tx.state(), agent_id) {
                    Ok(current) if current == admitted.fence => {}
                    Ok(_) => {
                        return Err(revision_conflict(0).with_reason(WORKTREE_CHANGED_REASON));
                    }
                    Err(error) => {
                        tracing::warn!(
                            code = "design_attach_checkout_changed",
                            agent_id,
                            %error,
                            "agent worktree is no longer ready at design attach commit"
                        );
                        return Err(revision_conflict(0).with_reason(WORKTREE_CHANGED_REASON));
                    }
                }
            }
            require_current(tx, &meta.mission_id, &node_id, &binding)?;
            let source = DesignSource::Path(path);
            let rev = attach_design(tx, &node_id, source, blob.sha256())?;
            write_native_binding(tx, &meta.mission_id, &node_id, rev, &binding)?;
            register_design_snapshot(
                tx,
                &meta.mission_id,
                &node_id,
                rev,
                blob.sha256(),
                bundle_bytes,
            );
            // Last, so that no later refusal can leave a final blob without its row.
            blob.publish(tx).map_err(|error| {
                tracing::warn!(
                    code = "design_blob_publish_failed",
                    %node_id,
                    %error,
                    "the captured design could not get its final name"
                );
                design_capture_blocked("IO_ERROR")
            })?;
            rev
        }
        (
            Some(v1::attach_design_request::Source::ExternalRef(reference)),
            VerifiedDesign::External,
        ) => {
            let source = DesignSource::External(reference);
            attach_design(tx, &node_id, source, &request.content_digest)?
        }
        _ => return Err(invalid()),
    };
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("design_artifacts", &format!("{node_id}@{rev}"), rev)),
    ))
}

/// Folder and files must still be what admission captured.
fn require_current(
    tx: &Tx,
    mission_id: &str,
    node_id: &str,
    binding: &NativeBindingMeta,
) -> Result<(), Rejection> {
    let runner = Runner::Mission(mission_id);
    let folders =
        FolderView::for_runner(tx.state(), tx.sql, mission_id, runner).map_err(sql_failed)?;
    let is_unchanged = binding.is_current(&folders, runner.mission_and_project(tx.state()))
        && WitnessPass::default()
            .check(&binding.root, &binding.witness)
            .opens_gate(node_id);
    if is_unchanged {
        Ok(())
    } else {
        Err(revision_conflict(0))
    }
}

#[doc(hidden)]
pub fn approve_design_command(tx: &mut Tx, request: &v1::ApproveDesignRequest) -> Decision {
    let (node_id, _) = command_node_and_mission(tx, &request.meta)?;
    let decider = owner_actor_from_tx(tx)?;
    let reviewed = akort_daemon_kernel::ledger::meta(&request.meta)?.expected_revision;
    let rev = decide_rev(
        tx,
        &decider,
        &node_id,
        request.artifact_revision,
        Some(&request.content_digest),
        Some(reviewed),
        DesignDecision::Approved,
    )?;
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("design_gate", &node_id, rev)),
    ))
}

#[doc(hidden)]
pub fn revise_design_command(tx: &mut Tx, request: &v1::ReviseDesignRequest) -> Decision {
    let (node_id, _) = command_node_and_mission(tx, &request.meta)?;
    let decider = owner_actor_from_tx(tx)?;
    let reviewed = akort_daemon_kernel::ledger::meta(&request.meta)?.expected_revision;
    let rev = decide_rev(
        tx,
        &decider,
        &node_id,
        request.artifact_revision,
        None,
        Some(reviewed),
        DesignDecision::Revise,
    )?;
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("design_gate", &node_id, rev)),
    ))
}

#[doc(hidden)]
pub fn waive_design_gate_command(tx: &mut Tx, request: &v1::WaiveDesignGateRequest) -> Decision {
    let (node_id, _) = command_node_and_mission(tx, &request.meta)?;
    let decider = owner_actor_from_tx(tx)?;
    let reviewed = akort_daemon_kernel::ledger::meta(&request.meta)?.expected_revision;
    let rev = waive_design_gate(tx, &decider, &node_id, reviewed, &request.reason)?;
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("design_gate", &node_id, rev)),
    ))
}
