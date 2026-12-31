// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only scanner and turn loader for Claude Code JSONL snapshots.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use serde_json::Value;

use super::super::source::{SourceKind, contained_path, content_text};
use super::super::umcode::TreeOutline;
use super::super::worktree_collapse::resolve_thread_workspaces;
use super::dir::{Dir, Entry, Loaded, has, load_bounded, read_bounded_line, same_file, split};
use super::mcp::{parse_mcp_server, push_mcp_server};
use super::plan::project_key_from_cwd;
use super::session::{
    SessionCandidate, file_stem_of, named_folder, non_empty_str, push_raw_ring, scrubbed_turn,
    sort_and_cap_candidates, tail_jsonl_reader,
};
use super::title::{clip_clean, scrub_title};
use super::types::{LoadedThreadTurns, MigrationPlan, MigrationThread, SessionHeader};
use super::{
    MAX_DETAIL_BYTES, MAX_HEADER_BYTES, MAX_JSONL_LINE_BYTES, MAX_PREVIEW_CLAUDE_SESSIONS,
    MAX_RECORD_BYTES, MAX_TITLE_BYTES, is_denylisted_path, thread_key,
};
use crate::error::{Rejection, invalid};

const VERSION: &str = "claude_code.jsonl.v2";

pub(super) fn scan(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    budget: &mut usize,
) -> Result<(MigrationPlan, String), Rejection> {
    let mut plan = MigrationPlan {
        flavor: SourceKind::ClaudeCode,
        projects: Vec::new(),
        threads: Vec::new(),
        mcp_servers: Vec::new(),
        preferences: None,
        item_meta: BTreeMap::new(),
        markers: Vec::new(),
        folders: Vec::new(),
    };

    if !is_dir {
        let (parent, name) = split(root)?;
        let dir = Dir::open(parent)?;
        let size = dir.stat(name).map_or(0, |(_, s)| s);
        if let Some(thread) = preview_session_file(&dir, name, size, None)? {
            plan.threads.push(thread);
        }
        resolve_thread_workspaces(&mut plan);
        return Ok((plan, VERSION.into()));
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

    let mut candidates = Vec::new();
    for entry in &entries {
        if entry.kind == Entry::File && entry.size > 0 && entry.name.ends_with(".jsonl") {
            candidates.push(SessionCandidate {
                rel_path: entry.name.clone(),
                mtime_ns: entry.mtime_ns,
                size: entry.size,
            });
        }
    }
    if *budget > 0 && has(&entries, "projects", Entry::Dir) {
        let projects = dir.child("projects")?;
        for proj in projects.entries(budget)? {
            if *budget == 0 {
                break;
            }
            if proj.kind != Entry::Dir || proj.name == "subagents" {
                continue;
            }
            let Ok(project_dir) = projects.child(&proj.name) else {
                continue;
            };
            for entry in project_dir.entries(budget)? {
                if entry.kind == Entry::File && entry.size > 0 && entry.name.ends_with(".jsonl") {
                    candidates.push(SessionCandidate {
                        rel_path: format!("projects/{}/{}", proj.name, entry.name),
                        mtime_ns: entry.mtime_ns,
                        size: entry.size,
                    });
                }
            }
        }
    }

    sort_and_cap_candidates(&mut candidates, MAX_PREVIEW_CLAUDE_SESSIONS);
    for candidate in candidates {
        if let Some(thread) = preview_session_file(
            &dir,
            &candidate.rel_path,
            candidate.size,
            Some(candidate.mtime_ns),
        )? {
            plan.threads.push(thread);
        }
    }
    resolve_thread_workspaces(&mut plan);
    Ok((plan, VERSION.into()))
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

fn preview_session_file(
    dir: &Dir,
    rel_path: &str,
    file_size: u64,
    mtime_ns: Option<i64>,
) -> Result<Option<MigrationThread>, Rejection> {
    let Ok(file) = dir.open_relative_file(rel_path) else {
        return Ok(None);
    };
    Ok(session_thread(&file, rel_path, file_size, mtime_ns))
}

/// The thread as the bounded start of its opened file tells it.
fn session_thread(
    file: &fs::File,
    rel_path: &str,
    file_size: u64,
    mtime_ns: Option<i64>,
) -> Option<MigrationThread> {
    let file_mtime = super::time::file_mtime_ms(file)
        .or_else(|| mtime_ns.and_then(super::time::checked_mtime_ns_to_ms));
    let mut reader = BufReader::new(Read::take(file, MAX_HEADER_BYTES as u64));
    let mut line_buf = Vec::new();
    let mut session_id: Option<String> = None;
    let mut cwd: Option<(String, String)> = None;
    let mut model: Option<String> = None;
    let mut first_user: Option<String> = None;
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    let mut message_count: u32 = 0;
    let mut saw_valid_json = false;

    while let Ok(Some(oversized)) = read_bounded_line(&mut reader, &mut line_buf, MAX_HEADER_BYTES)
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
        saw_valid_json = true;
        if session_id.is_none() {
            session_id = non_empty_str(value.get("sessionId")).map(str::to_owned);
        }
        if cwd.is_none() {
            cwd = named_folder(value.get("cwd"));
        }
        if let Some(ts) = non_empty_str(value.get("timestamp")) {
            if created_at.is_none() {
                created_at = Some(ts.to_owned());
            }
            updated_at = Some(ts.to_owned());
        }
        let message = value
            .get("message")
            .filter(|m| m.is_object())
            .unwrap_or(&value);
        if model.is_none() {
            model = non_empty_str(message.get("model")).map(str::to_owned);
        }
        let role = message
            .get("role")
            .or_else(|| value.get("type"))
            .and_then(Value::as_str);
        if matches!(role, Some("user" | "assistant")) {
            let body = content_text(message.get("content"));
            if !body.trim().is_empty() {
                message_count = message_count.saturating_add(1);
                if role == Some("user") && first_user.is_none() {
                    let scrubbed = scrub_title(&body);
                    let snippet = clip_clean(&scrubbed, MAX_TITLE_BYTES);
                    if !snippet.is_empty() {
                        first_user = Some(snippet);
                    }
                }
            }
        }
    }

    if !saw_valid_json {
        return None;
    }
    if message_count == 0 {
        if file_size > MAX_HEADER_BYTES as u64 && (session_id.is_some() || cwd.is_some()) {
            message_count = 1;
        } else {
            return None;
        }
    }

    let (folder, cwd) = cwd.unzip();
    let stem = file_stem_of(rel_path);
    let thread_id = session_id.clone().unwrap_or_else(|| stem.clone());
    let header_ms = updated_at
        .as_deref()
        .and_then(super::time::parse_timestamp_ms)
        .or_else(|| {
            created_at
                .as_deref()
                .and_then(super::time::parse_timestamp_ms)
        });
    let updated_at = super::time::latest_timestamp_rfc3339([header_ms, file_mtime]);
    let title = first_user.unwrap_or(stem);
    let detail = match (&model, &cwd) {
        (Some(m), Some(c)) => format!("claude · {m} · {c}"),
        (Some(m), None) => format!("claude · {m}"),
        (None, Some(c)) => format!("claude · {c}"),
        (None, None) => "claude".into(),
    };

    Some(MigrationThread {
        source_path: format!("thread:{rel_path}"),
        thread_id,
        title,
        project_key: None,
        workspace_root: cwd,
        provider: Some("claude".into()),
        model,
        native_session_id: session_id,
        message_count,
        created_at,
        updated_at,
        detail: clip_clean(&detail, MAX_DETAIL_BYTES),
        outline: TreeOutline::default(),
        folder,
    })
}

pub(super) fn load_threads_turns(
    root: &Path,
    is_dir: bool,
    thread_source_paths: &[String],
    max_messages_per_thread: usize,
) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
    let mut out = BTreeMap::new();
    if !is_dir {
        let (parent, name) = split(root)?;
        let dir = Dir::open(parent)?;
        for requested in thread_source_paths {
            if thread_key(requested)? == name {
                let file = dir.open_file(name)?;
                out.insert(
                    requested.clone(),
                    load_session(file, name, max_messages_per_thread)?,
                );
            }
        }
        return Ok(out);
    }

    let dir = Dir::open(root)?;
    for requested in thread_source_paths {
        let rel = thread_key(requested)?;
        if let Ok(file) = dir.open_relative_file(rel) {
            out.insert(
                requested.clone(),
                load_session(file, rel, max_messages_per_thread)?,
            );
        }
    }
    Ok(out)
}

/// Header and turns of one opened file, so that the folder belongs to the turns.
fn load_session(
    mut file: fs::File,
    rel_path: &str,
    max_messages_per_thread: usize,
) -> Result<LoadedThreadTurns, Rejection> {
    let size = file.metadata().map_err(|_| invalid())?.len();
    let session = session_thread(&file, rel_path, size, None).map(SessionHeader::from);
    file.rewind().map_err(|_| invalid())?;
    Ok(LoadedThreadTurns {
        session,
        ..stream_turns(file, max_messages_per_thread)?
    })
}

fn stream_turns(
    file: fs::File,
    max_messages_per_thread: usize,
) -> Result<LoadedThreadTurns, Rejection> {
    let (mut reader, sought) = tail_jsonl_reader(file)?;
    let mut line_buf = Vec::new();
    let mut ring = VecDeque::with_capacity(max_messages_per_thread.min(1024));
    let mut total = 0usize;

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
        let message = value
            .get("message")
            .filter(|m| m.is_object())
            .unwrap_or(&value);
        let role = match message
            .get("role")
            .or_else(|| value.get("type"))
            .and_then(Value::as_str)
        {
            Some("user") => "user",
            Some("assistant") => "assistant",
            _ => continue,
        };
        let created_at = non_empty_str(value.get("timestamp")).map(str::to_owned);
        let body = content_text(message.get("content"));
        push_raw_ring(
            &mut ring,
            &mut total,
            max_messages_per_thread,
            role,
            body,
            created_at,
        );
    }

    let truncated_earlier = total
        .saturating_sub(ring.len())
        .saturating_add(usize::from(sought));
    let turns = ring
        .into_iter()
        .filter_map(|raw| scrubbed_turn(raw.role, &raw.text, raw.created_at))
        .collect();
    Ok(LoadedThreadTurns {
        turns,
        truncated_earlier,
        tree: None,
        notices: Vec::new(),
        session: None,
    })
}
