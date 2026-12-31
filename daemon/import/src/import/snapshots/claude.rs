// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only scanner and turn loader for Claude Code JSONL snapshots.

mod evidence;
mod head;
mod sessions;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;

use serde_json::Value;

use super::super::source::{SourceKind, contained_path, content_text};
use super::super::worktree_collapse::resolve_thread_workspaces;
use super::dir::{Dir, Entry, Loaded, has, load_bounded, read_bounded_line, same_file, split};
use super::header::{HeadLine, HeadRecords, ReadBudget};
use super::mcp::{parse_mcp_server, push_mcp_server};
use super::nest::{Child, ChildFormat, ChildMap, Recheck, load_trees};
use super::plan::project_key_from_cwd;
use super::session::{RawTurns, SessionFile, non_empty_str};
use super::types::{LoadedThreadTurns, MigrationPlan, SessionHeader};
use super::{
    MAX_JSONL_LINE_BYTES, MAX_JSONL_TAIL_BYTES, MAX_RECORD_BYTES, SessionScan, is_denylisted_path,
    thread_key,
};
use crate::error::{Rejection, invalid};
use head::{Class, First, classify, is_subagent_path, message_of, role_of};

const VERSION: &str = "claude_code.jsonl.v3";

pub(super) fn scan(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    budget: &mut usize,
) -> Result<SessionScan, Rejection> {
    let mut plan = MigrationPlan {
        flavor: SourceKind::ClaudeCode,
        projects: Vec::new(),
        threads: Vec::new(),
        mcp_servers: Vec::new(),
        preferences: None,
        item_meta: BTreeMap::new(),
        markers: Vec::new(),
        folders: Vec::new(),
        owned_sessions: Vec::new(),
        managed_paths: Vec::new(),
    };

    if !is_dir {
        let children = sessions::scan_file(root, &mut plan)?;
        return Ok(finished(plan, children));
    }

    let dir = Dir::open(root)?;
    let entries = dir.entries(budget)?;

    for config in ["settings.json", ".claude.json"] {
        if has(&entries, config, Entry::File) {
            parse_config_file(&dir, config, config == "settings.json", &mut plan)?;
        }
    }
    if root.file_name() == Some(OsStr::new(".claude"))
        && let Some(parent) = root.parent()
    {
        read_sibling_claude_json(parent, state_dir, &mut plan);
    }

    let children = sessions::scan_folder(&dir, root, &entries, budget, &mut plan)?;
    Ok(finished(plan, children))
}

fn finished(mut plan: MigrationPlan, children: ChildMap) -> SessionScan {
    resolve_thread_workspaces(&mut plan);
    SessionScan {
        plan,
        version: VERSION.to_owned(),
        children,
    }
}

fn read_sibling_claude_json(parent: &Path, state_dir: &Path, plan: &mut MigrationPlan) {
    let sibling = parent.join(".claude.json");
    if is_denylisted_path(&sibling) || contained_path(&sibling, state_dir).is_err() {
        return;
    }
    let Ok(parent_dir) = Dir::open(parent) else {
        return;
    };
    let Ok(file) = parent_dir.open_file(".claude.json") else {
        return;
    };
    if !same_file(&file, &sibling) {
        return;
    }
    if let Ok(Loaded::Bytes(bytes)) = load_bounded(file, MAX_RECORD_BYTES) {
        extract_claude_config(&bytes, false, plan);
    }
}

fn parse_config_file(
    dir: &Dir,
    name: &str,
    is_settings: bool,
    plan: &mut MigrationPlan,
) -> Result<(), Rejection> {
    let file = dir.open_file(name)?;
    if let Loaded::Bytes(bytes) = load_bounded(file, MAX_RECORD_BYTES)? {
        extract_claude_config(&bytes, is_settings, plan);
    }
    Ok(())
}

fn extract_claude_config(bytes: &[u8], is_settings: bool, plan: &mut MigrationPlan) {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return;
    };
    if let Some(servers) = value.get("mcpServers").and_then(Value::as_object) {
        for (name, def) in servers {
            if let Some(server) = parse_mcp_server(format!("mcp:{name}"), name.clone(), def) {
                push_mcp_server(&mut plan.mcp_servers, server);
            }
        }
    }
    if let Some(projects) = value.get("projects").and_then(Value::as_object) {
        for (project_path, cfg) in projects {
            let Some(servers) = cfg.get("mcpServers").and_then(Value::as_object) else {
                continue;
            };
            let (proj_key, _) = project_key_from_cwd(project_path);
            for (name, def) in servers {
                let already_named = plan
                    .mcp_servers
                    .iter()
                    .any(|s| s.source_path == format!("mcp:{name}"));
                let source_path = if already_named {
                    format!("mcp:{proj_key}:{name}")
                } else {
                    format!("mcp:{name}")
                };
                if let Some(server) = parse_mcp_server(source_path, name.clone(), def) {
                    push_mcp_server(&mut plan.mcp_servers, server);
                }
            }
        }
    }
    if is_settings {
        let model = non_empty_str(value.get("model")).map(str::to_owned);
        let effort = non_empty_str(value.get("effort"))
            .or_else(|| non_empty_str(value.get("reasoningEffort")))
            .map(str::to_owned);
        if model.is_some() || effort.is_some() {
            let prefs = plan.preferences.get_or_insert_with(Default::default);
            if prefs.default_provider.is_none() {
                prefs.default_provider = Some("claude".into());
            }
            if prefs.default_model.is_none() {
                prefs.default_model = model;
            }
            if prefs.default_effort.is_none() {
                prefs.default_effort = effort;
            }
        }
    }
}

pub(super) fn load_threads_turns(
    root: &Path,
    is_dir: bool,
    thread_source_paths: &[String],
    children: &ChildMap,
    max_messages_per_thread: usize,
) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
    let mut out = BTreeMap::new();
    let budget = ReadBudget::for_scan();
    if !is_dir {
        let (parent, name) = split(root)?;
        let dir = Dir::open(parent)?;
        for requested in thread_source_paths {
            if thread_key(requested)? == name {
                let file = SessionFile::open(&dir, name)?;
                let turns = load_session(&file, name, &budget, max_messages_per_thread)?;
                out.insert(requested.clone(), turns);
            }
        }
        return Ok(out);
    }

    let dir = Dir::open(root)?;
    for requested in thread_source_paths {
        let rel = thread_key(requested)?;
        if let Ok(file) = SessionFile::open(&dir, rel) {
            let turns = load_session(&file, rel, &budget, max_messages_per_thread)?;
            out.insert(requested.clone(), turns);
        }
    }
    load_trees(SourceKind::ClaudeCode, &dir, children, &Agents, &mut out);
    Ok(out)
}

/// Header and turns of one opened file, so that the folder belongs to the turns.
fn load_session(
    file: &SessionFile,
    rel_path: &str,
    budget: &ReadBudget,
    max_messages_per_thread: usize,
) -> Result<LoadedThreadTurns, Rejection> {
    let found = classify(file, rel_path, is_subagent_path(rel_path), None, budget);
    let session = match found.map(|found| found.class) {
        Some(Class::Root { thread, .. }) => Some(SessionHeader::from(*thread)),
        _ => None,
    };
    let turns = stream_turns(file, MAX_JSONL_TAIL_BYTES, max_messages_per_thread)?;
    Ok(turns.into_loaded(session))
}

/// Reads the agent files that a scan found.
struct Agents;

impl ChildFormat for Agents {
    fn recheck(&self, records: &mut HeadRecords<'_>, child: &Child) -> Recheck {
        let by_path = is_subagent_path(&child.rel_path);
        while let Some(line) = records.read_next(false) {
            let HeadLine::Record { value, .. } = line else {
                continue;
            };
            if let Some(first) = First::of(&value, by_path) {
                return if first.is_child {
                    Recheck::Child(first.identity(&child.rel_path))
                } else {
                    Recheck::Other
                };
            }
        }
        Recheck::Unread
    }

    fn turns(
        &self,
        file: &SessionFile,
        tail_bytes: u64,
        max_turns: usize,
    ) -> Result<RawTurns, Rejection> {
        stream_turns(file, tail_bytes, max_turns)
    }
}

/// The newest messages in the last `tail_bytes` of the file.
fn stream_turns(
    file: &SessionFile,
    tail_bytes: u64,
    max_turns: usize,
) -> Result<RawTurns, Rejection> {
    let (mut reader, cut) = file.tail(tail_bytes)?;
    let mut line_buf = Vec::new();
    let mut turns = RawTurns::new(max_turns);
    turns.cut = cut;

    while let Some(oversized) = read_bounded_line(&mut reader, &mut line_buf, MAX_JSONL_LINE_BYTES)
        .map_err(|_| invalid())?
    {
        if oversized || line_buf.is_empty() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&line_buf) else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if !value.is_object() {
            continue;
        }
        let Some(role) = role_of(&value) else {
            continue;
        };
        let created_at = non_empty_str(value.get("timestamp")).map(str::to_owned);
        let body = content_text(message_of(&value).get("content"));
        turns.push(role, body, created_at);
    }

    Ok(turns)
}
