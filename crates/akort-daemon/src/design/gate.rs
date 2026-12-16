// SPDX-License-Identifier: AGPL-3.0-only
//! The `DesignGate` admission check shared by `RunReady`, `AdoptAgent` and MCP `Implement`.

use akort_proto::v1;
use akort_proto::v1::{IssueCode, PlanNodeKind};
use rusqlite::{OptionalExtension, params};
use sha2::Digest;

use crate::authz::ActorKind;
use crate::daemon::{Actor, ledger_scrub};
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

const MAX_DIGEST_BYTES: usize = 128;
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

fn in_ui_scope(state: &DaemonState, node: &v1::PlanNode, extra_paths: &[String]) -> bool {
    extra_paths.iter().any(|path| is_ui_path(path))
        || state
            .rows::<v1::FileLock>()
            .values()
            .any(|lock| lock.holder_lane_id == node.id && is_ui_path(&lock.canonical_path))
}

fn binding_open(binding: &DesignBinding, node: &v1::PlanNode) -> bool {
    binding.node_revision == node.structural_revision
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
    if content_digest.is_empty() || content_digest.len() > MAX_DIGEST_BYTES {
        return Err(invalid());
    }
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

fn decide(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
    content_digest: Option<&str>,
    decision: DesignDecision,
) -> Result<(), Rejection> {
    require_owner(decider)?;
    let (node, meta) = node_meta(tx, node_id)?;
    let Some(binding) = bound(tx.state(), node_id).cloned() else {
        return Err(not_found());
    };
    let digest_matches =
        content_digest.is_none_or(|digest| binding.content_digest.as_deref() == Some(digest));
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
    let binding = DesignBinding {
        decision,
        node_revision: node.structural_revision,
        ..binding
    };
    bind(tx, node_id, binding);
    Ok(())
}

/// Owner **Approve Design**, bound to `(revision, content_digest)` and the node's current structural revision.
pub fn approve_design(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
    content_digest: &str,
) -> Result<(), Rejection> {
    decide(
        tx,
        decider,
        node_id,
        revision,
        Some(content_digest),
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

/// Owner-only skip waiver; stores a digest of `reason`, never its text (F200).
pub fn waive_design_gate(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    reason: &str,
) -> Result<u64, Rejection> {
    require_owner(decider)?;
    let reason = reason.trim();
    if reason.is_empty() || reason.len() > MAX_WAIVER_REASON_BYTES {
        return Err(invalid());
    }
    let (node, meta) = node_meta(tx, node_id)?;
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

/// F200: drops the waiver's free text before the request reaches the receipt ledger.
pub fn scrub_waiver_reason(request: &mut v1::WaiveDesignGateRequest) {
    ledger_scrub::field(&mut request.reason);
}

/// F200: drops a rejected revision's feedback before the request reaches the receipt ledger.
pub fn scrub_revise_feedback(request: &mut v1::ReviseDesignRequest) {
    ledger_scrub::field(&mut request.feedback);
}
