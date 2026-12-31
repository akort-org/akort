// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only scanner and turn loader for Codex CLI rollout snapshots.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{BufReader, Read, Seek};
use std::path::Path;

use serde_json::Value;

use super::super::source::SourceKind;
use super::super::umcode::TreeOutline;
use super::super::worktree_collapse::resolve_thread_workspaces;
use super::codex_toml::parse_config_toml;
#[cfg(test)]
pub(super) use super::codex_toml::toml_mcp_servers;
use super::dir::{Dir, Entry, Loaded, has, load_bounded, read_bounded_line, split};
use super::mcp::{parse_mcp_server, push_mcp_server};
use super::session::{
    SessionCandidate, file_stem_of, named_folder, non_empty_str, push_raw_ring, scrubbed_turn,
    sort_and_cap_candidates, tail_jsonl_reader,
};
use super::title::{clip_clean, scrub_title};
use super::types::{LoadedThreadTurns, MigrationPlan, MigrationThread, SessionHeader};
use super::{
    MAX_CODEX_INDEX_BYTES, MAX_DEPTH, MAX_DETAIL_BYTES, MAX_HEADER_BYTES, MAX_JSONL_LINE_BYTES,
    MAX_PREVIEW_CODEX_SESSIONS, MAX_RECORD_BYTES, MAX_TITLE_BYTES, thread_key,
};
use crate::error::{Rejection, invalid};

const VERSION: &str = "codex.rollout.v2";

pub(super) fn scan(
    root: &Path,
    is_dir: bool,
    budget: &mut usize,
) -> Result<(MigrationPlan, String), Rejection> {
    let mut plan = MigrationPlan {
        flavor: SourceKind::Codex,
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
        let empty_index = HashMap::new();
        if let Some(thread) = preview_rollout_file(&dir, name, size, None, &empty_index)? {
            plan.threads.push(thread);
        }
        resolve_thread_workspaces(&mut plan);
        return Ok((plan, VERSION.into()));
    }

    let dir = Dir::open(root)?;
    let entries = dir.entries(budget)?;

    if has(&entries, "config.toml", Entry::File) {
        let file = dir.open_file("config.toml")?;
        if let Loaded::Bytes(bytes) = load_bounded(file, MAX_RECORD_BYTES)?
            && let Ok(text) = std::str::from_utf8(&bytes)
        {
            let (servers, prefs) = parse_config_toml(text);
            for (name, def) in servers {
                if let Some(server) = parse_mcp_server(format!("mcp:{name}"), name, &def) {
                    push_mcp_server(&mut plan.mcp_servers, server);
                }
            }
            if !prefs.is_empty() {
                plan.preferences = Some(prefs);
            }
        }
    }

    let mut index = HashMap::new();
    if has(&entries, "session_index.jsonl", Entry::File)
        && let Ok(file) = dir.open_file("session_index.jsonl")
    {
        read_session_index(file, &mut index);
    }

    let mut candidates = Vec::new();
    for entry in &entries {
        if entry.kind == Entry::File
            && entry.size > 0
            && entry.name.ends_with(".jsonl")
            && entry.name != "session_index.jsonl"
        {
            candidates.push(SessionCandidate {
                rel_path: entry.name.clone(),
                mtime_ns: entry.mtime_ns,
                size: entry.size,
            });
        }
    }
    if *budget > 0 && has(&entries, "sessions", Entry::Dir) {
        collect_sessions(
            &dir.child("sessions")?,
            "sessions",
            1,
            budget,
            &mut candidates,
        )?;
    }

    sort_and_cap_candidates(&mut candidates, MAX_PREVIEW_CODEX_SESSIONS);
    for candidate in candidates {
        if let Some(thread) = preview_rollout_file(
            &dir,
            &candidate.rel_path,
            candidate.size,
            Some(candidate.mtime_ns),
            &index,
        )? {
            plan.threads.push(thread);
        }
    }
    resolve_thread_workspaces(&mut plan);
    Ok((plan, VERSION.into()))
}

fn collect_sessions(
    dir: &Dir,
    prefix: &str,
    depth: usize,
    budget: &mut usize,
    out: &mut Vec<SessionCandidate>,
) -> Result<(), Rejection> {
    if *budget == 0 {
        return Ok(());
    }
    let entries = dir.entries(budget)?;
    for entry in &entries {
        if entry.kind == Entry::File && entry.size > 0 && entry.name.ends_with(".jsonl") {
            out.push(SessionCandidate {
                rel_path: format!("{prefix}/{}", entry.name),
                mtime_ns: entry.mtime_ns,
                size: entry.size,
            });
        }
    }
    for entry in &entries {
        if *budget == 0 {
            break;
        }
        if entry.kind == Entry::Dir {
            if depth + 1 > MAX_DEPTH {
                continue;
            }
            if let Ok(child) = dir.child(&entry.name) {
                collect_sessions(
                    &child,
                    &format!("{prefix}/{}", entry.name),
                    depth + 1,
                    budget,
                    out,
                )?;
            }
        }
    }
    Ok(())
}

fn read_session_index(file: fs::File, out: &mut HashMap<String, (String, Option<String>)>) {
    let mut reader = BufReader::new(file.take(MAX_CODEX_INDEX_BYTES as u64));
    let mut line_buf = Vec::new();
    while let Ok(Some(oversized)) =
        read_bounded_line(&mut reader, &mut line_buf, MAX_JSONL_LINE_BYTES)
    {
        if oversized || line_buf.is_empty() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(&line_buf) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(text.trim()) else {
            continue;
        };
        let Some(id) =
            non_empty_str(value.get("id")).or_else(|| non_empty_str(value.get("session_id")))
        else {
            continue;
        };
        let Some(title) = non_empty_str(value.get("thread_name"))
            .or_else(|| non_empty_str(value.get("title")))
            .or_else(|| non_empty_str(value.get("name")))
        else {
            continue;
        };
        let updated_at = non_empty_str(value.get("updated_at")).map(str::to_owned);
        let scrubbed = scrub_title(title);
        let clean = clip_clean(&scrubbed, MAX_TITLE_BYTES);
        if !clean.is_empty() {
            out.insert(id.to_owned(), (clean, updated_at));
        }
    }
}

fn text_of(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|block| {
                matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("input_text" | "output_text" | "text")
                )
            })
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn role_str(value: &Value) -> Option<&'static str> {
    match value.get("role").and_then(Value::as_str) {
        Some("user") => Some("user"),
        Some("assistant") => Some("assistant"),
        _ => None,
    }
}

fn preview_rollout_file(
    dir: &Dir,
    rel_path: &str,
    file_size: u64,
    mtime_ns: Option<i64>,
    index: &HashMap<String, (String, Option<String>)>,
) -> Result<Option<MigrationThread>, Rejection> {
    let Ok(file) = dir.open_relative_file(rel_path) else {
        return Ok(None);
    };
    Ok(rollout_thread(&file, rel_path, file_size, mtime_ns, index))
}

/// The thread as the bounded start of its opened file tells it.
fn rollout_thread(
    file: &fs::File,
    rel_path: &str,
    file_size: u64,
    mtime_ns: Option<i64>,
    index: &HashMap<String, (String, Option<String>)>,
) -> Option<MigrationThread> {
    let file_mtime = super::time::file_mtime_ms(file)
        .or_else(|| mtime_ns.and_then(super::time::checked_mtime_ns_to_ms));
    let mut reader = BufReader::new(Read::take(file, MAX_HEADER_BYTES as u64));
    let mut line_buf = Vec::new();
    let mut session_id: Option<String> = None;
    let mut cwd: Option<(String, String)> = None;
    let mut model: Option<String> = None;
    let mut created_at: Option<String> = None;
    let mut updated_at: Option<String> = None;
    let mut first_user: Option<String> = None;
    let (mut resp_count, mut legacy_count, mut event_count) = (0u32, 0u32, 0u32);
    let mut saw_valid_json = false;

    let mut note_user = |text: &str| {
        if first_user.is_none() && !text.trim().is_empty() {
            let scrubbed = scrub_title(text);
            let snippet = clip_clean(&scrubbed, MAX_TITLE_BYTES);
            if !snippet.is_empty() {
                first_user = Some(snippet);
            }
        }
    };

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
        if let Some(ts) = non_empty_str(value.get("timestamp")) {
            if created_at.is_none() {
                created_at = Some(ts.to_owned());
            }
            updated_at = Some(ts.to_owned());
        }
        let payload = value.get("payload").unwrap_or(&Value::Null);
        match value.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if session_id.is_none() {
                    session_id = non_empty_str(payload.get("id")).map(str::to_owned);
                }
                if cwd.is_none() {
                    cwd = named_folder(payload.get("cwd"));
                }
                if model.is_none() {
                    model = non_empty_str(payload.get("model")).map(str::to_owned);
                }
                if created_at.is_none() {
                    created_at = non_empty_str(payload.get("timestamp")).map(str::to_owned);
                }
            }
            Some("turn_context") => {
                if cwd.is_none() {
                    cwd = named_folder(payload.get("cwd"));
                }
                if model.is_none() {
                    model = non_empty_str(payload.get("model")).map(str::to_owned);
                }
            }
            Some("response_item") => {
                if payload.get("type").and_then(Value::as_str) == Some("message")
                    && let Some(role) = role_str(payload)
                {
                    let body = text_of(payload.get("content"));
                    if !body.trim().is_empty() {
                        resp_count = resp_count.saturating_add(1);
                        if role == "user" {
                            note_user(&body);
                        }
                    }
                }
            }
            Some("event_msg") => match payload.get("type").and_then(Value::as_str) {
                Some("user_message") => {
                    let body = payload.get("message").and_then(Value::as_str).unwrap_or("");
                    if !body.trim().is_empty() {
                        event_count = event_count.saturating_add(1);
                        note_user(body);
                    }
                }
                Some("agent_message") => {
                    let body = payload.get("message").and_then(Value::as_str).unwrap_or("");
                    if !body.trim().is_empty() {
                        event_count = event_count.saturating_add(1);
                    }
                }
                _ => {}
            },
            None | Some("message") => {
                if let Some(role) = role_str(&value) {
                    let body = text_of(value.get("content"));
                    if !body.trim().is_empty() {
                        legacy_count = legacy_count.saturating_add(1);
                        if role == "user" {
                            note_user(&body);
                        }
                    }
                }
            }
            Some(_) => {}
        }
    }

    if !saw_valid_json {
        return None;
    }
    let mut message_count = [resp_count, legacy_count, event_count]
        .into_iter()
        .find(|&n| n > 0)
        .unwrap_or(0);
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
    let indexed = session_id
        .as_deref()
        .and_then(|id| index.get(id))
        .or_else(|| index.get(&stem));
    let header_ms = updated_at
        .as_deref()
        .and_then(super::time::parse_timestamp_ms)
        .or_else(|| {
            created_at
                .as_deref()
                .and_then(super::time::parse_timestamp_ms)
        });
    let indexed_ms = indexed
        .and_then(|(_, ts)| ts.as_deref())
        .and_then(super::time::parse_timestamp_ms);
    let updated_at = super::time::latest_timestamp_rfc3339([header_ms, indexed_ms, file_mtime]);
    let title = indexed
        .map(|(t, _)| t.clone())
        .or(first_user)
        .unwrap_or(stem);
    let detail = match (&model, &cwd) {
        (Some(m), Some(c)) => format!("codex · {m} · {c}"),
        (Some(m), None) => format!("codex · {m}"),
        (None, Some(c)) => format!("codex · {c}"),
        (None, None) => "codex".into(),
    };

    Some(MigrationThread {
        source_path: format!("thread:{rel_path}"),
        thread_id,
        title,
        project_key: None,
        workspace_root: cwd,
        provider: Some("codex".into()),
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
    let session =
        rollout_thread(&file, rel_path, size, None, &HashMap::new()).map(SessionHeader::from);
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
    let cap = max_messages_per_thread.min(1024);
    let mut responses = VecDeque::with_capacity(cap);
    let mut legacy = VecDeque::with_capacity(cap);
    let mut events = VecDeque::with_capacity(cap);
    let (mut total_resp, mut total_legacy, mut total_events) = (0usize, 0usize, 0usize);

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
        let created_at = non_empty_str(value.get("timestamp")).map(str::to_owned);
        let payload = value.get("payload").unwrap_or(&Value::Null);
        match value.get("type").and_then(Value::as_str) {
            Some("response_item") => {
                if payload.get("type").and_then(Value::as_str) == Some("message")
                    && let Some(role) = role_str(payload)
                {
                    push_raw_ring(
                        &mut responses,
                        &mut total_resp,
                        max_messages_per_thread,
                        role,
                        text_of(payload.get("content")),
                        created_at,
                    );
                }
            }
            Some("event_msg") => {
                if let Some(kind @ ("user_message" | "agent_message")) =
                    payload.get("type").and_then(Value::as_str)
                {
                    let role = if kind == "agent_message" {
                        "assistant"
                    } else {
                        "user"
                    };
                    let msg = payload.get("message").and_then(Value::as_str).unwrap_or("");
                    push_raw_ring(
                        &mut events,
                        &mut total_events,
                        max_messages_per_thread,
                        role,
                        msg.to_owned(),
                        created_at,
                    );
                }
            }
            None | Some("message") => {
                if let Some(role) = role_str(&value) {
                    push_raw_ring(
                        &mut legacy,
                        &mut total_legacy,
                        max_messages_per_thread,
                        role,
                        text_of(value.get("content")),
                        created_at,
                    );
                }
            }
            Some(_) => {}
        }
    }

    let (chosen, total) = [
        (responses, total_resp),
        (legacy, total_legacy),
        (events, total_events),
    ]
    .into_iter()
    .find(|(_, total)| *total > 0)
    .unwrap_or_else(|| (VecDeque::new(), 0));
    let truncated_earlier = total
        .saturating_sub(chosen.len())
        .saturating_add(usize::from(sought));
    let turns = chosen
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
