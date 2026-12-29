// SPDX-License-Identifier: AGPL-3.0-only
//! Reads the thread and subagent rows of one root group.
#![allow(dead_code)]

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use rusqlite::Row;

use super::raw::{RawGroup, RawSub, RawThread, Relation, SourceStatus};
use super::reader::{Query, ReadError, Reader, warn_ids_too_long};
use super::schema::Schema;
use super::threads::bounds::{Losses, TITLE_BYTES, whole_sql, window_sql};
use super::threads::sql::{
    V2_THREADS, clip_sql, column, id_columns, payload_text, relation_sql, unset_sql, warn_capped,
};

const SUBAGENTS: &str = "orchestration_v2_projection_subagents";
const MAX_GROUP_THREADS: usize = 5_000;
const MAX_THREAD_SUBS: usize = 2_000;
const WORKTREE_BYTES: usize = 1_024;
const TIME_BYTES: usize = 64;

/// Reads groups for one scan; forks of one root share a single read.
pub(super) struct Groups<'r> {
    main: &'r Reader<'r>,
    schema: &'r Schema,
    indexed: HashMap<String, Rc<RawGroup>>,
    root_index_missing: bool,
}

impl<'r> Groups<'r> {
    pub(super) fn new(main: &'r Reader<'r>, schema: &'r Schema) -> Self {
        Self {
            main,
            schema,
            indexed: HashMap::new(),
            root_index_missing: false,
        }
    }

    /// One thread and the root of its group; None when V2 has no such row.
    pub(super) fn find(&self, id: &str) -> Result<Option<(RawThread, String)>, ReadError> {
        if !self.schema.has_table(V2_THREADS) {
            return Ok(None);
        }
        let mut walk = Walk::new(self.main, self.schema, RawGroup::default());
        let found = walk.fetch(id, None)?;
        warn_ids_too_long("group_thread", walk.long_threads);
        walk.losses.warn("group_thread");
        Ok(found.map(|(thread, root)| {
            let root = root.unwrap_or_else(|| thread.id.clone());
            (thread, root)
        }))
    }

    /// Every row needed for the tree of `top`; `unread` is set when some could not be read.
    pub(super) fn read(&mut self, group_root: &str, top: &str) -> Rc<RawGroup> {
        if !self.schema.has_table(V2_THREADS) {
            return Rc::default();
        }
        if !self.root_index_missing && !self.indexed.contains_key(group_root) {
            let mut walk = Walk::new(self.main, self.schema, RawGroup::default());
            match walk.load_group(group_root) {
                Err(ReadError::NoIndex(query)) => {
                    self.root_index_missing = true;
                    tracing::warn!(reason = "umcode_root_index_missing", query);
                }
                loaded => {
                    let read = loaded.and_then(|()| walk.run(group_root));
                    self.indexed
                        .insert(group_root.to_owned(), Rc::new(walk.finish(read)));
                }
            }
        }
        let start = match self.indexed.get(group_root) {
            Some(group) if group.unread || group.threads.iter().any(|t| t.id == top) => {
                return Rc::clone(group);
            }
            Some(group) => RawGroup::clone(group),
            None => RawGroup::default(),
        };
        let mut walk = Walk::new(self.main, self.schema, start);
        let read = walk.run(top);
        Rc::new(walk.finish(read))
    }
}

/// Follows subagent rows breadth first; every thread is read once, even on a cycle.
struct Walk<'r> {
    main: &'r Reader<'r>,
    schema: &'r Schema,
    group: RawGroup,
    known: HashSet<String>,
    queue: VecDeque<String>,
    group_cut: bool,
    dropped_threads: usize,
    dropped_subs: usize,
    long_threads: usize,
    long_subs: usize,
    losses: Losses,
}

impl<'r> Walk<'r> {
    fn new(main: &'r Reader<'r>, schema: &'r Schema, group: RawGroup) -> Self {
        Self {
            main,
            schema,
            known: group.threads.iter().map(|t| t.id.clone()).collect(),
            group,
            queue: VecDeque::new(),
            group_cut: false,
            dropped_threads: 0,
            dropped_subs: 0,
            long_threads: 0,
            long_subs: 0,
            losses: Losses::default(),
        }
    }

    /// Reads all threads that name `group_root` as their root, through the root index.
    fn load_group(&mut self, group_root: &str) -> Result<(), ReadError> {
        // The WHERE term must match the expression of the root index literally.
        let sql = format!(
            "SELECT {columns} FROM {V2_THREADS}
             WHERE CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.rootThreadId') END = ?1
             LIMIT {limit}",
            columns = thread_columns(self.schema),
            limit = MAX_GROUP_THREADS + 1,
        );
        let query = Query {
            name: "group_threads",
            sql: &sql,
        };
        let mut rows = self.main.rows(query, &[&group_root], |row| {
            thread_row(row, None, &self.losses)
        })?;
        self.group_cut = rows.len() > MAX_GROUP_THREADS;
        rows.truncate(MAX_GROUP_THREADS);
        for row in rows {
            let Some((thread, _)) = row else {
                self.long_threads += 1;
                continue;
            };
            self.known.insert(thread.id.clone());
            self.queue.push_back(thread.id.clone());
            self.group.threads.push(thread);
        }
        Ok(())
    }

    fn run(&mut self, start: &str) -> Result<(), ReadError> {
        self.visit(start, None)?;
        while let Some(id) = self.queue.pop_front() {
            for sub in self.subs(&id)? {
                let child = sub.child_thread.clone();
                self.group.subs.push(sub);
                if let Some(child) = child {
                    self.visit(&child, Some(&id))?;
                }
            }
        }
        Ok(())
    }

    fn visit(&mut self, id: &str, named_by: Option<&str>) -> Result<(), ReadError> {
        if !self.known.insert(id.to_owned()) {
            return Ok(());
        }
        if named_by.is_some() && self.group.threads.len() >= MAX_GROUP_THREADS {
            self.dropped_threads += 1;
            return Ok(());
        }
        if let Some((thread, _)) = self.fetch(id, named_by)? {
            self.group.threads.push(thread);
            self.queue.push_back(id.to_owned());
        }
        Ok(())
    }

    fn fetch(
        &mut self,
        id: &str,
        named_by: Option<&str>,
    ) -> Result<Option<(RawThread, Option<String>)>, ReadError> {
        let sql = format!(
            "SELECT {} FROM {V2_THREADS} WHERE thread_id = ?1",
            thread_columns(self.schema)
        );
        let query = Query {
            name: "group_thread",
            sql: &sql,
        };
        let row = self
            .main
            .one(query, &[&id], |row| thread_row(row, named_by, &self.losses))?;
        self.long_threads += usize::from(matches!(row, Some(None)));
        Ok(row.flatten())
    }

    fn subs(&mut self, thread_id: &str) -> Result<Vec<RawSub>, ReadError> {
        if !self.schema.has_table(SUBAGENTS) {
            return Ok(Vec::new());
        }
        let ([id, child], too_long) = id_columns([
            "subagent_id".to_owned(),
            column(self.schema, SUBAGENTS, "child_thread_id"),
        ]);
        let time = |name: &str| whole_sql(&column(self.schema, SUBAGENTS, name), TIME_BYTES);
        let sql = format!(
            "SELECT {too_long}, {id}, {child}, {status}, {started}, {updated}
             FROM {SUBAGENTS} WHERE thread_id = ?1 ORDER BY {order}subagent_id LIMIT {limit}",
            status = clip_sql(&self.schema.text(SUBAGENTS, "status"), 64),
            started = time("started_at"),
            updated = time("updated_at"),
            order = if self.schema.has(SUBAGENTS, "started_at") {
                "started_at, "
            } else {
                ""
            },
            limit = MAX_THREAD_SUBS + 1,
        );
        let query = Query {
            name: "thread_subagents",
            sql: &sql,
        };
        let mut rows = self.main.rows(query, &[&thread_id], |row| {
            if row.get::<_, bool>(0)? {
                return Ok(None);
            }
            Ok(Some(RawSub {
                id: row.get(1)?,
                parent_thread: thread_id.to_owned(),
                child_thread: row
                    .get::<_, Option<String>>(2)?
                    .filter(|child| !child.is_empty()),
                status: source_status(row.get::<_, Option<String>>(3)?.as_deref()),
                started_at: row.get(4)?,
                updated_at: row.get::<_, Option<String>>(5)?.unwrap_or_default(),
            }))
        })?;
        if rows.len() > MAX_THREAD_SUBS {
            rows.truncate(MAX_THREAD_SUBS);
            self.dropped_subs += 1;
        }
        let read = rows.len();
        let subs: Vec<RawSub> = rows.into_iter().flatten().collect();
        self.long_subs += read - subs.len();
        Ok(subs)
    }

    fn finish(mut self, read: Result<(), ReadError>) -> RawGroup {
        // The reader has already warned about the refused, failed or unaffordable statement.
        self.group.unread |= read.is_err();
        for (query, dropped, kept) in [
            (
                "group_threads",
                self.dropped_threads.max(usize::from(self.group_cut)),
                self.group.threads.len(),
            ),
            ("thread_subagents", self.dropped_subs, self.group.subs.len()),
        ] {
            if dropped > 0 {
                warn_capped("umcode_tree_rows_capped", query, kept + dropped, kept);
            }
        }
        warn_ids_too_long("group_threads", self.long_threads);
        warn_ids_too_long("thread_subagents", self.long_subs);
        self.losses.warn("group_threads");
        self.group
    }
}

/// The columns `thread_row` reads, in its order.
fn thread_columns(schema: &Schema) -> String {
    const T: &str = V2_THREADS;
    let ([id, provider_thread, parent, instance, root], too_long) = id_columns([
        "thread_id".to_owned(),
        column(schema, T, "active_provider_thread_id"),
        payload_text("$.lineage.parentThreadId"),
        payload_text("$.modelSelection.instanceId"),
        payload_text("$.lineage.rootThreadId"),
    ]);
    let ([model], long_model) = id_columns([payload_text("$.modelSelection.model")]);
    [
        too_long,
        id,
        window_sql(&column(schema, T, "title"), TITLE_BYTES),
        provider_thread,
        whole_sql(&column(schema, T, "updated_at"), TIME_BYTES),
        format!("NOT {}", unset_sql(&column(schema, T, "deleted_at"))),
        relation_sql(),
        parent,
        window_sql(&payload_text("$.worktreePath"), WORKTREE_BYTES),
        model,
        instance,
        "CASE WHEN json_valid(payload_json) THEN json_array_length(payload_json, '$.pullRequests') > 0
           OR (json_type(payload_json, '$.pullRequests') IS NULL AND json_type(payload_json, '$.linkedPullRequest') = 'object') END"
            .to_owned(),
        root,
        long_model,
    ]
    .join(", ")
}

/// A thread and its recorded root, or None when it holds an over-long id.
fn thread_row(
    row: &Row<'_>,
    named_by: Option<&str>,
    losses: &Losses,
) -> rusqlite::Result<Option<(RawThread, Option<String>)>> {
    if row.get::<_, bool>(0)? {
        return Ok(None);
    }
    losses.names(row, 13)?;
    let mut parent: Option<String> = row.get(7)?;
    let relation = match row.get::<_, Option<String>>(6)?.as_deref() {
        Some("fork") => Relation::Fork,
        Some("side_chat") => Relation::SideChat,
        Some("subagent") => Relation::Subagent,
        // Without a usable lineage, the subagent row that names the thread is its parent link.
        None if named_by.is_some() => {
            parent = named_by.map(str::to_owned);
            Relation::Subagent
        }
        _ => Relation::Top,
    };
    let thread = RawThread {
        id: row.get(1)?,
        title: losses.title(row, 2)?.unwrap_or_default(),
        provider_thread: row.get(3)?,
        updated_at: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        deleted: row.get(5)?,
        relation,
        parent,
        worktree: losses.text(row, 8, WORKTREE_BYTES)?,
        model: row.get(9)?,
        instance: row.get(10)?,
        has_pr_links: row.get::<_, Option<bool>>(11)?.unwrap_or(false),
    };
    let root = row
        .get::<_, Option<String>>(12)?
        .filter(|root| !root.trim().is_empty());
    Ok(Some((thread, root)))
}

fn source_status(raw: Option<&str>) -> SourceStatus {
    match raw {
        Some("idle") => SourceStatus::Idle,
        Some("pending") => SourceStatus::Pending,
        Some("running") => SourceStatus::Running,
        Some("waiting") => SourceStatus::Waiting,
        Some("completed") => SourceStatus::Completed,
        Some("failed") => SourceStatus::Failed,
        Some("cancelled") => SourceStatus::Cancelled,
        Some("interrupted") => SourceStatus::Interrupted,
        _ => SourceStatus::Unknown,
    }
}
