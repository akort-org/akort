// SPDX-License-Identifier: AGPL-3.0-only
//! Owner decisions on a design revision: approve, revise and waive.

use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};
use sha2::Digest;

use super::native::{
    NativeAttachment, Runner, check_native_source, read_native_binding, write_native_binding,
};
use super::pass::WitnessPass;
use super::revocation::{WaiverRevocation, revocation_key};
use super::snapshot::carry_design_snapshot;
use super::{bind, bound, gate_state, next_revision, node_meta, sql_failed, sql_revision};
use crate::authz::ActorKind;
use crate::error::{Rejection, invalid, issue, not_found, revision_conflict, unsupported};
use crate::state::{DesignBinding, DesignDecision};
use crate::storage::Tx;

const MAX_WAIVER_REASON_BYTES: usize = 1024;

fn require_owner(decider: &Actor) -> Result<(), Rejection> {
    if decider.kind == ActorKind::Owner {
        Ok(())
    } else {
        Err(issue(IssueCode::PermissionDenied))
    }
}

/// The node's structural revision as the owner reviewed it; a decision on any other revision conflicts.
fn require_reviewed_revision(node: &v1::PlanNode, reviewed: u64) -> Result<(), Rejection> {
    if node.structural_revision == reviewed {
        Ok(())
    } else {
        Err(revision_conflict(node.structural_revision))
    }
}

pub(super) fn decide_rev(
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
            let is_unchanged = match row {
                Some((kind, reference, digest)) => check_native_source(
                    tx,
                    &NativeAttachment {
                        plan_id: &meta.mission_id,
                        node_id,
                        runner: Runner::of_node(&node, &meta.mission_id),
                        revision,
                        artifact_kind: kind.as_deref(),
                        artifact_ref: reference.as_deref(),
                        expected_digest: digest.as_deref(),
                    },
                    &mut WitnessPass::default(),
                )?
                .opens_gate(node_id),
                None => false,
            };
            if !is_unchanged {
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
        && !check_native_source(
            tx,
            &NativeAttachment {
                plan_id: &meta.mission_id,
                node_id,
                runner: Runner::of_node(&node, &meta.mission_id),
                revision: source_rev_u64,
                artifact_kind: Some(&kind),
                artifact_ref: Some(&reference),
                expected_digest: Some(&digest),
            },
            &mut WitnessPass::default(),
        )?
        .opens_gate(node_id)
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
