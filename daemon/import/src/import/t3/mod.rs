// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only migrator for T3 Code SQLite snapshots.

mod agents;
mod assemble;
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
mod report;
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

use self::assemble::{Fork, Source, list, load_all};
use self::fork_db::{ForkDb, open_fork};
use self::projects::read_projects;
use self::reader::Reader;
use self::schema::{Schema, version};
use self::sqlite::{OpenedSqlite, open_sqlite_readonly, sql_failed};
pub(super) use self::threads::bounds::shown;
use self::threads::read_candidates;
use self::threads::sql::V2_THREADS;
pub(super) use self::threads::{messages_text, shown_count};
use super::snapshots::{LoadedThreadTurns, MigrationPlan};
use super::source::SourceKind;
use super::umcode::{OVER_LIMIT, SkippedMarker};
use super::worktree_collapse::collapse_t3_projects;
use crate::error::{Rejection, invalid};

const TABLES: [&str; 14] = [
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
    "projection_thread_pull_requests",
    "projection_turns",
    "orchestration_v2_projection_runs",
    "orchestration_v2_projection_plans",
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
    let read = read_source(root, is_dir, state_dir, |tx, cx| {
        let version = version(tx, cx.schema)?;
        let raw_projects = read_projects(tx, cx.schema)?;
        let (projects, project_remap, project_source_aliases) = collapse_t3_projects(raw_projects);
        let listing = list(cx, read_candidates(cx.main, cx.schema, &project_remap)?);
        let plan = MigrationPlan {
            flavor: SourceKind::T3Code,
            projects,
            threads: listing.threads,
            mcp_servers: Vec::new(),
            preferences: None,
            item_meta: BTreeMap::new(),
            project_source_aliases,
            markers: Vec::new(),
        };
        Ok((plan, listing.left, version))
    })?;
    let (mut plan, left, version) = read.out;
    let opened = read.opened;
    if left > 0 {
        let root = root.to_str().ok_or_else(invalid)?;
        plan.markers.push(SkippedMarker {
            source_path: format!("{root}{OVER_LIMIT}{left}"),
            item_kind: "notice",
            title: format!("{left} or more threads were over an import limit and left out"),
        });
    }
    if read.fork_unread {
        plan.markers.push(fork_marker());
    }

    if is_dir {
        settings::read_settings(&opened.dir, &mut plan);
    }
    Ok((plan, version))
}

fn fork_marker() -> SkippedMarker {
    SkippedMarker {
        source_path: "notice:umcode_fork".to_owned(),
        item_kind: "notice",
        title: "Umcode plan, todos and roles could not be read".to_owned(),
    }
}

struct ReadSource<T> {
    opened: OpenedSqlite,
    out: T,
    /// The fork database exists or may exist, but not all of it could be read.
    fork_unread: bool,
}

/// Opens both databases and runs `read` inside one read transaction on each.
fn read_source<T>(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    read: impl FnOnce(&Transaction<'_>, &Source<'_>) -> Result<T, Rejection>,
) -> Result<ReadSource<T>, Rejection> {
    let opened = open_sqlite_readonly(root, is_dir, state_dir)?;
    let fork = if is_dir {
        open_fork(&opened.dir, state_dir)?
    } else {
        ForkDb::Absent
    };
    let tx = Transaction::new_unchecked(&opened.conn, TransactionBehavior::Deferred)
        .map_err(sql_failed)?;
    let schema = Schema::load(&tx)?;
    if !CORE_TABLES.iter().any(|t| schema.has_table(t)) {
        return Err(invalid());
    }
    let main = Reader::new(&tx);
    // The fork connection is still in the read transaction that probed its shape.
    let fork_reader = match &fork {
        ForkDb::Ready(fork) => Some((Reader::beside(&fork.sqlite.conn, &main), fork.shape)),
        ForkDb::Absent | ForkDb::Unreadable => None,
    };
    let cx = Source {
        main: &main,
        schema: &schema,
        fork: fork_reader.as_ref().map(|(reader, shape)| Fork {
            reader,
            shape: *shape,
        }),
    };
    let out = read(&tx, &cx)?;

    let no_state_dir = !is_dir && schema.has_table(V2_THREADS);
    if no_state_dir {
        tracing::warn!(reason = "umcode_no_state_dir");
    }
    let fork_unread = no_state_dir
        || matches!(fork, ForkDb::Unreadable)
        || fork_reader.is_some_and(|(reader, _)| reader.failed_any());
    drop(main);
    drop(tx);
    opened.verify_unchanged()?;
    if let ForkDb::Ready(fork) = &fork {
        fork.sqlite.verify_unchanged()?;
    }
    Ok(ReadSource {
        opened,
        out,
        fork_unread,
    })
}

pub(super) fn load_threads_turns(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    thread_source_paths: &[String],
    max_messages_per_thread: usize,
) -> Result<BTreeMap<String, LoadedThreadTurns>, Rejection> {
    let ids: Vec<&str> = thread_source_paths
        .iter()
        .map(|path| match path.strip_prefix("thread:") {
            Some(id) => id,
            None => path
                .rsplit_once("#thread:")
                .map_or(path.as_str(), |(_, id)| id),
        })
        .collect();
    let mut read = read_source(root, is_dir, state_dir, |tx, cx| {
        let (_, project_remap, _) = collapse_t3_projects(read_projects(tx, cx.schema)?);
        let candidates = read_candidates(cx.main, cx.schema, &project_remap)?;
        load_all(cx, candidates, &ids, max_messages_per_thread)
    })?;
    if read.fork_unread {
        // The commit compares this with what the preview showed.
        let snapshots = read
            .out
            .iter_mut()
            .filter_map(|turns| turns.snapshot.as_mut());
        snapshots.for_each(|snapshot| snapshot.notices.push(fork_marker()));
    }
    let paths = thread_source_paths.iter().cloned();
    Ok(paths.zip(read.out).collect())
}
