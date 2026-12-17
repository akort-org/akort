// SPDX-License-Identifier: AGPL-3.0-only
//! The `DesignGate` admission check shared by `RunReady`, `AdoptAgent` and MCP `Implement`.

use akort_proto::v1;
use akort_proto::v1::{IssueCode, PlanNodeKind};
use rusqlite::{OptionalExtension, params};
use sha2::Digest;

use crate::authz::ActorKind;
use crate::daemon::Actor;
use crate::error::{Rejection, gate_blocked, invalid, issue, not_found, revision_conflict};
use crate::state::{DaemonState, DesignBinding, DesignDecision, NodeMeta};
use crate::storage::Tx;

/// Paths whose change needs an approved design. Repo-relative; `**` spans directories, `*` one segment.
pub const UI_GLOBS: &[&str] = &[
    "**/*.tsx",
    "**/*.jsx",
    "**/*.vue",
    "**/*.svelte",
    "**/*.css",
    "**/*.scss",
    "**/*.html",
    "**/*.akort.design.json",
    "**/ui/**",
    "**/components/**",
];

const MAX_WAIVER_REASON_BYTES: usize = 1024;

pub enum DesignSource<'a> {
    /// A repo-relative `*.akort.design.json`.
    Path(&'a str),
    /// A user-integrated reference such as a `.fig` file.
    External(&'a str),
}

pub fn is_ui_path(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    UI_GLOBS.iter().any(|glob| {
        let pattern: Vec<&str> = glob.split('/').collect();
        glob_match(&pattern, &segments)
    })
}

fn glob_match(pattern: &[&str], path: &[&str]) -> bool {
    match pattern.split_first() {
        None => path.is_empty(),
        Some((&"**", rest)) => (0..=path.len()).any(|skip| glob_match(rest, &path[skip..])),
        Some((segment, rest)) => path
            .split_first()
            .is_some_and(|(head, tail)| segment_match(segment, head) && glob_match(rest, tail)),
    }
}

fn segment_match(pattern: &str, segment: &str) -> bool {
    match pattern.split_once('*') {
        Some((prefix, suffix)) => {
            segment.len() >= prefix.len() + suffix.len()
                && segment.starts_with(prefix)
                && segment.ends_with(suffix)
        }
        None => pattern == segment,
    }
}

/// A grant scope is UI when it is a file matching a UI glob, or a `/`-marked directory a UI glob can match inside.
pub fn is_ui_scope(scope: &str) -> bool {
    match scope.strip_suffix('/') {
        Some(dir) => {
            let segments: Vec<&str> = dir.split('/').collect();
            UI_GLOBS.iter().any(|glob| {
                let pattern: Vec<&str> = glob.split('/').collect();
                glob_matches_inside(&pattern, &segments)
            })
        }
        None => is_ui_path(scope),
    }
}

/// True when `pattern` matches some path strictly beneath the directory `dir`.
fn glob_matches_inside(pattern: &[&str], dir: &[&str]) -> bool {
    match pattern.split_first() {
        None => false,
        Some((&"**", rest)) => {
            rest.is_empty() || (0..=dir.len()).any(|skip| glob_matches_inside(rest, &dir[skip..]))
        }
        Some((segment, rest)) => match dir.split_first() {
            None => true,
            Some((head, tail)) => segment_match(segment, head) && glob_matches_inside(rest, tail),
        },
    }
}

fn locks_in_ui_scope(state: &DaemonState, node: &v1::PlanNode) -> bool {
    state
        .rows::<v1::FileLock>()
        .values()
        .any(|lock| lock.holder_lane_id == node.id && is_ui_scope(&lock.canonical_path))
}

/// The node's effective write scope: its lock scopes, plus its owner's declared files and `extra_files`, matched exactly.
fn in_ui_scope(state: &DaemonState, node: &v1::PlanNode, extra_files: &[String]) -> bool {
    let declared = state
        .internal
        .agents
        .get(&node.owner)
        .map(|meta| meta.owned_files.as_slice())
        .unwrap_or_default();
    extra_files
        .iter()
        .chain(declared)
        .any(|path| is_ui_path(path))
        || locks_in_ui_scope(state, node)
}

fn binding_open(binding: &DesignBinding, node: &v1::PlanNode) -> bool {
    binding_open_at(binding, node.structural_revision)
}

fn binding_open_at(binding: &DesignBinding, revision: u64) -> bool {
    binding.node_revision == revision
        && match binding.decision {
            DesignDecision::Approved => binding.content_digest.is_some(),
            DesignDecision::Waived => true,
            DesignDecision::Pending | DesignDecision::Revise => false,
        }
}

fn is_hotfix(node: &v1::PlanNode) -> bool {
    node.kind == Some(PlanNodeKind::Hotfix as i32)
}

/// The gate verdict from state alone; `extra_paths` adds paths beyond the node's own locks (adopt's dirty files).
pub fn design_gate_open(state: &DaemonState, node: &v1::PlanNode, extra_paths: &[String]) -> bool {
    if is_hotfix(node) {
        return true;
    }
    bound(state, &node.id).is_some_and(|binding| binding_open(binding, node))
        || !in_ui_scope(state, node, extra_paths)
}

/// `GrantFiles` on a RUNNING lane: UI-expanding `new_scopes` need an approval or waiver bound to `resulting_revision`; only a hotfix skips it.
pub fn check_design_gate_for_grant(
    tx: &Tx,
    node: &v1::PlanNode,
    new_scopes: &[String],
    resulting_revision: u64,
) -> Result<(), Rejection> {
    let running = tx
        .internal_ref()
        .nodes
        .get(&node.id)
        .is_some_and(|meta| meta.running);
    if !running || is_hotfix(node) || !new_scopes.iter().any(|scope| is_ui_scope(scope)) {
        return Ok(());
    }
    let open = bound(tx.state(), &node.id)
        .is_some_and(|binding| binding_open_at(binding, resulting_revision));
    if !open {
        return Err(gate_blocked(
            tx.make_ref("design_gate", &node.id, node.revision),
            1,
        ));
    }
    confirm_binding(tx, node)
}

fn bound<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a DesignBinding> {
    state
        .internal
        .node_design_adoption
        .get(node_id)
        .and_then(|entry| entry.design_bound.as_ref())
}

/// Admission check for every way into implementation; confirms the mirror against SQL and fails closed.
pub fn check_design_gate(
    tx: &Tx,
    node: &v1::PlanNode,
    extra_paths: &[String],
) -> Result<(), Rejection> {
    let blocked = || gate_blocked(tx.make_ref("design_gate", &node.id, node.revision), 1);
    if !design_gate_open(tx.state(), node, extra_paths) {
        return Err(blocked());
    }
    if is_hotfix(node) {
        return Ok(());
    }
    confirm_binding(tx, node)
}

/// Confirms the mirrored binding against the latest `design_approvals` row; fails closed.
fn confirm_binding(tx: &Tx, node: &v1::PlanNode) -> Result<(), Rejection> {
    let blocked = || gate_blocked(tx.make_ref("design_gate", &node.id, node.revision), 1);
    let Some(meta) = tx.internal_ref().nodes.get(&node.id) else {
        return Err(blocked());
    };
    let Some(binding) = bound(tx.state(), &node.id) else {
        return Ok(());
    };
    let row: Option<(i64, String, Option<String>)> = tx
        .sql
        .query_row(
            "SELECT revision, gate_state, content_digest FROM design_approvals
             WHERE plan_id = ?1 AND node_id = ?2 ORDER BY revision DESC LIMIT 1",
            params![meta.mission_id, node.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(sql_failed)?;
    let confirmed = row.is_some_and(|(revision, state, digest)| {
        u64::try_from(revision).ok() == Some(binding.revision)
            && state == gate_state(binding.decision)
            && digest == binding.content_digest
    });
    if confirmed { Ok(()) } else { Err(blocked()) }
}

fn sql_failed(_: rusqlite::Error) -> Rejection {
    issue(IssueCode::Unsupported)
}

fn sql_revision(revision: u64) -> Result<i64, Rejection> {
    i64::try_from(revision).map_err(|_| invalid())
}

fn gate_state(decision: DesignDecision) -> &'static str {
    match decision {
        DesignDecision::Pending => "pending",
        DesignDecision::Approved => "approved",
        DesignDecision::Revise => "revise",
        DesignDecision::Waived => "waived",
    }
}

fn require_owner(decider: &Actor) -> Result<(), Rejection> {
    if decider.kind == ActorKind::Owner {
        Ok(())
    } else {
        Err(issue(IssueCode::PermissionDenied))
    }
}

fn node_meta(tx: &Tx, node_id: &str) -> Result<(v1::PlanNode, NodeMeta), Rejection> {
    let node = tx
        .get::<v1::PlanNode>(node_id)
        .cloned()
        .ok_or_else(not_found)?;
    let meta = tx
        .internal_ref()
        .nodes
        .get(node_id)
        .cloned()
        .ok_or_else(not_found)?;
    Ok((node, meta))
}

fn next_revision(tx: &Tx, mission_id: &str, node_id: &str) -> Result<u64, Rejection> {
    let latest: Option<i64> = tx
        .sql
        .query_row(
            "SELECT MAX(revision) FROM design_approvals WHERE plan_id = ?1 AND node_id = ?2",
            params![mission_id, node_id],
            |row| row.get(0),
        )
        .map_err(sql_failed)?;
    u64::try_from(latest.unwrap_or(0))
        .map(|latest| latest + 1)
        .map_err(|_| issue(IssueCode::Unsupported))
}

fn bind(tx: &mut Tx, node_id: &str, binding: DesignBinding) {
    tx.internal()
        .node_design_adoption
        .entry(node_id.to_owned())
        .or_default()
        .design_bound = Some(binding);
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

/// The node's structural revision as the owner reviewed it; a decision on any other revision conflicts.
fn require_reviewed_revision(node: &v1::PlanNode, reviewed: u64) -> Result<(), Rejection> {
    if node.structural_revision == reviewed {
        Ok(())
    } else {
        Err(revision_conflict(node.structural_revision))
    }
}

fn decide(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
    review: Option<(&str, u64)>,
    decision: DesignDecision,
) -> Result<(), Rejection> {
    require_owner(decider)?;
    let (node, meta) = node_meta(tx, node_id)?;
    let Some(binding) = bound(tx.state(), node_id).cloned() else {
        return Err(not_found());
    };
    if let Some((_, reviewed)) = review {
        require_reviewed_revision(&node, reviewed)?;
        if binding.node_revision != reviewed {
            return Err(revision_conflict(node.structural_revision));
        }
    }
    let digest_matches =
        review.is_none_or(|(digest, _)| binding.content_digest.as_deref() == Some(digest));
    if binding.revision != revision
        || binding.decision != DesignDecision::Pending
        || !digest_matches
    {
        return Err(revision_conflict(binding.revision));
    }
    let updated = tx
        .sql
        .execute(
            "UPDATE design_approvals SET gate_state = ?1, approver = ?2, decided_at_ms = ?3
             WHERE plan_id = ?4 AND node_id = ?5 AND revision = ?6 AND gate_state = 'pending'",
            params![
                gate_state(decision),
                decider.principal,
                tx.now.timestamp_millis(),
                meta.mission_id,
                node_id,
                sql_revision(revision)?
            ],
        )
        .map_err(sql_failed)?;
    if updated != 1 {
        return Err(revision_conflict(binding.revision));
    }
    bind(
        tx,
        node_id,
        DesignBinding {
            decision,
            ..binding
        },
    );
    Ok(())
}

/// Owner **Approve Design** of `(revision, content_digest)` as reviewed at node structural revision `reviewed_node_revision`.
pub fn approve_design(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
    content_digest: &str,
    reviewed_node_revision: u64,
) -> Result<(), Rejection> {
    decide(
        tx,
        decider,
        node_id,
        revision,
        Some((content_digest, reviewed_node_revision)),
        DesignDecision::Approved,
    )
}

/// Owner **Revise**: the latest revision is rejected; its feedback is never stored.
pub fn revise_design(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
) -> Result<(), Rejection> {
    decide(tx, decider, node_id, revision, None, DesignDecision::Revise)
}

/// Owner-only skip waiver of the node as reviewed at `reviewed_node_revision`; stores a digest of `reason`, never its text (F200).
pub fn waive_design_gate(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    reviewed_node_revision: u64,
    reason: &str,
) -> Result<u64, Rejection> {
    require_owner(decider)?;
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > MAX_WAIVER_REASON_BYTES {
        return Err(invalid());
    }
    let (node, meta) = node_meta(tx, node_id)?;
    require_reviewed_revision(&node, reviewed_node_revision)?;
    let revision = next_revision(tx, &meta.mission_id, node_id)?;
    let now = tx.now.timestamp_millis();
    tx.sql
        .execute(
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver,
               decided_at_ms, waiver_reason, created_at_ms)
             VALUES (?1, ?2, ?3, 'waived', ?4, ?5, ?6, ?5)",
            params![
                meta.mission_id,
                node_id,
                sql_revision(revision)?,
                decider.principal,
                now,
                reason_digest(reason)
            ],
        )
        .map_err(sql_failed)?;
    bind(
        tx,
        node_id,
        DesignBinding {
            revision,
            content_digest: None,
            decision: DesignDecision::Waived,
            node_revision: node.structural_revision,
        },
    );
    Ok(revision)
}

fn reason_digest(reason: &str) -> String {
    format!(
        "sha256:{}",
        hex::encode(sha2::Sha256::digest(reason.as_bytes()))
    )
}

/// `DesignGate` admission check for MCP `Implement` spawns (F316.2; filled by `w4b-int-adopt-gate`).
pub(crate) fn check_design_gate_for_implement(
    _tx: &Tx,
    _mission_id: &str,
    _request: &v1::SpawnRequest,
) -> Result<(), Rejection> {
    Ok(())
}

pub(crate) struct AdmittedAdopt;

pub(crate) async fn admit_adopt_agent(
    _daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    _request: &v1::AdoptAgentRequest,
) -> AdmittedAdopt {
    AdmittedAdopt
}

pub(crate) fn adopt_agent_command(
    _tx: &mut Tx,
    _request: &v1::AdoptAgentRequest,
    _admitted: AdmittedAdopt,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub(crate) struct AdmittedDesignAttachment;

pub(crate) async fn admit_attach_design(
    _daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    _request: &v1::AttachDesignRequest,
) -> AdmittedDesignAttachment {
    AdmittedDesignAttachment
}

pub(crate) fn attach_design_command(
    _tx: &mut Tx,
    _request: &v1::AttachDesignRequest,
    _admitted: AdmittedDesignAttachment,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub(crate) fn approve_design_command(
    _tx: &mut Tx,
    _request: &v1::ApproveDesignRequest,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub(crate) fn revise_design_command(
    _tx: &mut Tx,
    _request: &v1::ReviseDesignRequest,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub(crate) fn waive_design_gate_command(
    _tx: &mut Tx,
    _request: &v1::WaiveDesignGateRequest,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub fn get_design_gate(
    _state: &DaemonState,
    _sql: &rusqlite::Connection,
    _target: &v1::Target,
) -> Result<v1::DesignGate, crate::error::DaemonError> {
    Err(crate::error::DaemonError::Unsupported(
        "GetDesignGate".into(),
    ))
}
