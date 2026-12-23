use std::collections::HashSet;

use crate::v1;

use super::model::ImportSourceKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportItemGroup {
    Projects,
    Threads,
    McpServers,
    Settings,
    Other,
}

impl ImportItemGroup {
    pub const ORDER: [Self; 5] = [
        Self::Projects,
        Self::Threads,
        Self::McpServers,
        Self::Settings,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Projects => "Projects",
            Self::Threads => "Threads",
            Self::McpServers => "MCP Servers",
            Self::Settings => "Settings",
            Self::Other => "Other / Files",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Projects => "projects",
            Self::Threads => "threads",
            Self::McpServers => "mcp-servers",
            Self::Settings => "settings",
            Self::Other => "other",
        }
    }
}

pub fn classify_import_item_group(item: &v1::ImportItem) -> ImportItemGroup {
    match item.item_kind.as_deref() {
        Some("project") => ImportItemGroup::Projects,
        Some("thread") => ImportItemGroup::Threads,
        Some("mcp_server" | "mcp") => ImportItemGroup::McpServers,
        Some("setting" | "settings" | "preference" | "preferences") => ImportItemGroup::Settings,
        Some(_) => ImportItemGroup::Other,
        None if is_mcp_definition_item(item) => ImportItemGroup::McpServers,
        None if item.source_path.starts_with("preferences:")
            || item.source_path.starts_with("preference:")
            || item.source_path.contains("#setting:") =>
        {
            ImportItemGroup::Settings
        }
        None => ImportItemGroup::Other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportCapReason {
    OverLimit,
    PreviewBytesLimit,
    TurnLimit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedCapSummary {
    pub reason: ImportCapReason,
    pub excess: usize,
    pub label: String,
}

const SKIPPED_MARKER: &str = "#skipped:";
const MCP_MARKER: &str = "#mcp:";

pub fn parse_skipped_cap_summary(source_path: &str) -> Option<SkippedCapSummary> {
    let (_, suffix) = source_path.rsplit_once(SKIPPED_MARKER)?;
    let (reason, excess) = suffix.split_once(':')?;
    let excess: usize = excess.parse().ok().filter(|n| *n > 0)?;
    let (reason, label) = match reason {
        "over_limit" => (
            ImportCapReason::OverLimit,
            format!("{excess} items skipped over the 500-item preview cap"),
        ),
        "preview_bytes_limit" => (
            ImportCapReason::PreviewBytesLimit,
            format!("{excess} items skipped over the preview byte cap"),
        ),
        "turn_limit" => (
            ImportCapReason::TurnLimit,
            format!("{excess} items skipped over the turn cap"),
        ),
        _ => return None,
    };
    Some(SkippedCapSummary {
        reason,
        excess,
        label,
    })
}

pub fn item_skip_reason_label(source_path: &str) -> Option<String> {
    if let Some(summary) = parse_skipped_cap_summary(source_path) {
        let prefix = match summary.reason {
            ImportCapReason::OverLimit => "Over limit",
            ImportCapReason::PreviewBytesLimit => "Bytes limit",
            ImportCapReason::TurnLimit => "Turn limit",
        };
        return Some(format!("{prefix} (+{})", summary.excess));
    }
    match source_path.rsplit_once(SKIPPED_MARKER)?.1 {
        "path_too_long" => Some("Path too long".to_owned()),
        "record_too_large" => Some("Record too large".to_owned()),
        "too_many_turns" => Some("Too many turns".to_owned()),
        _ => None,
    }
}

pub fn is_mcp_definition_item(item: &v1::ImportItem) -> bool {
    matches!(item.item_kind.as_deref(), Some("mcp_server" | "mcp"))
        || item.source_path.contains(MCP_MARKER)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportPreviewCounts {
    pub total: usize,
    pub new: usize,
    pub duplicate: usize,
    pub skipped: usize,
    pub imported: usize,
    pub pending: usize,
    pub mcp_definitions: usize,
    pub over_limit_skipped: usize,
    pub cap_summaries: Vec<SkippedCapSummary>,
    pub hydrated: bool,
}

pub fn summarize_import_preview(
    manifest: &v1::ImportManifest,
    items: &[&v1::ImportItem],
) -> ImportPreviewCounts {
    let manifest_total = manifest.item_count as usize;
    let mut counts = ImportPreviewCounts::default();
    if items.is_empty() {
        counts.total = manifest_total;
        counts.duplicate = (manifest.duplicate_count as usize).min(manifest_total);
        counts.new = manifest_total.saturating_sub(counts.duplicate);
        return counts;
    }
    counts.hydrated = true;
    counts.total = items.len().max(manifest_total);
    for item in items {
        match item
            .disposition
            .and_then(|raw| v1::ImportItemDisposition::try_from(raw).ok())
        {
            Some(v1::ImportItemDisposition::New) => counts.new += 1,
            Some(v1::ImportItemDisposition::Duplicate) => counts.duplicate += 1,
            Some(v1::ImportItemDisposition::Imported) => counts.imported += 1,
            Some(v1::ImportItemDisposition::Skipped) => {
                counts.skipped += 1;
                if let Some(summary) = parse_skipped_cap_summary(&item.source_path) {
                    if summary.reason == ImportCapReason::OverLimit {
                        counts.over_limit_skipped += summary.excess;
                    }
                    counts.cap_summaries.push(summary);
                }
            }
            None => counts.pending += 1,
        }
        if is_mcp_definition_item(item) {
            counts.mcp_definitions += 1;
        }
    }
    counts
}

pub fn should_show_disabled_mcp_notice(
    selected_source_kind: ImportSourceKind,
    selected_manifest: Option<&v1::ImportManifest>,
    items: &[&v1::ImportItem],
) -> bool {
    selected_source_kind.is_snapshot()
        || selected_manifest
            .and_then(|m| m.source_ref.as_ref())
            .and_then(|r| ImportSourceKind::from_ref_kind(&r.kind))
            .is_some_and(ImportSourceKind::is_snapshot)
        || items.iter().any(|item| is_mcp_definition_item(item))
}

pub(super) fn item_id(item: &v1::ImportItem) -> &str {
    item.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or("")
}

pub(super) fn is_item_selectable(item: &v1::ImportItem) -> bool {
    item.disposition != Some(v1::ImportItemDisposition::Skipped as i32)
        && parse_skipped_cap_summary(&item.source_path).is_none()
        && !item_id(item).is_empty()
}

pub fn compute_selected_item_ids(
    items: &[&v1::ImportItem],
    deselected: Option<&HashSet<String>>,
) -> Result<Vec<String>, &'static str> {
    let eligible: Vec<&str> = items
        .iter()
        .copied()
        .filter(|item| is_item_selectable(item))
        .map(item_id)
        .collect();
    if eligible.is_empty() {
        return Ok(Vec::new());
    }
    let Some(deselected) = deselected.filter(|set| !set.is_empty()) else {
        return Ok(Vec::new());
    };
    let selected: Vec<String> = eligible
        .iter()
        .filter(|id| !deselected.contains(**id))
        .map(|id| (*id).to_owned())
        .collect();
    if selected.is_empty() {
        Err("Select at least one item to stage.")
    } else if selected.len() == eligible.len() {
        Ok(Vec::new())
    } else {
        Ok(selected)
    }
}
