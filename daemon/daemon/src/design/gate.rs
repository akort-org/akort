// SPDX-License-Identifier: AGPL-3.0-only
//! The `DesignGate` admission check shared by `RunReady`, `AdoptAgent` and MCP `Implement`.

use std::collections::BTreeSet;
use std::path::PathBuf;

use akort_proto::v1;
use akort_proto::v1::{IssueCode, PlanNodeKind};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::Digest;

use crate::authz::{ActorKind, ReadScope};
use crate::daemon::Actor;
use crate::design::engine::{ArtifactPathError, artifact_sha256, parse_design, read_artifact};
use crate::error::{
    DaemonError, Rejection, gate_blocked, invalid, issue, not_found, revision_conflict, unsupported,
};
use crate::state::{DaemonState, DesignBinding, DesignDecision, NodeMeta};
use crate::storage::{Accepted, Decision, Tx};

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
const DESIGN_NATIVE_ROOT_PREFIX: &str = "design.native_root.";
const DESIGN_REVOCATION_PREFIX: &str = "design.revocation.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WaiverRevocation {
    revision: u64,
    revoked_waiver_revision: u64,
    approver: String,
    decided_at_ms: i64,
    node_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct NativeBindingMeta {
    project_id: String,
    root: String,
    workspace_id: Option<String>,
    from_repo_binding: bool,
}

fn native_root_key(plan_id: &str, node_id: &str, revision: u64) -> String {
    format!(
        "{DESIGN_NATIVE_ROOT_PREFIX}{}:{}:{}:{}:{revision}",
        plan_id.len(),
        plan_id,
        node_id.len(),
        node_id
    )
}

fn revocation_key(plan_id: &str, node_id: &str) -> String {
    format!(
        "{DESIGN_REVOCATION_PREFIX}{}:{}:{}:{}",
        plan_id.len(),
        plan_id,
        node_id.len(),
        node_id
    )
}

fn read_waiver_revocation(
    sql: &rusqlite::Connection,
    plan_id: &str,
    node_id: &str,
) -> Result<Option<WaiverRevocation>, rusqlite::Error> {
    let raw: Option<String> = sql
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![revocation_key(plan_id, node_id)],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        Some(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|_| rusqlite::Error::InvalidQuery),
        None => Ok(None),
    }
}

fn read_native_binding(
    sql: &rusqlite::Connection,
    plan_id: &str,
    node_id: &str,
    revision: u64,
) -> Result<Option<NativeBindingMeta>, rusqlite::Error> {
    let stored: Option<String> = sql
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![native_root_key(plan_id, node_id, revision)],
            |row| row.get(0),
        )
        .optional()?;
    match stored {
        Some(json) => serde_json::from_str(&json)
            .map(Some)
            .map_err(|_| rusqlite::Error::InvalidQuery),
        None => Ok(None),
    }
}

fn write_native_binding(
    tx: &Tx,
    plan_id: &str,
    node_id: &str,
    revision: u64,
    binding: &NativeBindingMeta,
) -> Result<(), Rejection> {
    let encoded = serde_json::to_string(binding).map_err(|_| unsupported())?;
    tx.sql
        .execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
            params![native_root_key(plan_id, node_id, revision), encoded],
        )
        .map_err(sql_failed)?;
    Ok(())
}

struct NativeAttachment<'a> {
    plan_id: &'a str,
    node_id: &'a str,
    revision: u64,
    artifact_kind: Option<&'a str>,
    artifact_ref: Option<&'a str>,
    expected_digest: Option<&'a str>,
}

/// Verifies a native `.akort.design.json` attachment against BOTH its recorded project/repo/workspace binding
/// AND the current file's SHA-256 on disk. Fails closed whenever metadata is missing, project binding moved,
/// or file content changed.
fn verify_native_attachment_digest(
    state: &DaemonState,
    sql: &rusqlite::Connection,
    attachment: &NativeAttachment<'_>,
) -> Result<bool, rusqlite::Error> {
    if attachment.artifact_kind != Some("akort_design") {
        return Ok(true);
    }
    let (Some(rel_path), Some(expected)) = (attachment.artifact_ref, attachment.expected_digest)
    else {
        return Ok(false);
    };
    let Some(stored) = read_native_binding(
        sql,
        attachment.plan_id,
        attachment.node_id,
        attachment.revision,
    )?
    else {
        return Ok(false);
    };
    let current_project = state
        .get::<v1::Mission>(attachment.plan_id)
        .map(|m| m.project_id.as_str());
    if current_project != Some(stored.project_id.as_str()) {
        return Ok(false);
    }
    let current_bound = crate::docs::bound_root(sql, &stored.project_id)?;
    let root = PathBuf::from(&stored.root);
    if stored.from_repo_binding {
        if current_bound.as_deref() != Some(root.as_path()) {
            return Ok(false);
        }
    } else {
        if current_bound.is_some() {
            return Ok(false);
        }
        let current_ws = state
            .get::<v1::Project>(&stored.project_id)
            .and_then(|p| p.workspace_ref.as_ref())
            .map(|ws| ws.id.as_str())
            .filter(|id| !id.trim().is_empty());
        if current_ws != stored.workspace_id.as_deref() {
            return Ok(false);
        }
    }
    let Ok(bytes) = read_artifact(&root, rel_path) else {
        return Ok(false);
    };
    Ok(artifact_sha256(&bytes) == expected)
}

/// True when `grant` (canonical exact file or `/`-marked directory) covers `scope` (exact file or `/`-marked directory).
pub fn scope_covers(grant: &str, scope: &str) -> bool {
    if grant == scope {
        return true;
    }
    match grant.strip_suffix('/') {
        Some(dir) => scope
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/')),
        None => false,
    }
}

fn node_covers_scope(state: &DaemonState, node_id: &str, scope: &str) -> bool {
    state
        .rows::<v1::FileLock>()
        .values()
        .any(|lock| lock.holder_lane_id == node_id && scope_covers(&lock.canonical_path, scope))
}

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
        .any(|path| is_ui_scope(path))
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

/// Confirms the mirrored binding against the latest `design_approvals` row, revocation state, and native file digest; fails closed.
fn confirm_binding(tx: &Tx, node: &v1::PlanNode) -> Result<(), Rejection> {
    let blocked = || gate_blocked(tx.make_ref("design_gate", &node.id, node.revision), 1);
    let Some(meta) = tx.internal_ref().nodes.get(&node.id) else {
        return Err(blocked());
    };
    let Some(binding) = bound(tx.state(), &node.id) else {
        return Ok(());
    };
    if let Some(revocation) =
        read_waiver_revocation(tx.sql, &meta.mission_id, &node.id).map_err(sql_failed)?
        && revocation.revision >= binding.revision
    {
        return Err(blocked());
    }
    type ConfirmRow = (i64, String, Option<String>, Option<String>, Option<String>);
    let row: Option<ConfirmRow> = tx
        .sql
        .query_row(
            "SELECT revision, gate_state, artifact_kind, artifact_ref, content_digest FROM design_approvals
             WHERE plan_id = ?1 AND node_id = ?2 ORDER BY revision DESC LIMIT 1",
            params![meta.mission_id, node.id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(sql_failed)?;
    let Some((revision, state, artifact_kind, artifact_ref, digest)) = row else {
        return Err(blocked());
    };
    let confirmed = u64::try_from(revision).ok() == Some(binding.revision)
        && state == gate_state(binding.decision)
        && digest == binding.content_digest;
    if !confirmed {
        return Err(blocked());
    }
    let native_ok = verify_native_attachment_digest(
        tx.state(),
        tx.sql,
        &NativeAttachment {
            plan_id: &meta.mission_id,
            node_id: &node.id,
            revision: binding.revision,
            artifact_kind: artifact_kind.as_deref(),
            artifact_ref: artifact_ref.as_deref(),
            expected_digest: digest.as_deref(),
        },
    )
    .map_err(sql_failed)?;
    if native_ok { Ok(()) } else { Err(blocked()) }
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
    let sql_max = u64::try_from(latest.unwrap_or(0)).map_err(|_| issue(IssueCode::Unsupported))?;
    let rev_max = read_waiver_revocation(tx.sql, mission_id, node_id)
        .map_err(sql_failed)?
        .map_or(0, |revocation| revocation.revision);
    Ok(sql_max.max(rev_max) + 1)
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

fn decide_rev(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
    expected_digest: Option<&str>,
    reviewed_node_revision: Option<u64>,
    decision: DesignDecision,
) -> Result<u64, Rejection> {
    require_owner(decider)?;
    let (node, meta) = node_meta(tx, node_id)?;
    let Some(binding) = bound(tx.state(), node_id).cloned() else {
        return Err(not_found());
    };
    if let Some(reviewed) = reviewed_node_revision {
        require_reviewed_revision(&node, reviewed)?;
        if decision == DesignDecision::Approved && binding.node_revision != reviewed {
            return Err(revision_conflict(node.structural_revision));
        }
    }
    let digest_matches =
        expected_digest.is_none_or(|digest| binding.content_digest.as_deref() == Some(digest));
    if binding.revision != revision || !digest_matches {
        return Err(revision_conflict(binding.revision));
    }
    if binding.decision == DesignDecision::Pending {
        if decision == DesignDecision::Approved {
            let row: Option<(Option<String>, Option<String>, Option<String>)> = tx
                .sql
                .query_row(
                    "SELECT artifact_kind, artifact_ref, content_digest FROM design_approvals
                     WHERE plan_id = ?1 AND node_id = ?2 AND revision = ?3",
                    params![meta.mission_id, node_id, sql_revision(revision)?],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(sql_failed)?;
            let native_ok = match row {
                Some((kind, reference, digest)) => verify_native_attachment_digest(
                    tx.state(),
                    tx.sql,
                    &NativeAttachment {
                        plan_id: &meta.mission_id,
                        node_id,
                        revision,
                        artifact_kind: kind.as_deref(),
                        artifact_ref: reference.as_deref(),
                        expected_digest: digest.as_deref(),
                    },
                )
                .map_err(sql_failed)?,
                None => false,
            };
            if !native_ok {
                return Err(revision_conflict(binding.revision));
            }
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
        return Ok(revision);
    }

    // Owner-only reverse states append a new revision because decided rows are immutable in SQLite.
    let artifact_row: Option<(i64, String, String, String)> = match (binding.decision, decision) {
        (DesignDecision::Approved, DesignDecision::Revise)
        | (DesignDecision::Revise, DesignDecision::Approved) => tx
            .sql
            .query_row(
                "SELECT revision, artifact_kind, artifact_ref, content_digest FROM design_approvals
                 WHERE plan_id = ?1 AND node_id = ?2 AND revision = ?3 AND artifact_kind IS NOT NULL",
                params![meta.mission_id, node_id, sql_revision(revision)?],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(sql_failed)?,
        (DesignDecision::Waived, DesignDecision::Revise) => tx
            .sql
            .query_row(
                "SELECT revision, artifact_kind, artifact_ref, content_digest FROM design_approvals
                 WHERE plan_id = ?1 AND node_id = ?2 AND artifact_kind IS NOT NULL
                 ORDER BY revision DESC LIMIT 1",
                params![meta.mission_id, node_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(sql_failed)?,
        _ => return Err(revision_conflict(binding.revision)),
    };
    let next_rev = next_revision(tx, &meta.mission_id, node_id)?;
    let now = tx.now.timestamp_millis();

    // Artifact-free revocation of a pre-attachment waiver: SQLite requires artifact_kind for 'revise' rows,
    // so persist a durable WaiverRevocation in `meta` at `next_rev` and close the binding.
    let Some((source_rev, kind, reference, digest)) = artifact_row else {
        if (binding.decision, decision) != (DesignDecision::Waived, DesignDecision::Revise) {
            return Err(revision_conflict(binding.revision));
        }
        let revocation = WaiverRevocation {
            revision: next_rev,
            revoked_waiver_revision: revision,
            approver: decider.principal.clone(),
            decided_at_ms: now,
            node_revision: node.structural_revision,
        };
        let encoded = serde_json::to_string(&revocation).map_err(|_| unsupported())?;
        tx.sql
            .execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                params![revocation_key(&meta.mission_id, node_id), encoded],
            )
            .map_err(sql_failed)?;
        bind(
            tx,
            node_id,
            DesignBinding {
                revision: next_rev,
                content_digest: None,
                decision: DesignDecision::Revise,
                node_revision: node.structural_revision,
            },
        );
        return Ok(next_rev);
    };

    let source_rev_u64 = u64::try_from(source_rev).map_err(|_| issue(IssueCode::Unsupported))?;
    let carried_binding = read_native_binding(tx.sql, &meta.mission_id, node_id, source_rev_u64)
        .map_err(sql_failed)?;
    if decision == DesignDecision::Approved
        && !verify_native_attachment_digest(
            tx.state(),
            tx.sql,
            &NativeAttachment {
                plan_id: &meta.mission_id,
                node_id,
                revision: source_rev_u64,
                artifact_kind: Some(&kind),
                artifact_ref: Some(&reference),
                expected_digest: Some(&digest),
            },
        )
        .map_err(sql_failed)?
    {
        return Err(revision_conflict(binding.revision));
    }

    tx.sql
        .execute(
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending', ?7)",
            params![
                meta.mission_id,
                node_id,
                sql_revision(next_rev)?,
                kind,
                reference,
                digest,
                now
            ],
        )
        .map_err(sql_failed)?;
    let updated = tx
        .sql
        .execute(
            "UPDATE design_approvals SET gate_state = ?1, approver = ?2, decided_at_ms = ?3
             WHERE plan_id = ?4 AND node_id = ?5 AND revision = ?6 AND gate_state = 'pending'",
            params![
                gate_state(decision),
                decider.principal,
                now,
                meta.mission_id,
                node_id,
                sql_revision(next_rev)?
            ],
        )
        .map_err(sql_failed)?;
    if updated != 1 {
        return Err(revision_conflict(next_rev));
    }
    if kind == "akort_design"
        && let Some(native_binding) = carried_binding.as_ref()
    {
        write_native_binding(tx, &meta.mission_id, node_id, next_rev, native_binding)?;
    }
    if kind == "akort_design" {
        carry_design_snapshot(
            tx,
            &meta.mission_id,
            node_id,
            source_rev_u64,
            next_rev,
            &digest,
        )?;
    }
    bind(
        tx,
        node_id,
        DesignBinding {
            revision: next_rev,
            content_digest: Some(digest),
            decision,
            node_revision: node.structural_revision,
        },
    );
    Ok(next_rev)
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
    decide_rev(
        tx,
        decider,
        node_id,
        revision,
        Some(content_digest),
        Some(reviewed_node_revision),
        DesignDecision::Approved,
    )
    .map(|_| ())
}

/// Owner **Revise**: the latest revision is rejected; its feedback is never stored.
pub fn revise_design(
    tx: &mut Tx,
    decider: &Actor,
    node_id: &str,
    revision: u64,
) -> Result<(), Rejection> {
    decide_rev(
        tx,
        decider,
        node_id,
        revision,
        None,
        None,
        DesignDecision::Revise,
    )
    .map(|_| ())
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

fn parent_authorized_for_node(
    state: &DaemonState,
    parent_id: &str,
    mission_id: &str,
    node: &v1::PlanNode,
) -> bool {
    node.owner == parent_id
        || crate::authz::coordinator_scopes_node(state, parent_id, mission_id, &node.id)
}

/// `DesignGate` admission check for MCP `Implement` spawns (F316.2).
/// Every requested UI path must be strictly covered (exact file or `/`-marked subtree) by an authorized node whose gate is open.
pub(crate) fn check_design_gate_for_implement(
    tx: &Tx,
    mission_id: &str,
    request: &v1::SpawnRequest,
) -> Result<(), Rejection> {
    let owned_scopes: Vec<String> = request
        .owned_files
        .iter()
        .map(|path| crate::plan_engine::canonical_scope(path).ok_or_else(invalid))
        .collect::<Result<_, _>>()?;
    let ui_scopes: Vec<&str> = owned_scopes
        .iter()
        .map(String::as_str)
        .filter(|scope| is_ui_scope(scope))
        .collect();
    let target_node = crate::mission::target(&request.meta)
        .ok()
        .and_then(|t| t.node_id.as_deref())
        .filter(|id| !id.is_empty());
    let lane_node = (!request.lane_id.is_empty()).then_some(request.lane_id.as_str());
    let explicit_node = match (target_node, lane_node) {
        (Some(a), Some(b)) if a != b => return Err(invalid()),
        (Some(id), _) | (_, Some(id)) => Some(id),
        (None, None) => None,
    };
    if let Some(node_id) = explicit_node {
        let (node, meta) = node_meta(tx, node_id)?;
        if meta.mission_id != mission_id || meta.done {
            return Err(not_found());
        }
        if !parent_authorized_for_node(tx.state(), &request.parent_id, mission_id, &node) {
            return Err(issue(IssueCode::PermissionDenied));
        }
        for ui_scope in &ui_scopes {
            if !node_covers_scope(tx.state(), &node.id, ui_scope) {
                return Err(gate_blocked(
                    tx.make_ref("design_gate", &node.id, node.revision),
                    1,
                ));
            }
        }
        return check_design_gate(tx, &node, &owned_scopes);
    }

    if !ui_scopes.is_empty() {
        for ui_scope in &ui_scopes {
            let covering: Vec<&v1::PlanNode> = tx
                .rows::<v1::PlanNode>()
                .values()
                .filter(|node| {
                    tx.internal_ref()
                        .nodes
                        .get(&node.id)
                        .is_some_and(|meta| meta.mission_id == mission_id && !meta.done)
                        && parent_authorized_for_node(
                            tx.state(),
                            &request.parent_id,
                            mission_id,
                            node,
                        )
                        && node_covers_scope(tx.state(), &node.id, ui_scope)
                })
                .collect();
            if covering.is_empty() {
                return Err(gate_blocked(tx.make_ref("design_gate", mission_id, 0), 1));
            }
            for node in covering {
                check_design_gate(tx, node, &owned_scopes)?;
            }
        }
        return Ok(());
    }

    let mut matched_ids: BTreeSet<String> = BTreeSet::new();
    for lock in tx.rows::<v1::FileLock>().values() {
        if tx
            .internal_ref()
            .nodes
            .get(&lock.holder_lane_id)
            .is_none_or(|meta| meta.mission_id != mission_id || meta.done)
        {
            continue;
        }
        if owned_scopes
            .iter()
            .any(|scope| scope_covers(&lock.canonical_path, scope))
        {
            matched_ids.insert(lock.holder_lane_id.clone());
        }
    }
    if !matched_ids.is_empty() {
        for node_id in &matched_ids {
            if let Some(node) = tx.get::<v1::PlanNode>(node_id) {
                check_design_gate(tx, node, &owned_scopes)?;
            }
        }
    } else {
        for node in tx.rows::<v1::PlanNode>().values().filter(|node| {
            node.owner == request.parent_id
                && tx
                    .internal_ref()
                    .nodes
                    .get(&node.id)
                    .is_some_and(|meta| meta.mission_id == mission_id && !meta.done)
        }) {
            check_design_gate(tx, node, &owned_scopes)?;
        }
    }
    Ok(())
}

fn command_node_and_mission(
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

pub(crate) struct AdmittedAdopt {
    actor: Actor,
    evidence: Option<Result<crate::plan_engine::AdoptEvidence, Rejection>>,
    fence: Option<std::sync::Arc<crate::plan_engine::AdoptWorkspaceFenceGuard>>,
}

impl AdmittedAdopt {
    pub(crate) fn commit_fence(&self) -> Option<std::sync::Arc<dyn Send + Sync>> {
        self.fence
            .as_ref()
            .map(|fence| std::sync::Arc::clone(fence) as std::sync::Arc<dyn Send + Sync>)
    }
}

pub(crate) async fn admit_adopt_agent(
    daemon: &crate::daemon::AkortDaemon,
    actor: &crate::daemon::Actor,
    request: &v1::AdoptAgentRequest,
) -> AdmittedAdopt {
    let node_id = match crate::plan_engine::node_target(&request.meta) {
        Ok(id) => id,
        Err(rejection) => {
            return AdmittedAdopt {
                actor: actor.clone(),
                evidence: Some(Err(rejection)),
                fence: None,
            };
        }
    };
    let target_mission = crate::mission::target(&request.meta)
        .ok()
        .and_then(|t| t.mission_id.clone())
        .filter(|id| !id.is_empty());
    let precheck = daemon.read(|state| {
        let Some(meta) = state.internal.nodes.get(&node_id) else {
            return Err(not_found());
        };
        if target_mission
            .as_deref()
            .is_some_and(|mission| mission != meta.mission_id)
        {
            return Err(not_found());
        }
        Ok(meta.mission_id.clone())
    });
    let mission_id = match precheck {
        Ok(id) => id,
        Err(rejection) => {
            return AdmittedAdopt {
                actor: actor.clone(),
                evidence: Some(Err(rejection)),
                fence: None,
            };
        }
    };
    let node_for_sql = node_id.clone();
    let recorded_stamp = daemon
        .query_ledger(move |sql| Ok(crate::plan_engine::read_adoption_stamp(sql, &node_for_sql)))
        .await
        .ok()
        .and_then(|res| res.ok())
        .flatten();
    let live_replay = daemon.read(|state| {
        crate::plan_engine::adoption_stamp_valid(
            state,
            &mission_id,
            &node_id,
            recorded_stamp.as_deref(),
        )
    });
    if live_replay {
        AdmittedAdopt {
            actor: actor.clone(),
            evidence: None,
            fence: None,
        }
    } else {
        match crate::plan_engine::collect_adopt_evidence(daemon, &request.agent_id, Some(&node_id))
            .await
        {
            Ok((ev, fence)) => {
                match crate::plan_engine::verify_adopt_evidence_off_lock(&ev, &fence).await {
                    Ok(()) => AdmittedAdopt {
                        actor: actor.clone(),
                        evidence: Some(Ok(ev)),
                        fence: Some(fence),
                    },
                    Err(rejection) => AdmittedAdopt {
                        actor: actor.clone(),
                        evidence: Some(Err(rejection)),
                        fence: None,
                    },
                }
            }
            Err(rejection) => AdmittedAdopt {
                actor: actor.clone(),
                evidence: Some(Err(rejection)),
                fence: None,
            },
        }
    }
}

pub(crate) fn adopt_agent_command(
    tx: &mut Tx,
    request: &v1::AdoptAgentRequest,
    admitted: AdmittedAdopt,
) -> Decision {
    let (node_id, meta) = command_node_and_mission(tx, &request.meta)?;
    let adopt_req = crate::plan_engine::AdoptRequest {
        agent_id: &request.agent_id,
        node_id: &node_id,
        mission_id: &meta.mission_id,
    };
    if let Some(adoption) = crate::plan_engine::replay_adoption(tx, &admitted.actor, &adopt_req)? {
        let rev = tx
            .get::<v1::PlanNode>(&adoption.node_id)
            .map_or(0, |n| n.revision);
        return Ok(Accepted::completed(
            rev,
            Some(tx.make_ref("plan_adoptions", &adoption.node_id, rev)),
        ));
    }
    let current_rev = tx.get::<v1::PlanNode>(&node_id).map_or(0, |n| n.revision);
    let evidence = admitted
        .evidence
        .ok_or_else(|| revision_conflict(current_rev))??;
    let fence = admitted
        .fence
        .as_ref()
        .ok_or_else(|| revision_conflict(current_rev))?;
    let adoption = crate::plan_engine::adopt_agent_fenced(
        tx,
        &admitted.actor,
        &adopt_req,
        &evidence,
        Some(fence.as_ref()),
    )?;
    let rev = tx
        .get::<v1::PlanNode>(&adoption.node_id)
        .map_or(0, |n| n.revision);
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("plan_adoptions", &adoption.node_id, rev)),
    ))
}

enum VerifiedDesign {
    External,
    Local {
        project_id: String,
        root: PathBuf,
        workspace_id: Option<String>,
        from_repo_binding: bool,
    },
}

pub(crate) struct AdmittedDesignAttachment {
    result: Result<VerifiedDesign, Rejection>,
}

pub(crate) async fn admit_attach_design(
    daemon: &crate::daemon::AkortDaemon,
    _actor: &crate::daemon::Actor,
    request: &v1::AttachDesignRequest,
) -> AdmittedDesignAttachment {
    let node_id = match crate::plan_engine::node_target(&request.meta) {
        Ok(id) => id,
        Err(rejection) => {
            return AdmittedDesignAttachment {
                result: Err(rejection),
            };
        }
    };
    let target_mission = crate::mission::target(&request.meta)
        .ok()
        .and_then(|t| t.mission_id.clone())
        .filter(|id| !id.is_empty());
    let lookup = daemon.read(|state| {
        let Some(meta) = state.internal.nodes.get(&node_id) else {
            return Err(not_found());
        };
        if target_mission
            .as_deref()
            .is_some_and(|mission| mission != meta.mission_id)
        {
            return Err(not_found());
        }
        let project_id = state
            .get::<v1::Mission>(&meta.mission_id)
            .map(|m| m.project_id.clone())
            .filter(|id| !id.is_empty());
        let workspace_id = project_id
            .as_deref()
            .and_then(|pid| state.get::<v1::Project>(pid))
            .and_then(|p| p.workspace_ref.as_ref())
            .map(|ws| ws.id.clone())
            .filter(|id| !id.trim().is_empty());
        Ok((project_id, workspace_id))
    });
    let (project_id, workspace_id) = match lookup {
        Ok(found) => found,
        Err(rejection) => {
            return AdmittedDesignAttachment {
                result: Err(rejection),
            };
        }
    };
    let Some(source) = &request.source else {
        return AdmittedDesignAttachment {
            result: Err(invalid()),
        };
    };
    match source {
        v1::attach_design_request::Source::ExternalRef(_) => AdmittedDesignAttachment {
            result: Ok(VerifiedDesign::External),
        },
        v1::attach_design_request::Source::Path(rel_path) => {
            let Some(project_id) = project_id else {
                return AdmittedDesignAttachment {
                    result: Err(unsupported()),
                };
            };
            let pid_for_sql = project_id.clone();
            let bound = daemon
                .query_ledger(move |sql| Ok(crate::docs::bound_root(sql, &pid_for_sql)?))
                .await
                .ok()
                .flatten();
            let (root, from_repo_binding) = match bound {
                Some(path) => (Some(path), true),
                None => (
                    workspace_id.as_deref().and_then(|ws_id| {
                        daemon
                            .workspaces()
                            .and_then(|workspaces| workspaces.resolve(ws_id).ok())
                    }),
                    false,
                ),
            };
            let Some(root) = root else {
                return AdmittedDesignAttachment {
                    result: Err(unsupported()),
                };
            };
            let rel_path = rel_path.clone();
            let expected_digest = request.content_digest.clone();
            let root_for_read = root.clone();
            let state_dir = daemon.state_dir().to_path_buf();
            let verified = tokio::task::spawn_blocking(move || {
                let bytes = read_artifact(&root_for_read, &rel_path).map_err(|err| match err {
                    ArtifactPathError::NotFound => not_found(),
                    _ => invalid(),
                })?;
                parse_design(&bytes).map_err(|_| invalid())?;
                if artifact_sha256(&bytes) != expected_digest {
                    return Err(revision_conflict(0));
                }
                crate::artifacts::store_artifact_blob(&state_dir, &bytes)
                    .map_err(|_| unsupported())?;
                Ok(VerifiedDesign::Local {
                    project_id,
                    root: root_for_read,
                    workspace_id,
                    from_repo_binding,
                })
            })
            .await
            .map_err(|_| unsupported())
            .and_then(|inner| inner);
            AdmittedDesignAttachment { result: verified }
        }
    }
}

pub(crate) fn attach_design_command(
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

/// Backs the returned `design_artifacts` ref with an `Artifact` row over the blob admission snapshotted.
fn register_design_snapshot(
    tx: &mut Tx,
    mission_id: &str,
    node_id: &str,
    rev: u64,
    digest: &str,
    size_bytes: u64,
) {
    let artifact_id = format!("{node_id}@{rev}");
    tx.put(v1::Artifact {
        r#ref: Some(tx.make_ref("artifacts", &artifact_id, rev)),
        source_revision: format!("design:{artifact_id}"),
        digest: format!("sha256:{digest}"),
        media_type: DESIGN_MEDIA_TYPE.to_owned(),
        size_bytes,
        author_id: design_snapshot_author(mission_id),
    });
}

/// `mission:` resolves unambiguously in authz; a bare node id could collide with an agent id, `owner` or `host`.
fn design_snapshot_author(mission_id: &str) -> String {
    format!("mission:{mission_id}")
}

/// Re-registers `source_rev`'s snapshot under `next_rev`; attachments that predate snapshots have no row to carry.
fn carry_design_snapshot(
    tx: &mut Tx,
    mission_id: &str,
    node_id: &str,
    source_rev: u64,
    next_rev: u64,
    digest: &str,
) -> Result<(), Rejection> {
    let Some(source) = tx
        .get::<v1::Artifact>(&format!("{node_id}@{source_rev}"))
        .map(|artifact| {
            (
                artifact.digest.clone(),
                artifact.size_bytes,
                artifact.author_id.clone(),
            )
        })
    else {
        return Ok(());
    };
    if source.0 != format!("sha256:{digest}") || source.2 != design_snapshot_author(mission_id) {
        return Err(revision_conflict(source_rev));
    }
    register_design_snapshot(tx, mission_id, node_id, next_rev, digest, source.1);
    Ok(())
}

const DESIGN_MEDIA_TYPE: &str = "application/vnd.akort.design+json";

pub(crate) fn approve_design_command(tx: &mut Tx, request: &v1::ApproveDesignRequest) -> Decision {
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

pub(crate) fn revise_design_command(tx: &mut Tx, request: &v1::ReviseDesignRequest) -> Decision {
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

pub(crate) fn waive_design_gate_command(
    tx: &mut Tx,
    request: &v1::WaiveDesignGateRequest,
) -> Decision {
    let (node_id, _) = command_node_and_mission(tx, &request.meta)?;
    let decider = owner_actor_from_tx(tx)?;
    let reviewed = crate::mission::meta(&request.meta)?.expected_revision;
    let rev = waive_design_gate(tx, &decider, &node_id, reviewed, &request.reason)?;
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("design_gate", &node_id, rev)),
    ))
}

/// Resolves one canonical `DesignGate` target (`entity_id` / `node_id` + mission constraint) before read authorization.
pub fn canonical_design_gate_target(target: &v1::Target) -> Result<v1::Target, DaemonError> {
    let node_id_field = target.node_id.as_deref().filter(|id| !id.is_empty());
    let entity_id_field = target.entity_id.as_deref().filter(|id| !id.is_empty());
    let node_id = match (node_id_field, entity_id_field) {
        (Some(a), Some(b)) if a != b => {
            return Err(DaemonError::Invalid(
                "target.node_id and target.entity_id disagree".into(),
            ));
        }
        (Some(id), _) | (_, Some(id)) => id,
        (None, None) => {
            return Err(DaemonError::Invalid("target.node_id is required".into()));
        }
    };
    let mut canonical = target.clone();
    canonical.node_id = Some(node_id.to_owned());
    canonical.entity_id = Some(node_id.to_owned());
    Ok(canonical)
}

/// Builds the node-level `ReadScope::Plan` from one canonical `DesignGate` target so `node_id`-only reads never skip mission authz.
pub fn design_gate_read_scope(target: &v1::Target) -> Result<ReadScope, DaemonError> {
    let canonical = canonical_design_gate_target(target)?;
    Ok(ReadScope::Plan {
        mission_id: canonical.mission_id,
        node_id: canonical.entity_id,
    })
}

fn gate_revision_artifact(
    env: &str,
    plan_id: &str,
    node_id: &str,
    revision: u64,
) -> v1::DesignArtifact {
    v1::DesignArtifact {
        r#ref: Some(v1::Ref {
            kind: "design_gate".into(),
            id: format!("{node_id}@{revision}"),
            revision,
            environment_id: env.to_owned(),
        }),
        plan_id: plan_id.to_owned(),
        node_id: node_id.to_owned(),
        source: None,
        content_digest: String::new(),
        revision,
    }
}

pub fn get_design_gate(
    state: &DaemonState,
    sql: &rusqlite::Connection,
    target: &v1::Target,
) -> Result<v1::DesignGate, DaemonError> {
    // Require `entity_id` (matching `daemon.rs`'s `ReadScope::Plan { node_id: target.entity_id }`) so a
    // `node_id`-only read can never bypass node-level mission authorization before `canonical_design_gate_target` is wired.
    let entity_id_field = target.entity_id.as_deref().filter(|id| !id.is_empty());
    let node_id_field = target.node_id.as_deref().filter(|id| !id.is_empty());
    let node_id = match (entity_id_field, node_id_field) {
        (Some(e), Some(n)) if e != n => {
            return Err(DaemonError::Invalid(
                "target.node_id and target.entity_id disagree".into(),
            ));
        }
        (Some(e), _) => e,
        (None, _) => {
            return Err(DaemonError::Invalid(
                "target.entity_id is required for DesignGate reads".into(),
            ));
        }
    };
    let node = state
        .get::<v1::PlanNode>(node_id)
        .ok_or_else(|| DaemonError::Rejected(not_found()))?;
    let meta = state
        .internal
        .nodes
        .get(node_id)
        .ok_or_else(|| DaemonError::Rejected(not_found()))?;
    if target
        .mission_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .is_some_and(|mission| mission != meta.mission_id)
    {
        return Err(DaemonError::Rejected(not_found()));
    }
    let resolved_target = v1::Target {
        environment_id: target.environment_id.clone(),
        mission_id: Some(meta.mission_id.clone()),
        node_id: Some(node_id.to_owned()),
        entity_id: Some(node_id.to_owned()),
        ..target.clone()
    };
    type GateRow = (
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
    );
    let row: Option<GateRow> = sql
        .query_row(
            "SELECT revision, artifact_kind, artifact_ref, content_digest, gate_state,
                    approver, decided_at_ms, waiver_reason
             FROM design_approvals
             WHERE plan_id = ?1 AND node_id = ?2
             ORDER BY revision DESC LIMIT 1",
            params![meta.mission_id, node_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )
        .optional()?;
    let revocation = read_waiver_revocation(sql, &meta.mission_id, node_id)?;
    let sql_rev = row
        .as_ref()
        .map(|(rev, ..)| u64::try_from(*rev))
        .transpose()
        .map_err(|_| DaemonError::Invalid("corrupt design_approvals revision".into()))?
        .unwrap_or(0);
    if let Some(revocation) = revocation
        && revocation.revision > sql_rev
    {
        let decided_at =
            chrono::DateTime::from_timestamp_millis(revocation.decided_at_ms).map(crate::clock::ts);
        return Ok(v1::DesignGate {
            target: Some(resolved_target),
            state: Some(v1::DesignGateState::Revise as i32),
            artifact: Some(gate_revision_artifact(
                &target.environment_id,
                &meta.mission_id,
                node_id,
                revocation.revision,
            )),
            decided_by: Some(revocation.approver),
            reason: None,
            decided_at,
        });
    }
    let Some((
        _revision_raw,
        artifact_kind,
        artifact_ref,
        content_digest,
        gate_state_str,
        approver,
        decided_at_ms,
        waiver_reason,
    )) = row
    else {
        return Ok(v1::DesignGate {
            target: Some(resolved_target),
            state: Some(v1::DesignGateState::Pending as i32),
            artifact: None,
            decided_by: None,
            reason: None,
            decided_at: None,
        });
    };
    let revision = sql_rev;
    let artifact = match (
        artifact_kind.as_deref(),
        artifact_ref.as_deref(),
        content_digest.as_deref(),
    ) {
        (Some("akort_design"), Some(path), Some(digest)) => Some(v1::DesignArtifact {
            r#ref: Some(v1::Ref {
                kind: "design_artifacts".into(),
                id: format!("{node_id}@{revision}"),
                revision,
                environment_id: target.environment_id.clone(),
            }),
            plan_id: meta.mission_id.clone(),
            node_id: node_id.to_owned(),
            source: Some(v1::design_artifact::Source::Path(path.to_owned())),
            content_digest: digest.to_owned(),
            revision,
        }),
        (Some("external_fig"), Some(external), Some(digest)) => Some(v1::DesignArtifact {
            r#ref: Some(v1::Ref {
                kind: "design_artifacts".into(),
                id: format!("{node_id}@{revision}"),
                revision,
                environment_id: target.environment_id.clone(),
            }),
            plan_id: meta.mission_id.clone(),
            node_id: node_id.to_owned(),
            source: Some(v1::design_artifact::Source::ExternalRef(
                external.to_owned(),
            )),
            content_digest: digest.to_owned(),
            revision,
        }),
        (None, None, None) => Some(gate_revision_artifact(
            &target.environment_id,
            &meta.mission_id,
            node_id,
            revision,
        )),
        _ => {
            return Err(DaemonError::Invalid(
                "corrupt design_approvals artifact columns".into(),
            ));
        }
    };
    let decision = match gate_state_str.as_str() {
        "pending" => DesignDecision::Pending,
        "approved" => DesignDecision::Approved,
        "revise" => DesignDecision::Revise,
        "waived" => DesignDecision::Waived,
        _ => {
            return Err(DaemonError::Invalid(
                "unknown design_approvals gate_state".into(),
            ));
        }
    };
    let native_ok = verify_native_attachment_digest(
        state,
        sql,
        &NativeAttachment {
            plan_id: &meta.mission_id,
            node_id,
            revision,
            artifact_kind: artifact_kind.as_deref(),
            artifact_ref: artifact_ref.as_deref(),
            expected_digest: content_digest.as_deref(),
        },
    )?;
    let stale_open = matches!(decision, DesignDecision::Approved | DesignDecision::Waived)
        && (!native_ok
            || !bound(state, node_id).is_some_and(|binding| {
                binding.revision == revision
                    && binding.decision == decision
                    && binding.content_digest == content_digest
                    && binding.node_revision == node.structural_revision
            }));
    if stale_open {
        return Ok(v1::DesignGate {
            target: Some(resolved_target),
            state: Some(v1::DesignGateState::Pending as i32),
            artifact,
            decided_by: None,
            reason: None,
            decided_at: None,
        });
    }
    let proto_state = match decision {
        DesignDecision::Pending => v1::DesignGateState::Pending,
        DesignDecision::Approved => v1::DesignGateState::Approved,
        DesignDecision::Revise => v1::DesignGateState::Revise,
        DesignDecision::Waived => v1::DesignGateState::Waived,
    };
    let decided_at = decided_at_ms
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(crate::clock::ts);
    Ok(v1::DesignGate {
        target: Some(resolved_target),
        state: Some(proto_state as i32),
        artifact,
        decided_by: approver,
        reason: waiver_reason,
        decided_at,
    })
}

/// Cleans up auxiliary `meta` keys for compacted nodes using exact revision keys (never wildcard `LIKE`).
pub(crate) fn cleanup_compacted_node_meta(
    tx: &mut Tx,
    plan_id: &str,
    node_id: &str,
) -> Result<(), Rejection> {
    let revisions: Vec<u64> = {
        let mut stmt = tx
            .sql
            .prepare("SELECT revision FROM design_approvals WHERE plan_id = ?1 AND node_id = ?2")
            .map_err(sql_failed)?;
        let rows = stmt
            .query_map(params![plan_id, node_id], |row| row.get::<_, i64>(0))
            .map_err(sql_failed)?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(rev) = u64::try_from(row.map_err(sql_failed)?) {
                out.push(rev);
            }
        }
        out
    };
    tx.sql
        .execute(
            "DELETE FROM meta WHERE key = ?1",
            params![revocation_key(plan_id, node_id)],
        )
        .map_err(sql_failed)?;
    for rev in revisions {
        tx.sql
            .execute(
                "DELETE FROM meta WHERE key = ?1",
                params![native_root_key(plan_id, node_id, rev)],
            )
            .map_err(sql_failed)?;
    }
    Ok(())
}
