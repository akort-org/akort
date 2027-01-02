//! Public types, serde codecs, canonical digest bytes, and rejection hints for `commit_dag`.

use std::borrow::Cow;
use std::collections::BTreeSet;

use akort_daemon_kernel::redact::redact_bearers;
use akort_proto::v1::{self, IssueCode, PlanNodeKind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::shape::{MAX_VALIDATE_PATH_BYTES, ShapeMetrics, truncate_utf8};
use crate::error::DaemonError;
use crate::mcp::catalog::{McpTool, NextStep};
use crate::state::CommitDagMetrics;

pub const COMMIT_DAG_METHOD: &str = "akort.v1.PlanService/CommitDag";
pub const MAX_COMMIT_DAG_RESPONSE_BYTES: usize = 30 * 1024;
pub const MAX_NODE_ID_BYTES: usize = MAX_VALIDATE_PATH_BYTES;
pub(super) const MAX_HINT_BYTES: usize = 280;
pub(super) const DEFAULT_REPO_ID: &str = "repo-1";

fn default_contract_version() -> u64 {
    1
}

mod plan_node_kind_serde {
    use akort_proto::v1::PlanNodeKind;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(k: &PlanNodeKind, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(match k {
            PlanNodeKind::Seam => "seam",
            PlanNodeKind::Lane => "lane",
            PlanNodeKind::Build => "build",
            PlanNodeKind::Review => "review",
            PlanNodeKind::Decision => "decision",
            PlanNodeKind::Hotfix => "hotfix",
        })
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PlanNodeKind, D::Error> {
        match String::deserialize(d)?.trim().to_ascii_lowercase().as_str() {
            "seam" | "plan_node_kind_seam" => Ok(PlanNodeKind::Seam),
            "lane" | "plan_node_kind_lane" => Ok(PlanNodeKind::Lane),
            "build" | "plan_node_kind_build" => Ok(PlanNodeKind::Build),
            "review" | "plan_node_kind_review" => Ok(PlanNodeKind::Review),
            "decision" | "plan_node_kind_decision" => Ok(PlanNodeKind::Decision),
            "hotfix" | "plan_node_kind_hotfix" => Ok(PlanNodeKind::Hotfix),
            other => Err(serde::de::Error::custom(format!(
                "unknown PlanNodeKind: {other}"
            ))),
        }
    }
}

mod issue_code_serde {
    use akort_proto::v1::IssueCode;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(c: &IssueCode, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(c.as_str_name())
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<IssueCode, D::Error> {
        let raw = String::deserialize(d)?;
        IssueCode::from_str_name(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown IssueCode: {raw}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDagNodeInput {
    pub id: String,
    pub title: String,
    #[serde(with = "plan_node_kind_serde")]
    pub kind: PlanNodeKind,
    #[serde(default)]
    pub spec: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub owned_files: Vec<String>,
    #[serde(default)]
    pub repo_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDagEdgeInput {
    pub prerequisite_id: String,
    pub dependent_id: String,
    #[serde(default)]
    pub required_output: String,
    /// Raw so an unknown value becomes a diagnostic; skipped when absent to keep request digests stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unlock_on: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDagContractInput {
    pub name: String,
    pub publisher_node_id: String,
    #[serde(default = "default_contract_version")]
    pub version: u64,
    #[serde(default)]
    pub signature_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDagInput {
    pub mission_id: String,
    #[serde(default)]
    pub repo_id: Option<String>,
    #[serde(default)]
    pub expected_revision: u64,
    #[serde(default)]
    pub client_request_id: String,
    #[serde(default)]
    pub nodes: Vec<CommitDagNodeInput>,
    #[serde(default)]
    pub edges: Vec<CommitDagEdgeInput>,
    #[serde(default)]
    pub contracts: Vec<CommitDagContractInput>,
    #[serde(default)]
    pub dry_run: bool,
    /// The owner's words that ask for these steps; skipped when absent to keep request digests stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitDagCommitted {
    pub client_request_id: String,
    pub mission_id: String,
    pub revision: u64,
    pub dry_run: bool,
    pub replayed: bool,
    pub metrics: CommitDagMetrics,
    pub ready_node_ids: Vec<String>,
    pub committed_node_ids: Vec<String>,
    pub edge_count: usize,
    pub contract_count: usize,
    /// Why the quote does not count, so these steps are not marked as asked by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_refused: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommitDagRejected {
    pub client_request_id: String,
    pub mission_id: String,
    pub dry_run: bool,
    #[serde(with = "issue_code_serde")]
    pub code: IssueCode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_revision: Option<u64>,
    pub detail: String,
    pub diagnostics: Vec<Value>,
    pub diagnostics_total: usize,
    pub diagnostics_truncated: bool,
    pub metrics: CommitDagMetrics,
    pub next_step: NextStep,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CommitDagOutcome {
    Accepted(CommitDagCommitted),
    Rejected(CommitDagRejected),
}

impl From<ShapeMetrics> for CommitDagMetrics {
    fn from(m: ShapeMetrics) -> Self {
        Self {
            node_count: m.node_count,
            edge_count: m.edge_count,
            critical_path: m.critical_path,
            widest_level: m.widest_level,
            max_ready_antichain: m.max_ready_antichain,
            ownership_entries: m.ownership_entries,
            ownership_bytes: m.ownership_bytes,
        }
    }
}

impl CommitDagCommitted {
    pub(super) fn from_validated(
        input: &CommitDagInput,
        revision: u64,
        dry_run: bool,
        metrics: CommitDagMetrics,
        ready: Vec<String>,
        committed: Vec<String>,
        quote_refused: Option<&str>,
    ) -> Self {
        Self {
            client_request_id: input.client_request_id.clone(),
            mission_id: input.mission_id.clone(),
            revision,
            dry_run,
            replayed: false,
            metrics,
            ready_node_ids: ready,
            committed_node_ids: committed,
            edge_count: input.edges.len(),
            contract_count: input.contracts.len(),
            quote_refused: quote_refused.map(str::to_owned),
        }
    }
}

impl CommitDagRejected {
    pub fn simple(
        input: &CommitDagInput,
        code: IssueCode,
        current_revision: Option<u64>,
        detail: impl Into<String>,
    ) -> Self {
        Self::with_diagnostics(
            input,
            code,
            current_revision,
            detail,
            Vec::new(),
            0,
            CommitDagMetrics::default(),
        )
    }

    pub(super) fn with_diagnostics(
        input: &CommitDagInput,
        code: IssueCode,
        current_revision: Option<u64>,
        detail: impl Into<String>,
        diagnostics: Vec<Value>,
        diagnostics_total: usize,
        metrics: CommitDagMetrics,
    ) -> Self {
        let next_step = build_next_step(&input.mission_id, code, &diagnostics, current_revision);
        let diagnostics_truncated = diagnostics.len() < diagnostics_total;
        Self {
            client_request_id: input.client_request_id.clone(),
            mission_id: input.mission_id.clone(),
            dry_run: input.dry_run,
            code,
            current_revision,
            detail: detail.into(),
            diagnostics,
            diagnostics_total,
            diagnostics_truncated,
            metrics,
            next_step,
        }
    }

    pub fn from_replayed_receipt(input: &CommitDagInput, receipt: &v1::Receipt) -> Self {
        let code = receipt
            .issue
            .as_ref()
            .and_then(|i| i.code)
            .and_then(|raw| IssueCode::try_from(raw).ok())
            .unwrap_or(IssueCode::InvalidArgument);
        let current_revision = receipt.issue.as_ref().and_then(|i| i.current_revision);
        let detail = match code {
            IssueCode::IdempotencyConflict => {
                "client_request_id already used with a different commit_dag payload".into()
            }
            IssueCode::RevisionConflict => {
                format!("plan_revision conflict (current {current_revision:?})")
            }
            other => format!("replayed rejected commit_dag ({})", other.as_str_name()),
        };
        Self::simple(input, code, current_revision, detail)
    }
}

/// Deterministic canonical request bytes for idempotent replay digesting in `CommandEnvelope`.
pub fn canonical_request_bytes(input: &CommitDagInput) -> Result<Vec<u8>, DaemonError> {
    #[derive(Serialize)]
    struct CanonicalRequest<'a> {
        mission_id: &'a str,
        repo_id: Option<&'a str>,
        expected_revision: u64,
        nodes: &'a [CommitDagNodeInput],
        edges: &'a [CommitDagEdgeInput],
        contracts: &'a [CommitDagContractInput],
        #[serde(skip_serializing_if = "Option::is_none")]
        quote: Option<Cow<'a, str>>,
    }
    Ok(serde_json::to_vec(&CanonicalRequest {
        mission_id: &input.mission_id,
        repo_id: input.repo_id.as_deref(),
        expected_revision: input.expected_revision,
        nodes: &input.nodes,
        edges: &input.edges,
        contracts: &input.contracts,
        quote: input.quote.as_deref().map(redact_bearers),
    })?)
}

fn build_next_step(
    mission_id: &str,
    code: IssueCode,
    diagnostics: &[Value],
    current_revision: Option<u64>,
) -> NextStep {
    let hint = if !diagnostics.is_empty() {
        let present: BTreeSet<&str> = diagnostics
            .iter()
            .filter_map(|d| d.get("code").and_then(Value::as_str))
            .collect();
        let clauses: &[(&str, &str)] = &[
            ("cycle", "Break the dependency cycle so the DAG is acyclic."),
            (
                "concurrent_file_overlap",
                "Separate overlapping owned_files between concurrent nodes or add a dependency edge.",
            ),
            ("hub_file_outside_seam", "Move hub files into a seam node."),
            (
                "broad_directory_grant",
                "Replace broad directory grants on lanes with narrow file paths.",
            ),
            (
                "lane_too_many_files",
                "Split lanes to own at most 8 files each.",
            ),
            (
                "lane_too_many_modules",
                "Keep each lane within at most 2 top-level modules.",
            ),
            (
                "edge_without_contract",
                "Publish a contract on the prerequisite and reference contract:<name>@>=<ver>.",
            ),
            (
                "path_exceeds_bound",
                "Shorten owned_files paths to <= 120 bytes.",
            ),
            (
                "contract_requirement_exceeds_bound",
                "Shorten required_output strings to <= 120 bytes.",
            ),
            (
                "invalid_unlock_on",
                "Set unlock_on to verified or code_ready, or omit it.",
            ),
            (
                "unlock_on_launched_dependent",
                "Omit unlock_on for dependents that are already running or done.",
            ),
        ];
        let parts: Vec<&str> = clauses
            .iter()
            .filter(|(k, _)| present.contains(*k))
            .map(|(_, v)| *v)
            .collect();
        let joined = if parts.is_empty() {
            "Fix the reported DAG diagnostics and retry commit_dag.".to_owned()
        } else {
            format!("{} Retry commit_dag.", parts.join(" "))
        };
        truncate_utf8(&joined, MAX_HINT_BYTES).to_owned()
    } else {
        let raw = match code {
            IssueCode::RevisionConflict => current_revision.map_or_else(
                || "Resolve the node/contract revision conflict and retry commit_dag.".into(),
                |rev| format!("Re-read the plan and retry commit_dag with expected_revision={rev}."),
            ),
            IssueCode::IdempotencyConflict => "Use a fresh client_request_id for modified payloads or resend the exact original.".into(),
            IssueCode::PermissionDenied => "Commit plan DAGs as owner, device, or a mission-scoped root/sub_coordinator/lead with plan_edit.".into(),
            IssueCode::NotFound => "Verify mission_id exists before calling commit_dag.".into(),
            IssueCode::GateBlocked => "Unarchive the mission or resolve blocking gates before retrying commit_dag.".into(),
            _ => "Fix the invalid commit_dag payload and retry.".into(),
        };
        truncate_utf8(&raw, MAX_HINT_BYTES).to_owned()
    };
    NextStep {
        hint,
        recommended_tool: Some(McpTool::PlanManage.name().to_owned()),
        recommended_args: Some(json!({
            "action": "commit_dag",
            "mission_id": truncate_utf8(mission_id, MAX_VALIDATE_PATH_BYTES),
        })),
    }
}
