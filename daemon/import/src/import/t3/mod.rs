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
mod warm;

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::{Transaction, TransactionBehavior};

pub(super) use self::agents::MAX_CHILD_TURN_BYTES;
use self::assemble::{Fork, Selection, Source, Surveyed};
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
use super::snapshots::{Feed, MigrationPlan, thread_key};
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

/// Gives `feed` the scan, then the selected threads, in one pass over the databases.
pub(super) fn scan(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    feed: &mut Feed<'_>,
) -> Result<(), Rejection> {
    let request = feed.request();
    // Refuses a malformed selection before anything is opened.
    ids_of(request.thread_source_paths)?;
    read_source(root, is_dir, state_dir, |reading, cx| {
        let version = version(reading.tx, cx.schema)?;
        let raw_projects = read_projects(reading.tx, cx.schema)?;
        let named = raw_projects.iter().flat_map(|project| &project.folders);
        let folders = named.cloned().collect();
        let (projects, project_remap) = collapse_t3_projects(raw_projects);
        let candidates = read_candidates(cx, &project_remap)?;
        let surveyed = Surveyed::read(cx, candidates)?;
        if request.thread_source_paths.is_empty() {
            surveyed.report_cuts(cx);
        }
        let listing = surveyed.listing();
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
        if listing.left > 0 {
            let (root, left) = (root.to_str().ok_or_else(invalid)?, listing.left);
            plan.markers.push(SkippedMarker {
                source_path: format!("{root}{OVER_LIMIT}{left}"),
                item_kind: "notice",
                title: format!("{left} or more threads were over an import limit and left out"),
            });
        }
        // The digest covers this marker, so a role lookup that fails in the load must not add it.
        if reading.fork_unopened || listing.fork_failed {
            plan.markers.push(fork_marker());
        }
        if is_dir {
            settings::read_settings(&reading.opened.dir, &project_remap, &mut plan);
        }

        reading.verify_unchanged()?;
        let paths = feed.scanned(plan, &version)?;
        if paths.is_empty() {
            return Ok(());
        }
        let selection = Selection {
            ids: ids_of(&paths)?,
            max_messages: request.max_messages_per_thread,
        };
        let mut loader = surveyed.loader(cx, &selection);
        let fed = feed.threads(
            &paths,
            &mut |path| loader.load(thread_key(path)?).map(Some),
            |batch| {
                reading.verify_unchanged()?;
                if reading.is_fork_unread(cx) {
                    // The commit compares the notices with what the preview showed.
                    for turns in batch.turns.values_mut() {
                        turns.notices.push(fork_marker());
                    }
                }
                Ok(())
            },
        );
        loader.warn();
        fed
    })
}

fn ids_of(thread_source_paths: &[String]) -> Result<Vec<&str>, Rejection> {
    let paths = thread_source_paths.iter();
    paths.map(|path| thread_key(path)).collect()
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

/// Both databases while their read transactions are open.
struct Reading<'r> {
    tx: &'r Transaction<'r>,
    opened: &'r OpenedSqlite,
    fork: &'r ForkDb,
    /// The fork database exists or may exist, but could not be opened.
    fork_unopened: bool,
}

impl Reading<'_> {
    fn verify_unchanged(&self) -> Result<(), Rejection> {
        self.opened.verify_unchanged()?;
        if let ForkDb::Ready(fork) = self.fork {
            fork.sqlite.verify_unchanged()?;
        }
        Ok(())
    }

    /// Like `fork_unopened`, or a read of it failed so far.
    fn is_fork_unread(&self, cx: &Source<'_>) -> bool {
        let fork = cx.fork.as_ref();
        self.fork_unopened || fork.is_some_and(|fork| fork.reader.failed_any())
    }
}

/// Opens both databases and runs `read` inside one read transaction on each; they must be the same after it.
fn read_source<T>(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    read: impl FnOnce(&Reading<'_>, &Source<'_>) -> Result<T, Rejection>,
) -> Result<T, Rejection> {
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
    warm::warm(&opened, &tx, &schema);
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
    let no_state_dir = !is_dir && schema.has_table(V2_THREADS);
    if no_state_dir {
        tracing::warn!(reason = "umcode_no_state_dir");
    }
    let reading = Reading {
        tx: &tx,
        opened: &opened,
        fork: &fork,
        fork_unopened: no_state_dir || matches!(fork, ForkDb::Unreadable),
    };
    let out = read(&reading, &cx)?;
    reading.verify_unchanged()?;
    Ok(out)
}
