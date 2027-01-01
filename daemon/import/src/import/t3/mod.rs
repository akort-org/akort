// SPDX-License-Identifier: AGPL-3.0-only
//! Live-safe, read-only migrator for T3 Code SQLite snapshots.

mod agents;
mod assemble;
mod databases;
mod family;
mod fork_db;
mod graph;
mod group;
mod kept;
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

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use rusqlite::{Transaction, TransactionBehavior};

pub(super) use self::agents::MAX_CHILD_TURN_BYTES;
use self::assemble::{Fork, SelectedLoader, Selection, Source, Surveyed};
pub(super) use self::assemble::{MAX_AGENTS, turn_share};
pub(super) use self::databases::Databases;
use self::family::Family;
use self::fork_db::{ForkDb, open_fork};
pub(super) use self::graph::allocate;
pub(super) use self::kept::Kept;
use self::owned::{owned_sessions, with_sessions_of};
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
use super::consistency::unread;
use super::snapshots::{
    Feed, MigrationPlan, MigrationProject, MigrationThread, OwnedSession, thread_key,
};
use super::source::SourceKind;
use super::umcode::{OVER_LIMIT, SkippedMarker};
use super::worktree_collapse::{CollapsedT3Project, collapse_t3_projects};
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

/// Gives `feed` the scan, then the selected threads, in one pass over the databases; `keep` returns what a later commit can reuse.
pub(super) fn scan(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    feed: &mut Feed<'_>,
    keep: bool,
) -> Result<Option<Kept>, Rejection> {
    let request = feed.request();
    // Refuses a malformed selection before anything is opened.
    ids_of(request.thread_source_paths)?;
    read_source(root, is_dir, state_dir, |reading, cx| {
        let version = version(reading.tx, cx.schema)?;
        let projects = Projects::read(reading, cx)?;
        let candidates = read_candidates(cx, &projects.remap)?;
        #[cfg(any(test, feature = "test-support"))]
        super::source::hooks::record_t3_read(root, "survey");
        let surveyed = Surveyed::read(cx, candidates)?;
        if request.thread_source_paths.is_empty() {
            surveyed.report_cuts(cx);
        }
        let listing = surveyed.listing();
        let mut markers = Vec::new();
        if !cx.family.is_complete() {
            markers.push(family_marker());
        }
        if listing.left > 0 {
            let (root, left) = (root.to_str().ok_or_else(invalid)?, listing.left);
            markers.push(SkippedMarker {
                source_path: format!("{root}{OVER_LIMIT}{left}"),
                item_kind: "notice",
                title: format!("{left} or more threads were over an import limit and left out"),
            });
        }
        // The digest covers this marker, so a role lookup that fails in the load must not add it.
        if listing.fork_failed {
            markers.push(fork_marker());
        }
        let found = Found {
            threads: listing.threads,
            sessions: owned_sessions(cx),
            markers: markers.clone(),
        };
        let plan = plan(reading, is_dir, projects, found);
        reading.verify_unchanged()?;
        let paths = feed.scanned(plan, &version)?;
        if !paths.is_empty() {
            let mut loader = surveyed.loader(cx, &selection(feed, &paths)?);
            feed_threads(reading, cx, &mut loader, feed, &paths, false)?;
        } else if keep {
            let databases = reading.databases(root, is_dir);
            return Ok(Kept::new(cx, surveyed, markers, version, databases));
        }
        Ok(None)
    })
}

/// What became of a commit that tried to use a kept scan.
pub(super) enum Reuse {
    Done,
    /// The source is not the one of the scan, for this reason; nothing was handed over.
    Mismatch(&'static str),
}

/// Like `scan` for a kept survey: reads the selected threads, projects and settings again, but adds no new agents.
pub(super) fn load_kept(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    kept: &Kept,
    sessions: Vec<OwnedSession>,
    feed: &mut Feed<'_>,
) -> Result<Reuse, Rejection> {
    let selected = ids_of(feed.request().thread_source_paths)?;
    open_source(root, is_dir, state_dir, Reads::Selected, |reading, cx| {
        let version = version(reading.tx, cx.schema)?;
        let databases = reading.databases(root, is_dir);
        if let Some(cause) = kept.mismatch(cx, &version, databases) {
            return Ok(Reuse::Mismatch(cause));
        }
        let projects = Projects::read(reading, cx)?;
        let found = Found {
            threads: kept.threads(cx, &selected, &projects.remap)?,
            sessions: with_sessions_of(cx, &selected, sessions).map_err(|_| unread())?,
            markers: kept.markers.clone(),
        };
        let plan = plan(reading, is_dir, projects, found);
        reading.verify_unchanged()?;
        let paths = feed.scanned(plan, &version)?;
        if !paths.is_empty() {
            let mut loader = kept.surveyed.loader(cx, &selection(feed, &paths)?);
            loader.reread_agents();
            feed_threads(reading, cx, &mut loader, feed, &paths, !kept.had_failures)?;
        }
        Ok(Reuse::Done)
    })
}

struct Projects {
    projects: Vec<MigrationProject>,
    remap: HashMap<String, CollapsedT3Project>,
    folders: Vec<String>,
}

impl Projects {
    fn read(reading: &Reading<'_>, cx: &Source<'_>) -> Result<Self, Rejection> {
        let raw = read_projects(reading.tx, cx.schema)?;
        let named = raw.iter().flat_map(|project| &project.folders);
        let folders = named.cloned().collect();
        let (projects, remap) = collapse_t3_projects(raw);
        Ok(Self {
            projects,
            remap,
            folders,
        })
    }
}

/// What a survey found, of this read or of a kept scan.
struct Found {
    threads: Vec<MigrationThread>,
    sessions: Vec<OwnedSession>,
    markers: Vec<SkippedMarker>,
}

fn plan(reading: &Reading<'_>, is_dir: bool, projects: Projects, found: Found) -> MigrationPlan {
    let mut plan = MigrationPlan {
        flavor: SourceKind::T3Code,
        projects: projects.projects,
        threads: found.threads,
        mcp_servers: Vec::new(),
        preferences: None,
        item_meta: BTreeMap::new(),
        markers: found.markers,
        folders: projects.folders,
        owned_sessions: found.sessions,
        managed_paths: Vec::new(),
    };
    let fork = fork_marker();
    if reading.fork_unopened && !plan.markers.contains(&fork) {
        plan.markers.push(fork);
    }
    if is_dir {
        settings::read_settings(&reading.opened.dir, &projects.remap, &mut plan);
    }
    plan
}

fn selection<'p>(feed: &Feed<'_>, paths: &'p [String]) -> Result<Selection<'p>, Rejection> {
    Ok(Selection {
        ids: ids_of(paths)?,
        max_messages: feed.request().max_messages_per_thread,
    })
}

/// Loads `paths`; `refuses_unread` is set when the preview could not have shown a failed read of the main database.
fn feed_threads(
    reading: &Reading<'_>,
    cx: &Source<'_>,
    loader: &mut SelectedLoader<'_>,
    feed: &mut Feed<'_>,
    paths: &[String],
    refuses_unread: bool,
) -> Result<(), Rejection> {
    let fed = feed.threads(paths, &mut |path| loader.load(thread_key(path)?), |batch| {
        reading.verify_unchanged()?;
        if refuses_unread && cx.main.is_unreadable() {
            return Err(unread());
        }
        if reading.is_fork_unread(cx) {
            // The commit compares the notices with what the preview showed.
            for turns in batch.turns.values_mut() {
                turns.notices.push(fork_marker());
            }
        }
        Ok(())
    });
    loader.warn();
    fed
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

    fn databases(&self, root: &Path, is_dir: bool) -> Databases {
        Databases::opened(root, is_dir, self.opened, self.fork)
    }

    /// Like `fork_unopened`, or a read of it failed so far.
    fn is_fork_unread(&self, cx: &Source<'_>) -> bool {
        let fork = cx.fork.as_ref();
        self.fork_unopened || fork.is_some_and(|fork| fork.reader.failed_any())
    }
}

/// How much of a source is read before its threads are loaded.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reads {
    Everything,
    /// Single threads by id; the family in `Source` is empty and must not be asked.
    Selected,
}

/// `open_source` for a scan.
fn read_source<T>(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    read: impl FnOnce(&Reading<'_>, &Source<'_>) -> Result<T, Rejection>,
) -> Result<T, Rejection> {
    open_source(root, is_dir, state_dir, Reads::Everything, read)
}

/// Opens both databases and runs `read` inside one read transaction on each; they must be the same after it.
fn open_source<T>(
    root: &Path,
    is_dir: bool,
    state_dir: &Path,
    reads: Reads,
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
    if reads == Reads::Everything {
        warm::warm(&opened, &tx, &schema);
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
    let family = match reads {
        Reads::Everything => {
            #[cfg(any(test, feature = "test-support"))]
            super::source::hooks::record_t3_read(root, "family");
            Family::read(&main, &schema, fork_view.as_ref())
        }
        Reads::Selected => Family::default(),
    };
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
