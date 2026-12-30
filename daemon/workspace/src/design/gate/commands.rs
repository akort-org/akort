// SPDX-License-Identifier: AGPL-3.0-only
//! Design attachment and the design command handlers.

use std::path::PathBuf;

use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::params;

use super::decide::{decide_rev, waive_design_gate};
use super::native::{NativeBindingMeta, write_native_binding};
use super::snapshot::register_design_snapshot;
use super::{bind, next_revision, node_meta, sql_failed, sql_revision};
use crate::daemon::Actor;
use crate::design::engine::{artifact_sha256, read_artifact};
use crate::error::{Rejection, invalid, issue, not_found, revision_conflict, unsupported};
use crate::state::{DesignBinding, DesignDecision, NodeMeta};
use crate::storage::{Accepted, Decision, Tx};

pub enum DesignSource<'a> {
    /// A repo-relative `*.akort.design.json`.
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
        DesignSource::Path(path) if path.ends_with(".akort.design.json") => ("akort_design", path),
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
    let tgt = crate::mission::target(meta_field)?;
    let node_id = crate::plan_engine::node_target(meta_field)?;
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
    External,
    Local {
        project_id: String,
        root: PathBuf,
        workspace_id: Option<String>,
        from_repo_binding: bool,
    },
}

#[doc(hidden)]
pub struct AdmittedDesignAttachment {
    #[doc(hidden)]
    pub result: Result<VerifiedDesign, Rejection>,
}

#[doc(hidden)]
pub fn attach_design_command(
    tx: &mut Tx,
    request: &v1::AttachDesignRequest,
    admitted: AdmittedDesignAttachment,
) -> Decision {
    let (node_id, meta) = command_node_and_mission(tx, &request.meta)?;
    let verified = admitted.result?;
    let mut local_binding: Option<NativeBindingMeta> = None;
    let mut snapshot_bytes: Option<u64> = None;
    if let VerifiedDesign::Local {
        project_id,
        root,
        workspace_id,
        from_repo_binding,
    } = verified
    {
        let current_project = tx
            .get::<v1::Mission>(&meta.mission_id)
            .map(|m| m.project_id.as_str());
        if current_project != Some(project_id.as_str()) {
            return Err(revision_conflict(0));
        }
        let current_bound =
            crate::docs::bound_root(tx.sql, &project_id).map_err(|_| unsupported())?;
        if from_repo_binding {
            if current_bound.as_deref() != Some(root.as_path()) {
                return Err(revision_conflict(0));
            }
        } else {
            if current_bound.is_some() {
                return Err(revision_conflict(0));
            }
            let current_ws = tx
                .get::<v1::Project>(&project_id)
                .and_then(|p| p.workspace_ref.as_ref())
                .map(|ws| ws.id.as_str())
                .filter(|id| !id.trim().is_empty());
            if current_ws != workspace_id.as_deref() {
                return Err(revision_conflict(0));
            }
        }
        if let Some(v1::attach_design_request::Source::Path(rel_path)) = request.source.as_ref() {
            let bytes = read_artifact(&root, rel_path).map_err(|_| revision_conflict(0))?;
            if artifact_sha256(&bytes) != request.content_digest {
                return Err(revision_conflict(0));
            }
            snapshot_bytes = Some(bytes.len() as u64);
        }
        local_binding = Some(NativeBindingMeta {
            project_id,
            root: root.to_string_lossy().into_owned(),
            workspace_id,
            from_repo_binding,
        });
    }
    let source = match request.source.as_ref() {
        Some(v1::attach_design_request::Source::Path(path)) => DesignSource::Path(path),
        Some(v1::attach_design_request::Source::ExternalRef(reference)) => {
            DesignSource::External(reference)
        }
        None => return Err(invalid()),
    };
    let rev = attach_design(tx, &node_id, source, &request.content_digest)?;
    if let Some(binding) = local_binding.as_ref() {
        write_native_binding(tx, &meta.mission_id, &node_id, rev, binding)?;
    }
    if let Some(size_bytes) = snapshot_bytes {
        register_design_snapshot(
            tx,
            &meta.mission_id,
            &node_id,
            rev,
            &request.content_digest,
            size_bytes,
        );
    }
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("design_artifacts", &format!("{node_id}@{rev}"), rev)),
    ))
}

#[doc(hidden)]
pub fn approve_design_command(tx: &mut Tx, request: &v1::ApproveDesignRequest) -> Decision {
    let (node_id, _) = command_node_and_mission(tx, &request.meta)?;
    let decider = owner_actor_from_tx(tx)?;
    let reviewed = crate::mission::meta(&request.meta)?.expected_revision;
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
    let reviewed = crate::mission::meta(&request.meta)?.expected_revision;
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
    let reviewed = crate::mission::meta(&request.meta)?.expected_revision;
    let rev = waive_design_gate(tx, &decider, &node_id, reviewed, &request.reason)?;
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("design_gate", &node_id, rev)),
    ))
}
