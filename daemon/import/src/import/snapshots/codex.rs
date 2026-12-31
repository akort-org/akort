// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only scanner and turn loader for Codex CLI rollout snapshots.

mod rollout;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufReader, Read};
use std::path::Path;

use serde_json::Value;

use super::super::envelope::thread_title;
use super::super::source::SourceKind;
use super::super::worktree_collapse::resolve_thread_workspaces;
use super::codex_toml::parse_config_toml;
#[cfg(test)]
pub(super) use super::codex_toml::toml_mcp_servers;
use super::dir::{Dir, DirEntry, Entry, Loaded, has, load_bounded, read_bounded_line, split};
use super::header::ReadBudget;
use super::mcp::{parse_mcp_server, push_mcp_server};
use super::nest::{ChildMap, Nest, NodeKind, SessionNode, load_trees};
use super::session::{SessionFile, non_empty_str};
use super::types::{LoadedThreadTurns, MigrationPlan, SessionHeader};
use super::{
    MAX_CODEX_INDEX_BYTES, MAX_DEPTH, MAX_JSONL_LINE_BYTES, MAX_JSONL_TAIL_BYTES,
    MAX_PREVIEW_CODEX_SESSIONS, MAX_RECORD_BYTES, SessionScan, thread_key,
};
use crate::error::Rejection;
use rollout::{Rollout, RolloutFormat, newest_turns};

const VERSION: &str = "codex.rollout.v2";
const SESSION_INDEX: &str = "session_index.jsonl";

/// What `session_index.jsonl` says about each session.
type Index = HashMap<String, Indexed>;

struct Indexed {
    /// Clean; `None` when the name holds nothing but injected text.
    title: Option<String>,
    updated_at: Option<String>,
}

/// One rollout file of the walk.
struct Found {
    rel_path: String,
    mtime_ns: i64,
}

#[derive(Default)]
struct Walk {
    rollouts: Vec<Found>,
    compressed: usize,
}

impl Walk {
    fn take(&mut self, entry: &DirEntry, rel_path: String) {
        if entry.kind != Entry::File || entry.size == 0 {
            return;
        }
        if entry.name.ends_with(".jsonl") {
            self.rollouts.push(Found {
                rel_path,
                mtime_ns: entry.mtime_ns,
            });
        } else if entry.name.ends_with(".jsonl.zst") {
            self.compressed += 1;
        }
    }

    fn descend(
        &mut self,
        dir: &Dir,
        prefix: &str,
        depth: usize,
        budget: &mut usize,
    ) -> Result<(), Rejection> {
        if *budget == 0 {
            return Ok(());
        }
        let entries = dir.entries(budget)?;
        for entry in &entries {
            self.take(entry, format!("{prefix}/{}", entry.name));
        }
        for entry in &entries {
            if *budget == 0 {
                break;
            }
            if entry.kind != Entry::Dir || depth + 1 > MAX_DEPTH {
                continue;
            }
            if let Ok(child) = dir.child(&entry.name) {
                let prefix = format!("{prefix}/{}", entry.name);
                self.descend(&child, &prefix, depth + 1, budget)?;
            }
        }
        Ok(())
    }
}

pub(super) fn scan(
    root: &Path,
    is_dir: bool,
    budget: &mut usize,
) -> Result<SessionScan, Rejection> {
    let mut plan = MigrationPlan {
        flavor: SourceKind::Codex,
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
        let (parent, name) = split(root)?;
        let walk = Walk {
            rollouts: vec![Found {
                rel_path: name.to_owned(),
                mtime_ns: 0,
            }],
            compressed: 0,
        };
        let nest = classify(&Dir::open(parent)?, walk, &Index::new());
        let children = nest.finish_file(&mut plan);
        return Ok(scanned(plan, children));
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

    let mut index = Index::new();
    if has(&entries, SESSION_INDEX, Entry::File)
        && let Ok(file) = dir.open_file(SESSION_INDEX)
    {
        read_session_index(file, &mut index);
    }

    let mut walk = Walk::default();
    for entry in entries.iter().filter(|entry| entry.name != SESSION_INDEX) {
        walk.take(entry, entry.name.clone());
    }
    if *budget > 0 && has(&entries, "sessions", Entry::Dir) {
        walk.descend(&dir.child("sessions")?, "sessions", 1, budget)?;
    }
    let children = classify(&dir, walk, &index).finish(&mut plan);
    Ok(scanned(plan, children))
}

fn scanned(mut plan: MigrationPlan, children: ChildMap) -> SessionScan {
    resolve_thread_workspaces(&mut plan);
    SessionScan {
        plan,
        version: VERSION.to_owned(),
        children,
    }
}

/// Reads the start of every rollout, newest first, so an exhausted budget leaves out the oldest.
fn classify(dir: &Dir, walk: Walk, index: &Index) -> Nest {
    let Walk {
        mut rollouts,
        compressed,
    } = walk;
    rollouts.sort_by(|a, b| {
        let newest = b.mtime_ns.cmp(&a.mtime_ns);
        newest.then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    let budget = ReadBudget::for_scan();
    let mut nest = Nest::new(SourceKind::Codex, MAX_PREVIEW_CODEX_SESSIONS);
    let (mut empty, mut history_base) = (0usize, 0usize);
    for found in rollouts {
        let Ok(file) = SessionFile::open(dir, &found.rel_path) else {
            nest.add_unread();
            continue;
        };
        match Rollout::read(&file, &found, &budget, index) {
            Rollout::Node {
                key,
                kind,
                has_history_base,
            } => {
                history_base += usize::from(has_history_base);
                nest.add(SessionNode {
                    key,
                    rel_path: found.rel_path,
                    mtime_ns: found.mtime_ns,
                    kind,
                });
            }
            Rollout::Empty => empty += 1,
            Rollout::Unread => nest.add_unread(),
        }
    }
    for (reason, count) in [
        ("codex_rollout_compressed", compressed),
        ("codex_history_base_ignored", history_base),
        ("codex_rollout_empty", empty),
    ] {
        if count > 0 {
            tracing::warn!(reason, count);
        }
    }
    nest
}

fn read_session_index(file: fs::File, out: &mut Index) {
    let mut reader = BufReader::new(file.take(MAX_CODEX_INDEX_BYTES as u64));
    let mut line_buf = Vec::new();
    while let Ok(Some(oversized)) =
        read_bounded_line(&mut reader, &mut line_buf, MAX_JSONL_LINE_BYTES)
    {
        if oversized {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line_buf.trim_ascii()) else {
            continue;
        };
        let text = |names: &[&str]| {
            let mut found = names
                .iter()
                .filter_map(|name| non_empty_str(value.get(name)));
            found.next()
        };
        let Some(id) = text(&["id", "session_id"]) else {
            continue;
        };
        let Some(name) = text(&["thread_name", "title", "name"]) else {
            continue;
        };
        let entry = Indexed {
            title: thread_title(name),
            updated_at: text(&["updated_at"]).map(str::to_owned),
        };
        out.insert(id.to_owned(), entry);
    }
}

pub(super) fn load_threads_turns(
    root: &Path,
    is_dir: bool,
    thread_source_paths: &[String],
    children: &ChildMap,
    max_messages_per_thread: usize,
) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
    let budget = ReadBudget::for_scan();
    let mut out = BTreeMap::new();
    if !is_dir {
        let (parent, name) = split(root)?;
        let dir = Dir::open(parent)?;
        for requested in thread_source_paths {
            if thread_key(requested)? == name {
                let file = SessionFile::open(&dir, name)?;
                let loaded = load_session(&file, name, &budget, max_messages_per_thread)?;
                out.insert(requested.clone(), loaded);
            }
        }
        return Ok(out);
    }

    let dir = Dir::open(root)?;
    for requested in thread_source_paths {
        let rel = thread_key(requested)?;
        if let Ok(file) = SessionFile::open(&dir, rel) {
            let loaded = load_session(&file, rel, &budget, max_messages_per_thread)?;
            out.insert(requested.clone(), loaded);
        }
    }
    load_trees(SourceKind::Codex, &dir, children, &RolloutFormat, &mut out);
    Ok(out)
}

/// Header and turns of one opened file, so that the folder belongs to the turns.
fn load_session(
    file: &SessionFile,
    rel_path: &str,
    budget: &ReadBudget,
    max_messages_per_thread: usize,
) -> Result<LoadedThreadTurns, Rejection> {
    let found = Found {
        rel_path: rel_path.to_owned(),
        mtime_ns: 0,
    };
    let session = match Rollout::read(file, &found, budget, &Index::new()) {
        Rollout::Node {
            kind: NodeKind::Root { thread, .. },
            ..
        } => Some(SessionHeader::from(*thread)),
        // The commit refuses a selected thread without a session as drifted.
        Rollout::Node { .. } | Rollout::Empty | Rollout::Unread => None,
    };
    let turns = newest_turns(file, MAX_JSONL_TAIL_BYTES, max_messages_per_thread)?;
    Ok(turns.into_loaded(session))
}
