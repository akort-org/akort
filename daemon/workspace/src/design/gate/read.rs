// SPDX-License-Identifier: AGPL-3.0-only
//! `DesignGate` reads and their target resolution.

use akort_proto::v1;
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, params};

use super::check::{GateLedger, LedgerVerdict, design_verdict};
use super::native::NativeBindingMeta;
use super::pass::WitnessPass;
use super::revocation::{WaiverRevocation, read_waiver_revocation};
use crate::authz::ReadScope;
use crate::error::{DaemonError, not_found};
use crate::state::DaemonState;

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

/// The newest row of a step in `design_approvals`.
pub(super) struct ApprovalRow {
    pub(super) revision: u64,
    pub(super) artifact_kind: Option<String>,
    pub(super) artifact_ref: Option<String>,
    pub(super) content_digest: Option<String>,
    pub(super) gate_state: String,
    approver: Option<String>,
    decided_at_ms: Option<i64>,
    waiver_reason: Option<String>,
}

/// What the ledger holds on a step's design, in two point reads.
pub(super) struct GateRecord {
    pub(super) latest: Option<ApprovalRow>,
    pub(super) revocation: Option<WaiverRevocation>,
}

impl GateRecord {
    pub(super) fn read(
        sql: &Connection,
        mission_id: &str,
        node_id: &str,
    ) -> Result<Self, rusqlite::Error> {
        let latest = sql
            .prepare_cached(
                "SELECT revision, artifact_kind, artifact_ref, content_digest, gate_state,
                        approver, decided_at_ms, waiver_reason
                 FROM design_approvals
                 WHERE plan_id = ?1 AND node_id = ?2
                 ORDER BY revision DESC LIMIT 1",
            )?
            .query_row(params![mission_id, node_id], |row| {
                let revision: i64 = row.get(0)?;
                Ok(ApprovalRow {
                    revision: u64::try_from(revision).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(0, Type::Integer, Box::new(error))
                    })?,
                    artifact_kind: row.get(1)?,
                    artifact_ref: row.get(2)?,
                    content_digest: row.get(3)?,
                    gate_state: row.get(4)?,
                    approver: row.get(5)?,
                    decided_at_ms: row.get(6)?,
                    waiver_reason: row.get(7)?,
                })
            })
            .optional()?;
        let revocation = read_waiver_revocation(sql, mission_id, node_id)?;
        Ok(Self { latest, revocation })
    }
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
            without_opening(self.gate)
        }
    }
}

fn is_opening(gate: &v1::DesignGate) -> bool {
    matches!(
        gate.state(),
        v1::DesignGateState::Approved | v1::DesignGateState::Waived
    )
}

/// An approval or skip that no longer holds reads as pending; any other state stays.
pub(super) fn without_opening(gate: v1::DesignGate) -> v1::DesignGate {
    if is_opening(&gate) {
        pending_gate(gate.target, gate.artifact)
    } else {
        gate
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
    let record = GateRecord::read(sql, &meta.mission_id, node_id)?;
    let gate = recorded_gate(resolved_target, &meta.mission_id, node_id, &record)?;
    if !is_opening(&gate) {
        return Ok(UncheckedDesignGate::settled(gate));
    }
    let ledger = GateLedger {
        state,
        sql,
        record: Some(&record),
        folders: None,
    };
    Ok(match design_verdict(&ledger, node, None, true)? {
        LedgerVerdict::Open => UncheckedDesignGate::settled(gate),
        LedgerVerdict::Closed(_) => UncheckedDesignGate::settled(without_opening(gate)),
        LedgerVerdict::NeedsFiles(source) => UncheckedDesignGate {
            gate,
            source: Some(source),
        },
    })
}

/// The gate as `record` has it; whether an approval or skip still holds is for [`design_verdict`] to say.
pub(super) fn recorded_gate(
    target: v1::Target,
    mission_id: &str,
    node_id: &str,
    record: &GateRecord,
) -> Result<v1::DesignGate, DaemonError> {
    let environment_id = target.environment_id.clone();
    let decided_at = |at_ms| chrono::DateTime::from_timestamp_millis(at_ms).map(crate::clock::ts);
    let latest_revision = record.latest.as_ref().map_or(0, |latest| latest.revision);
    if let Some(revocation) = &record.revocation
        && revocation.revision > latest_revision
    {
        return Ok(v1::DesignGate {
            target: Some(target),
            state: Some(v1::DesignGateState::Revise as i32),
            artifact: Some(gate_revision_artifact(
                &environment_id,
                mission_id,
                node_id,
                revocation.revision,
            )),
            decided_by: Some(revocation.approver.clone()),
            reason: None,
            decided_at: decided_at(revocation.decided_at_ms),
        });
    }
    let Some(latest) = &record.latest else {
        return Ok(pending_gate(Some(target), None));
    };
    let source = match (
        latest.artifact_kind.as_deref(),
        latest.artifact_ref.clone(),
        &latest.content_digest,
    ) {
        (Some("akort_design"), Some(path), Some(digest)) => {
            Some((v1::design_artifact::Source::Path(path), digest))
        }
        (Some("external_fig"), Some(external), Some(digest)) => {
            Some((v1::design_artifact::Source::ExternalRef(external), digest))
        }
        (None, None, None) => None,
        _ => {
            return Err(DaemonError::Invalid(
                "corrupt design_approvals artifact columns".into(),
            ));
        }
    };
    let artifact = match source {
        Some((source, digest)) => v1::DesignArtifact {
            r#ref: Some(v1::Ref {
                kind: "design_artifacts".into(),
                id: format!("{node_id}@{}", latest.revision),
                revision: latest.revision,
                environment_id,
            }),
            plan_id: mission_id.to_owned(),
            node_id: node_id.to_owned(),
            source: Some(source),
            content_digest: digest.clone(),
            revision: latest.revision,
        },
        None => gate_revision_artifact(&environment_id, mission_id, node_id, latest.revision),
    };
    let state = match latest.gate_state.as_str() {
        "pending" => v1::DesignGateState::Pending,
        "approved" => v1::DesignGateState::Approved,
        "revise" => v1::DesignGateState::Revise,
        "waived" => v1::DesignGateState::Waived,
        _ => {
            return Err(DaemonError::Invalid(
                "unknown design_approvals gate_state".into(),
            ));
        }
    };
    Ok(v1::DesignGate {
        target: Some(target),
        state: Some(state as i32),
        artifact: Some(artifact),
        decided_by: latest.approver.clone(),
        reason: latest.waiver_reason.clone(),
        decided_at: latest.decided_at_ms.and_then(decided_at),
    })
}
