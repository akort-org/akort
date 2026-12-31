use std::collections::BTreeSet;

use akort_proto::v1;
use serde::Deserialize;
use serde_json::Value;

use super::JsonRef;
use crate::mcp::McpError;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageCheckInput {
    check_id: String,
    ordinal: u64,
    name: String,
    expected_kind: String,
    required: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StageManifestInput {
    stage_id: String,
    parent_stage_id: Option<String>,
    ordinal: u64,
    name: String,
    checks: Vec<StageCheckInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CompactSelectionInput {
    pub(super) node_id: String,
    pub(super) expected_revision: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BlockingFindingInput {
    pub(super) severity: String,
    pub(super) summary: String,
    pub(super) affected_node_id: String,
    pub(super) evidence_ref: Option<JsonRef>,
    pub(super) code_kind: Option<String>,
    pub(super) anchors: Option<Vec<String>>,
    pub(super) silent_false_pass: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FollowUpInput {
    pub(super) kind: String,
    pub(super) summary: String,
    pub(super) affected_node_id: String,
    pub(super) evidence_ref: Option<JsonRef>,
    pub(super) code_kind: Option<String>,
    pub(super) anchors: Option<Vec<String>>,
    pub(super) silent_false_pass: Option<bool>,
}

pub(super) fn parse_stage_manifest(raw: &Value) -> Result<Vec<v1::StageManifestEntry>, McpError> {
    let entries: Vec<StageManifestInput> = serde_json::from_value(raw.clone())
        .map_err(|err| McpError::InvalidArgument(format!("invalid stages manifest: {err}")))?;
    let mut seen_ids = BTreeSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for (idx, entry) in entries.into_iter().enumerate() {
        if entry.stage_id.is_empty() || entry.name.trim().is_empty() {
            return Err(McpError::InvalidArgument(
                "each stage requires non-empty stage_id and name".into(),
            ));
        }
        if !seen_ids.insert(entry.stage_id.clone()) {
            return Err(McpError::InvalidArgument(format!(
                "duplicate stage_id {:?}",
                entry.stage_id
            )));
        }
        if entry.ordinal != idx as u64 {
            return Err(McpError::InvalidArgument(
                "stage ordinals must be contiguous starting at 0".into(),
            ));
        }
        if entry.checks.is_empty() {
            return Err(McpError::InvalidArgument(format!(
                "stage {:?} requires at least one check",
                entry.stage_id
            )));
        }
        let mut checks = Vec::with_capacity(entry.checks.len());
        for check in entry.checks {
            if check.check_id.is_empty()
                || check.name.trim().is_empty()
                || check.expected_kind.trim().is_empty()
            {
                return Err(McpError::InvalidArgument(
                    "stage check requires check_id, name, and expected_kind".into(),
                ));
            }
            checks.push(v1::StageCheckSpec {
                check_id: check.check_id,
                ordinal: check.ordinal,
                name: check.name,
                expected_kind: check.expected_kind,
                required: check.required,
            });
        }
        out.push(v1::StageManifestEntry {
            stage_id: entry.stage_id,
            parent_stage_id: entry.parent_stage_id,
            ordinal: entry.ordinal,
            name: entry.name,
            checks,
        });
    }
    for entry in &out {
        if let Some(parent) = entry.parent_stage_id.as_deref()
            && !parent.is_empty()
            && !seen_ids.contains(parent)
        {
            return Err(McpError::InvalidArgument(format!(
                "stage {:?} references unknown parent_stage_id {:?}",
                entry.stage_id, parent
            )));
        }
    }
    Ok(out)
}
