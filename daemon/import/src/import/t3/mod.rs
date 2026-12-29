// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only migrator for T3 Code SQLite snapshots.

mod agents;
mod assemble;
mod config;
mod fork_db;
mod graph;
mod group;
mod plan;
mod plan_graph;
mod projects;
mod provider;
mod prs;
mod raw;
mod reader;
mod roles;
mod schema;
mod settings;
mod sqlite;
#[cfg(test)]
pub(super) mod tests;
mod threads;
mod todos;
mod turns;

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Transaction, TransactionBehavior};

use self::config::extract_t3_config;
use self::projects::read_projects;
use self::reader::Reader;
use self::schema::{Schema, version};
use self::sqlite::{OpenedSqlite, open_sqlite_readonly, sql_failed};
use self::threads::read_threads;
use self::turns::load_one_thread;
use super::snapshots::{
    Entry, Loaded, LoadedThreadTurns, MAX_RECORD_BYTES, MigrationPlan, load_bounded,
};
use super::source::SourceKind;
use super::worktree_collapse::collapse_t3_projects;
use crate::error::{Rejection, invalid};

const TABLES: [&str; 12] = [
    "projection_projects",
    "projection_threads",
    "orchestration_v2_projection_threads",
    "orchestration_v2_projection_subagents",
    "orchestration_v2_projection_provider_threads",
    "orchestration_v2_projection_provider_sessions",
    "orchestration_v2_projection_messages",
    "projection_thread_messages",
    "projection_thread_sessions",
    "provider_session_runtime",
    "projection_turns",
    "orchestration_v2_projection_runs",
];
const CORE_TABLES: [&str; 5] = [
    "projection_projects",
    "projection_threads",
    "orchestration_v2_projection_threads",
    "projection_thread_messages",
    "orchestration_v2_projection_messages",
];

pub(super) fn scan(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
) -> Result<(MigrationPlan, String), Rejection> {
    let opened = open_sqlite_readonly(root, is_dir, state_dir)?;
    let (mut plan, version) = read_preview(&opened)?;
    opened.verify_unchanged()?;

    if is_dir {
        for config in ["settings.json", "mcp.json"] {
            if opened
                .dir
                .stat(config)
                .is_some_and(|(kind, _)| kind == Entry::File)
            {
                let file = opened.dir.open_file(config)?;
                if let Loaded::Bytes(bytes) = load_bounded(file, MAX_RECORD_BYTES)? {
                    extract_t3_config(&bytes, config == "settings.json", &mut plan);
                }
            }
        }
    }
    Ok((plan, version))
}

fn read_preview(opened: &OpenedSqlite) -> Result<(MigrationPlan, String), Rejection> {
    let tx = Transaction::new_unchecked(&opened.conn, TransactionBehavior::Deferred)
        .map_err(sql_failed)?;
    let schema = Schema::load(&tx)?;
    if !CORE_TABLES.iter().any(|t| schema.has_table(t)) {
        return Err(invalid());
    }
    let ver = version(&tx, &schema)?;
    let raw_projects = read_projects(&tx, &schema)?;
    let (projects, project_remap, project_source_aliases) = collapse_t3_projects(raw_projects);
    let threads = read_threads(&Reader::new(&tx), &schema, &project_remap)?;
    let plan = MigrationPlan {
        flavor: SourceKind::T3Code,
        projects,
        threads,
        mcp_servers: Vec::new(),
        preferences: None,
        item_meta: BTreeMap::new(),
        project_source_aliases,
        markers: Vec::new(),
    };
    Ok((plan, ver))
}

#[allow(dead_code)]
pub(super) fn load_threads_turns(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    thread_source_paths: &[String],
    max_messages_per_thread: usize,
) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
    let opened = open_sqlite_readonly(root, is_dir, state_dir)?;
    let tx = Transaction::new_unchecked(&opened.conn, TransactionBehavior::Deferred)
        .map_err(sql_failed)?;
    let schema = Schema::load(&tx)?;
    if !CORE_TABLES.iter().any(|t| schema.has_table(t)) {
        return Err(invalid());
    }
    let reader = Reader::new(&tx);
    let mut out = BTreeMap::new();
    for source_path in thread_source_paths {
        let thread_id = if let Some(id) = source_path.strip_prefix("thread:") {
            id
        } else if let Some((_, id)) = source_path.rsplit_once("#thread:") {
            id
        } else {
            source_path.as_str()
        };
        let loaded = load_one_thread(&reader, &schema, thread_id, max_messages_per_thread)?;
        out.insert(source_path.clone(), loaded);
    }
    drop(tx);
    opened.verify_unchanged()?;
    Ok(out)
}
