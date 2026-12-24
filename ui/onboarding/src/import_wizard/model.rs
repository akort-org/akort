use std::path::Path;

use crate::v1;
use akort_ui_kit::theme::{self, AgentState, Token};

use super::detect::canonical_home_dir;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSourceKind {
    Repo,
    Session,
    T3Code,
    ClaudeCode,
    Codex,
}

impl ImportSourceKind {
    pub const ALL: [Self; 5] = [
        Self::Repo,
        Self::Session,
        Self::T3Code,
        Self::ClaudeCode,
        Self::Codex,
    ];

    pub fn as_ref_kind(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Session => "session",
            Self::T3Code => "t3_code",
            Self::ClaudeCode => "claude_code",
            Self::Codex => "codex",
        }
    }

    pub fn from_ref_kind(kind: &str) -> Option<Self> {
        match kind {
            "repo" => Some(Self::Repo),
            "session" => Some(Self::Session),
            "t3_code" | "umcode" | "t3" => Some(Self::T3Code),
            "claude_code" | "claude" => Some(Self::ClaudeCode),
            "codex" | "codex_cli" => Some(Self::Codex),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Repo => "Local repository",
            Self::Session => "Session transcript",
            Self::T3Code => "T3 Code / Umcode",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex CLI",
        }
    }

    pub fn is_snapshot(self) -> bool {
        matches!(self, Self::T3Code | Self::ClaudeCode | Self::Codex)
    }

    pub fn placeholder(self) -> &'static str {
        match self {
            Self::Repo => "/path/to/local/repo",
            Self::Session => "/path/to/session.jsonl",
            Self::T3Code => "~/.t3/userdata",
            Self::ClaudeCode => "~/.claude",
            Self::Codex => "~/.codex",
        }
    }

    pub fn snapshot_warning(self) -> Option<&'static str> {
        None
    }

    pub fn helper_copy(self) -> &'static str {
        match self {
            Self::Repo => "Previews a local repository as a new project.",
            Self::Session => {
                "Previews a session transcript (.jsonl) before importing it into Akort."
            }
            Self::T3Code => {
                "Reads projects, threads, and MCP servers from T3 Code / Umcode in read-only mode."
            }
            Self::ClaudeCode => {
                "Reads projects, conversations, and MCP servers from Claude Code in read-only mode."
            }
            Self::Codex => {
                "Reads projects, sessions, and MCP servers from Codex CLI in read-only mode."
            }
        }
    }
}

pub const DISABLED_MCP_INERT_COPY_NOTICE: &str = "Sources are read safely in read-only mode without stopping T3 Code, Claude Code, or Codex or modifying source files. Projects, top-level threads, and MCP servers are migrated into Akort as live, continuable threads with secrets automatically scrubbed.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportWizardActions {
    pub can_stage: bool,
    pub can_commit: bool,
    pub can_cancel: bool,
    pub can_remove: bool,
    pub removable_copies: Vec<v1::Ref>,
    pub remove_ref: Option<v1::Ref>,
    pub stage_step_index: usize,
}

pub(super) fn removable_copy(copy_ref: &v1::Ref) -> bool {
    matches!(
        copy_ref.kind.as_str(),
        "projects" | "missions" | "threads" | "mcp_servers" | "imports"
    ) && !copy_ref.id.is_empty()
}

pub fn available_import_actions(
    manifest: &v1::ImportManifest,
    items: &[&v1::ImportItem],
) -> ImportWizardActions {
    let mut actions = ImportWizardActions {
        can_stage: false,
        can_commit: false,
        can_cancel: false,
        can_remove: false,
        removable_copies: Vec::new(),
        remove_ref: None,
        stage_step_index: 0,
    };
    match manifest
        .status
        .and_then(|raw| v1::ImportStatus::try_from(raw).ok())
    {
        Some(v1::ImportStatus::Previewed) => {
            actions.can_stage = true;
            actions.can_cancel = true;
        }
        Some(v1::ImportStatus::Staged) => {
            actions.can_commit = true;
            actions.can_cancel = true;
            actions.stage_step_index = 1;
        }
        Some(v1::ImportStatus::Committed) => {
            actions.stage_step_index = 2;
            for copy_ref in items
                .iter()
                .filter_map(|i| i.copy_ref.as_ref())
                .filter(|r| removable_copy(r))
            {
                if !actions.removable_copies.contains(copy_ref) {
                    actions.removable_copies.push(copy_ref.clone());
                }
            }
            actions.can_remove = !actions.removable_copies.is_empty();
            if actions.can_remove {
                actions.remove_ref = manifest
                    .r#ref
                    .as_ref()
                    .filter(|r| r.kind == "imports" && !r.id.is_empty())
                    .cloned()
                    .or_else(|| actions.removable_copies.first().cloned());
            }
        }
        Some(v1::ImportStatus::Cancelled | v1::ImportStatus::Removed) | None => {}
    }
    actions
}

pub fn step_pill_active(active_step_index: usize, pill_index: usize) -> bool {
    matches!(
        (pill_index, active_step_index),
        (0, 0 | 1) | (1, 2) | (2, 3)
    )
}

pub fn resolve_selected_manifest_id(
    preferred: Option<&str>,
    manifests: &[&v1::ImportManifest],
) -> Option<String> {
    if let Some(id) = preferred
        && manifests
            .iter()
            .any(|m| m.r#ref.as_ref().is_some_and(|r| r.id == id))
    {
        return Some(id.to_owned());
    }
    manifests
        .first()
        .and_then(|m| m.r#ref.as_ref())
        .map(|r| r.id.clone())
}

pub fn openable_mission_id(manifest: &v1::ImportManifest, item: &v1::ImportItem) -> Option<String> {
    if manifest.status != Some(v1::ImportStatus::Committed as i32)
        || item.disposition != Some(v1::ImportItemDisposition::Imported as i32)
    {
        return None;
    }
    item.copy_ref
        .as_ref()
        .filter(|r| r.kind == "missions" && !r.id.is_empty())
        .map(|r| r.id.clone())
}

pub(super) fn expand_leading_tilde(path: &str) -> Result<String, String> {
    let rest = if path == "~" {
        Some("")
    } else {
        path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\"))
    };
    let Some(rest) = rest else {
        return Ok(path.to_owned());
    };
    let Some(home) = std::env::var_os("HOME") else {
        return Err("Cannot expand `~`: HOME environment variable is not set".to_owned());
    };
    let home = canonical_home_dir(Path::new(&home));
    let rest = rest.trim_start_matches(['/', '\\']);
    let expanded = if rest.is_empty() {
        home
    } else {
        home.join(rest)
    };
    Ok(expanded.to_string_lossy().into_owned())
}

pub fn build_import_source_ref(
    kind: ImportSourceKind,
    path: &str,
    environment_id: &str,
) -> Result<v1::Ref, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("Source path is required".to_owned());
    }
    if trimmed.split(['/', '\\']).any(|segment| segment == "..") {
        return Err("Source path must not contain `..` traversal segments".to_owned());
    }
    Ok(v1::Ref {
        kind: kind.as_ref_kind().to_owned(),
        id: expand_leading_tilde(trimmed)?,
        revision: 0,
        environment_id: environment_id.to_owned(),
    })
}

pub fn import_status_presentation(status: Option<i32>) -> (&'static str, Token, Token) {
    match status.and_then(|raw| v1::ImportStatus::try_from(raw).ok()) {
        Some(v1::ImportStatus::Previewed) => ("Previewed", theme::STATUS_BLUE, theme::ACCENT),
        Some(v1::ImportStatus::Staged) => {
            ("Staged", theme::STATUS_WARN, AgentState::NeedsYou.color())
        }
        Some(v1::ImportStatus::Committed) => (
            "Committed",
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
        ),
        Some(v1::ImportStatus::Cancelled) => ("Cancelled", theme::RAISED, theme::MUTED),
        Some(v1::ImportStatus::Removed) => {
            ("Removed", theme::STATUS_RED, AgentState::Failed.color())
        }
        None => ("Unknown", theme::RAISED, theme::MUTED),
    }
}

pub fn import_item_disposition_label(disposition: Option<i32>) -> (&'static str, Token, Token) {
    match disposition.and_then(|raw| v1::ImportItemDisposition::try_from(raw).ok()) {
        Some(v1::ImportItemDisposition::New) => ("New", theme::STATUS_BLUE, theme::ACCENT),
        Some(v1::ImportItemDisposition::Duplicate) => (
            "Duplicate",
            theme::STATUS_WARN,
            AgentState::NeedsYou.color(),
        ),
        Some(v1::ImportItemDisposition::Skipped) => ("Skipped", theme::RAISED, theme::MUTED),
        Some(v1::ImportItemDisposition::Imported) => (
            "Imported",
            theme::STATUS_POSITIVE,
            AgentState::Running.color(),
        ),
        None => ("Pending", theme::RAISED, theme::MUTED),
    }
}

pub(super) fn policy_label(policy: v1::DuplicatePolicy) -> &'static str {
    match policy {
        v1::DuplicatePolicy::Skip => "Skip existing",
        v1::DuplicatePolicy::Replace => "Replace",
        v1::DuplicatePolicy::KeepBoth => "Keep both",
    }
}
