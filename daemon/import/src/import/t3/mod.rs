// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only migrator for T3 Code SQLite snapshots.

mod agents;
mod assemble;
mod family;
mod fork_db;
mod graph;
mod group;
mod owned;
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

pub(super) use self::agents::MAX_CHILD_TURN_BYTES;
use self::assemble::{Fork, Selection, Source, list, list_and_load};
pub(super) use self::assemble::{MAX_AGENTS, turn_share};
use self::family::Family;
use self::fork_db::{ForkDb, open_fork};
pub(super) use self::graph::allocate;
use self::owned::owned_sessions;
use self::projects::read_projects;
use self::reader::Reader;
pub(super) use self::roles::{FALLBACK as FALLBACK_ROLE, role_key};
use self::schema::{Schema, version};
use self::sqlite::{OpenedSqlite, open_sqlite_readonly, sql_failed};
pub(super) use self::threads::bounds::shown;
use self::threads::read_candidates;
use self::threads::sql::V2_THREADS;
pub(super) use self::threads::{messages_text, shown_count};
pub(super) use self::turns::bounded_turn;
use super::snapshots::{LoadedThreadTurns, MigrationPlan, thread_key};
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
    "orchestration_v2_projection_provider_session_bindings",
    "orchestration_v2_projection_messages",
    "projection_thread_messages",
    "projection_thread_sessions",
    "provider_session_runtime",
    "projection_thread_pull_requests",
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

pub(super) struct Scanned {
    pub plan: MigrationPlan,
    pub version: String,
    /// One entry per selected path.
    pub loaded: BTreeMap<String, LoadedThreadTurns>,
}

/// Lists every thread and loads the selected ones in one pass over the databases.
pub(super) fn scan(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    thread_source_paths: &[String],
    max_messages_per_thread: usize,
) -> Result<Scanned, Rejection> {
    let selection = select(thread_source_paths, max_messages_per_thread)?;
    let read = read_source(root, is_dir, state_dir, |tx, cx| {
        let version = version(tx, cx.schema)?;
        let raw_projects = read_projects(tx, cx.schema)?;
        let named = raw_projects.iter().flat_map(|project| &project.folders);
        let folders = named.cloned().collect();
        let (projects, project_remap) = collapse_t3_projects(raw_projects);
        let candidates = read_candidates(cx, &project_remap)?;
        let (listing, loaded) = if selection.ids.is_empty() {
            (list(cx, candidates)?, Vec::new())
        } else {
            list_and_load(cx, candidates, &selection)?
        };
        let mut plan = MigrationPlan {
            flavor: SourceKind::T3Code,
            projects,
            threads: listing.threads,
            mcp_servers: Vec::new(),
            preferences: None,
            item_meta: BTreeMap::new(),
            markers: Vec::new(),
            folders,
            owned_sessions: owned_sessions(cx),
            managed_paths: Vec::new(),
        };
        if !cx.family.is_complete() {
            plan.markers.push(family_marker());
        }
        let left = (listing.left, listing.fork_failed);
        Ok((plan, project_remap, left, loaded, version))
    })?;
    let (mut plan, project_remap, (left, fork_failed), loaded, version) = read.out;
    let opened = read.opened;
    if left > 0 {
        let root = root.to_str().ok_or_else(invalid)?;
        plan.markers.push(SkippedMarker {
            source_path: format!("{root}{OVER_LIMIT}{left}"),
            item_kind: "notice",
            title: format!("{left} or more threads were over an import limit and left out"),
        });
    }
    // The digest covers this marker, so a role lookup that failed in the load must not add it.
    if read.fork_unopened || fork_failed {
        plan.markers.push(fork_marker());
    }

    if is_dir {
        settings::read_settings(&opened.dir, &project_remap, &mut plan);
    }
    Ok(Scanned {
        plan,
        version,
        loaded: by_path(thread_source_paths, loaded, read.fork_unread),
    })
}

fn select(thread_source_paths: &[String], max_messages: usize) -> Result<Selection<'_>, Rejection> {
    let ids = thread_source_paths.iter().map(|path| thread_key(path));
    Ok(Selection {
        ids: ids.collect::<Result<_, _>>()?,
        max_messages,
    })
}

/// The commit compares the notices with what the preview showed.
fn by_path(
    thread_source_paths: &[String],
    mut loaded: Vec<LoadedThreadTurns>,
    fork_unread: bool,
) -> BTreeMap<String, LoadedThreadTurns> {
    if fork_unread {
        for turns in &mut loaded {
            turns.notices.push(fork_marker());
        }
    }
    thread_source_paths.iter().cloned().zip(loaded).collect()
}

fn fork_marker() -> SkippedMarker {
    SkippedMarker {
        source_path: "notice:umcode_fork".to_owned(),
        item_kind: "notice",
        title: "Umcode plan, todos and roles could not be read".to_owned(),
    }
}

fn family_marker() -> SkippedMarker {
    SkippedMarker {
        source_path: "notice:umcode_family".to_owned(),
        item_kind: "notice",
        title: "Some Umcode subagent links could not be read; threads that may be subagents were left out"
            .to_owned(),
    }
}

struct ReadSource<T> {
    opened: OpenedSqlite,
    out: T,
    /// The fork database exists or may exist, but could not be opened.
    fork_unopened: bool,
    /// Like `fork_unopened`, or a read of it failed.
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
    let fork_view = fork_reader.as_ref().map(|(reader, shape)| Fork {
        reader,
        shape: *shape,
    });
    let family = Family::read(&main, &schema, fork_view.as_ref());
    let cx = Source {
        main: &main,
        schema: &schema,
        fork: fork_view,
        family: &family,
    };
    let out = read(&tx, &cx)?;

    let no_state_dir = !is_dir && schema.has_table(V2_THREADS);
    if no_state_dir {
        tracing::warn!(reason = "umcode_no_state_dir");
    }
    let fork_unopened = no_state_dir || matches!(fork, ForkDb::Unreadable);
    let fork_unread = fork_unopened || fork_reader.is_some_and(|(reader, _)| reader.failed_any());
    drop(main);
    drop(tx);
    opened.verify_unchanged()?;
    if let ForkDb::Ready(fork) = &fork {
        fork.sqlite.verify_unchanged()?;
    }
    Ok(ReadSource {
        opened,
        out,
        fork_unopened,
        fork_unread,
    })
}
