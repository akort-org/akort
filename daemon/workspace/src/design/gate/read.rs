// SPDX-License-Identifier: AGPL-3.0-only
//! `DesignGate` reads and their target resolution.

use akort_proto::v1;
use rusqlite::{OptionalExtension, params};

use super::bound;
use super::native::{NativeAttachment, NativeBindingMeta, Runner, SourceClaim, source_claim};
use super::pass::WitnessPass;
use super::revocation::read_waiver_revocation;
use crate::authz::ReadScope;
use crate::error::{DaemonError, not_found};
use crate::state::{DaemonState, DesignDecision};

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

/// A gate as the ledger has it; an open one still depends on the design files.
#[must_use]
pub struct UncheckedDesignGate {
    gate: v1::DesignGate,
    source: Option<NativeBindingMeta>,
}

impl UncheckedDesignGate {
    fn settled(gate: v1::DesignGate) -> Self {
        Self { gate, source: None }
    }

    /// Hashes the design files, so call it on a blocking thread and without a lock on the projection.
    pub fn verify(self) -> v1::DesignGate {
        let Some(source) = self.source else {
            return self.gate;
        };
        let target = self.gate.target.as_ref();
        let node_id = target.map_or("", |target| target.node_id());
        let check = WitnessPass::default().check(&source.root, &source.witness);
        if check.opens_gate(node_id) {
            self.gate
        } else {
            pending_gate(self.gate.target, self.gate.artifact)
        }
    }
}

fn pending_gate(
    target: Option<v1::Target>,
    artifact: Option<v1::DesignArtifact>,
) -> v1::DesignGate {
    v1::DesignGate {
        target,
        state: Some(v1::DesignGateState::Pending as i32),
        artifact,
        decided_by: None,
        reason: None,
        decided_at: None,
    }
}

/// Reads the ledger only; [`UncheckedDesignGate::verify`] looks at the design files.
pub fn get_design_gate(
    state: &DaemonState,
    sql: &rusqlite::Connection,
    target: &v1::Target,
) -> Result<UncheckedDesignGate, DaemonError> {
    // `read_design_gate` passes a canonical target; a direct caller must name the authorized `entity_id` too.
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
        return Ok(UncheckedDesignGate::settled(v1::DesignGate {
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
        }));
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
        return Ok(UncheckedDesignGate::settled(pending_gate(
            Some(resolved_target),
            None,
        )));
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
    let mut source = None;
    if matches!(decision, DesignDecision::Approved | DesignDecision::Waived) {
        let is_mirrored = bound(state, node_id).is_some_and(|binding| {
            binding.revision == revision
                && binding.decision == decision
                && binding.content_digest == content_digest
                && binding.node_revision == node.structural_revision
        });
        let claim = if is_mirrored {
            source_claim(
                state,
                sql,
                &NativeAttachment {
                    plan_id: &meta.mission_id,
                    node_id,
                    runner: Runner::of_node(node, &meta.mission_id),
                    revision,
                    artifact_kind: artifact_kind.as_deref(),
                    artifact_ref: artifact_ref.as_deref(),
                    expected_digest: content_digest.as_deref(),
                },
            )?
        } else {
            SourceClaim::Broken
        };
        match claim {
            SourceClaim::NoFiles => {}
            SourceClaim::Unchecked(binding) => source = Some(binding),
            SourceClaim::Broken => {
                return Ok(UncheckedDesignGate::settled(pending_gate(
                    Some(resolved_target),
                    artifact,
                )));
            }
        }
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
    Ok(UncheckedDesignGate {
        gate: v1::DesignGate {
            target: Some(resolved_target),
            state: Some(proto_state as i32),
            artifact,
            decided_by: approver,
            reason: waiver_reason,
            decided_at,
        },
        source,
    })
}
