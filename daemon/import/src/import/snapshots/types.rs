// SPDX-License-Identifier: AGPL-3.0-only
//! Migration plan, thread, turn, and MCP data types for snapshot imports.

use std::collections::{BTreeMap, BTreeSet};

use super::super::source::SourceKind;
use super::super::umcode::{LoadedTree, SkippedMarker, TreeOutline};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationProject {
    pub source_path: String,
    pub project_key: String,
    pub title: String,
    pub workspace_root: Option<String>,
    pub default_model: Option<String>,
    pub updated_at: Option<String>,
    /// The folders the source names for this project, before any link or worktree is resolved.
    pub folders: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationThread {
    pub source_path: String,
    pub thread_id: String,
    pub title: String,
    pub project_key: Option<String>,
    pub workspace_root: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub native_session_id: Option<String>,
    pub message_count: u32,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub detail: String,
    pub outline: TreeOutline,
    /// The folder the source names, before any link or worktree is resolved.
    pub folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationMcpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        safe_env: BTreeMap<String, String>,
    },
    Http {
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationMcpServer {
    pub source_path: String,
    pub server_key: String,
    pub transport: MigrationMcpTransport,
    pub enabled_in_source: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrationPreferences {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    pub default_effort: Option<String>,
}

impl MigrationPreferences {
    pub(in crate::import) fn is_empty(&self) -> bool {
        self.default_provider.is_none()
            && self.default_model.is_none()
            && self.default_effort.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationItemMeta {
    pub item_kind: String,
    pub title: String,
    pub detail: String,
    pub project_key: Option<String>,
    pub message_count: Option<u32>,
    pub workspace_root: Option<String>,
    pub updated_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPlan {
    pub flavor: SourceKind,
    pub projects: Vec<MigrationProject>,
    pub threads: Vec<MigrationThread>,
    pub mcp_servers: Vec<MigrationMcpServer>,
    pub preferences: Option<MigrationPreferences>,
    pub item_meta: BTreeMap<String, MigrationItemMeta>,
    pub markers: Vec<SkippedMarker>,
    /// Every folder the source names, also of what is not importable; they decide where a deleted worktree leads.
    pub folders: Vec<String>,
    /// The provider sessions an Umcode source started: one entry per id, sorted, and not part of the digest.
    pub owned_sessions: Vec<OwnedSession>,
    /// The source paths of the sessions a Claude Code or Codex scan left out as Umcode's; not part of the digest.
    pub managed_paths: Vec<String>,
}

/// Which provider's CLI wrote a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProviderFamily {
    Claude,
    Codex,
    /// A known provider that is neither of the two.
    Other,
}

impl ProviderFamily {
    /// None for a custom or unknown name, also for one that only starts like a known name.
    pub fn of(name: Option<&str>) -> Option<Self> {
        match name?.trim().to_ascii_lowercase().as_str() {
            "claude" | "claudeagent" | "claude-code" | "claude_code" | "claude code"
            | "anthropic" => Some(Self::Claude),
            "codex" | "codex-cli" | "codex_cli" | "codex cli" | "openai" => Some(Self::Codex),
            // Not `acpRegistry`: the agent behind it may be Claude Code or Codex.
            "antigravity" | "cursor" | "fx" | "gemini" | "grok" | "kiro" | "muse" | "opencode"
            | "pi" => Some(Self::Other),
            _ => None,
        }
    }
}

/// A native session id that Umcode used, with everything its rows say about the provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedSession {
    pub native_id: String,
    pub families: BTreeSet<ProviderFamily>,
    /// At least one row names no known provider.
    pub is_unknown: bool,
}

impl OwnedSession {
    /// Adds what `other` says about the same id.
    pub fn merge(&mut self, other: Self) {
        self.families.extend(other.families);
        self.is_unknown |= other.is_unknown;
    }

    /// True when a session of `kind` with this id is Umcode's; an unknown provider counts only without a known one.
    pub fn owns(&self, kind: SourceKind) -> bool {
        let family = match kind {
            SourceKind::ClaudeCode => ProviderFamily::Claude,
            SourceKind::Codex => ProviderFamily::Codex,
            SourceKind::T3Code | SourceKind::Repo | SourceKind::Dir | SourceKind::Session => {
                return false;
            }
        };
        if self.families.is_empty() {
            self.is_unknown
        } else {
            self.families.contains(&family)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationTurn {
    pub role: String,
    pub text: String,
    pub fully_scrubbed: bool,
    pub created_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadedThreadTurns {
    pub turns: Vec<MigrationTurn>,
    pub truncated_earlier: usize,
    pub tree: Option<Box<LoadedTree>>,
    /// What the read that loaded an Umcode thread could not reach.
    pub notices: Vec<SkippedMarker>,
    /// Claude Code and Codex only: the header of the turns' file, `None` when it or an agent's file is another session now.
    pub session: Option<SessionHeader>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHeader {
    pub thread_id: String,
    pub folder: Option<String>,
}

impl From<MigrationThread> for SessionHeader {
    fn from(thread: MigrationThread) -> Self {
        Self {
            thread_id: thread.thread_id,
            folder: thread.folder,
        }
    }
}
