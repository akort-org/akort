// SPDX-License-Identifier: AGPL-3.0-only
//! Reads the thread and subagent rows below one top-level thread.

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use rusqlite::Row;

use super::assemble::Source;
use super::family::{Kin, RowSource};
use super::graph::latest_subs;
use super::provider::name;
use super::prs::V1_PRS;
use super::raw::{AgentSource, KeptAgent, RawGroup, RawSub, RawThread, Relation, SourceStatus};
use super::reader::{MAX_ID_BYTES, Query, ReadError};
use super::schema::Schema;
use super::threads::bounds::{Losses, TITLE_BYTES, whole_sql, window_sql};
use super::threads::sql::{
    V2_THREADS, clip_sql, column, id_columns, is_object_sql, json_text, payload_text,
};

const V1_THREADS: &str = "projection_threads";
const SUBAGENTS: &str = "orchestration_v2_projection_subagents";
/// Every table that can hold a thread.
const THREAD_TABLES: [&str; 4] = [
    V2_THREADS,
    V1_THREADS,
    "orchestration_v2_projection_messages",
    "projection_thread_messages",
];
const MAX_GROUP_THREADS: usize = 5_000;
const MAX_THREAD_SUBS: usize = 2_000;
const MAX_LIVE_SUB_PARENTS: usize = 10_000;
const WORKTREE_BYTES: usize = 1_024;
const TIME_BYTES: usize = 64;

/// Reads the rows of the threads that the family index puts below each top-level thread.
pub(super) struct Groups<'c> {
    cx: &'c Source<'c>,
    v2_thread: String,
    v1_thread: String,
    /// None when the source has no subagent table.
    subs: Option<String>,
    /// Parent thread ids that have at least one live subagent row; None queries every kin.
    live_parents: Option<HashSet<String>>,
}

impl<'c> Groups<'c> {
    pub(super) fn new(cx: &'c Source<'c>) -> Self {
        let schema = cx.schema;
        let subs = schema.has_table(SUBAGENTS).then(|| subs_sql(schema));
        let live_parents = subs.as_ref().and_then(|_| read_live_subagent_parents(cx));
        Self {
            cx,
            v2_thread: v2_thread_sql(schema),
            v1_thread: v1_thread_sql(schema),
            subs,
            live_parents,
        }
    }

    /// Every row needed for the tree of `top`; `unread` is set when some could not be read.
    pub(super) fn read(&self, top: &str) -> RawGroup {
        let mut walk = Walk::new(self, top);
        let read = walk.run();
        walk.finish(read)
    }
}

/// What a subagent row says about the thread it names.
#[derive(Clone, Copy)]
enum Named {
    /// An agent of this tree, or a thread that is nowhere in the source.
    Kept,
    /// An agent over the thread limit, or a child of another tree or of none; each is reported as such.
    Reported,
    /// A fork, a side chat or the top-level thread itself.
    NotSubagent,
    /// A lookup of the thread was refused, so nobody knows whether it exists.
    Unresolved,
}

struct Walk<'g> {
    groups: &'g Groups<'g>,
    top: &'g str,
    kin: &'g [Kin],
    named: HashMap<String, Named>,
    group: RawGroup,
    cut_subs: usize,
    long_subs: usize,
    not_subagent: usize,
    unresolved: usize,
    losses: Losses,
}

impl<'g> Walk<'g> {
    fn new(groups: &'g Groups<'g>, top: &'g str) -> Self {
        let kin = groups.cx.family.children_of(top);
        let mut named = HashMap::from([(top.to_owned(), Named::NotSubagent)]);
        named.extend(kin.iter().enumerate().map(|(at, kin)| {
            let known = match kin.relation {
                Relation::Subagent if at < MAX_GROUP_THREADS => Named::Kept,
                Relation::Subagent => Named::Reported,
                Relation::Top | Relation::Fork | Relation::SideChat => Named::NotSubagent,
            };
            (kin.id.clone(), known)
        }));
        Self {
            groups,
            top,
            kin,
            named,
            group: RawGroup::default(),
            cut_subs: 0,
            long_subs: 0,
            not_subagent: 0,
            unresolved: 0,
            losses: Losses::default(),
        }
    }

    /// The kin come parents first, so a cut never takes the parent of a thread it keeps.
    fn run(&mut self) -> Result<(), ReadError> {
        let all = self.kin;
        let kept = &all[..all.len().min(MAX_GROUP_THREADS)];
        self.read_subs(self.top)?;
        for kin in kept {
            if self
                .groups
                .live_parents
                .as_ref()
                .is_none_or(|live| live.contains(&kin.id))
            {
                self.read_subs(&kin.id)?;
            }
        }
        let live: Vec<bool> = {
            let latest = latest_subs(&self.group.subs);
            kept.iter()
                .map(|kin| {
                    latest
                        .get(kin.id.as_str())
                        .is_some_and(|&(best, _)| self.group.subs[best].status.is_live())
                })
                .collect()
        };
        for (kin, is_live) in kept.iter().zip(live) {
            let thread = if is_live {
                self.thread(kin)?
            } else {
                self.bare_thread(kin)
            };
            self.group.threads.push(thread);
        }
        Ok(())
    }

    fn bare_thread(&self, kin: &Kin) -> RawThread {
        let cx = self.groups.cx;
        RawThread {
            id: kin.id.clone(),
            title: String::new(),
            parent: Some(kin.parent.clone()),
            relation: kin.relation,
            deleted: kin.deleted,
            updated_at: String::new(),
            provider_thread: None,
            worktree: None,
            model: None,
            instance: None,
            has_pr_links: kin.row != RowSource::V2 && cx.schema.has_table(V1_PRS),
        }
    }

    /// The thread as the family index places it; its row only adds what describes it.
    fn thread(&self, kin: &Kin) -> Result<RawThread, ReadError> {
        let cx = self.groups.cx;
        let bare = self.bare_thread(kin);
        let sql = match kin.row {
            RowSource::V2 => &self.groups.v2_thread,
            RowSource::V1 => &self.groups.v1_thread,
            RowSource::Messages => return Ok(bare),
        };
        let query = Query {
            name: "group_thread",
            sql,
        };
        let row = cx
            .main
            .one(query, &[&kin.id], |row| self.describe(row, bare.clone()))?;
        Ok(row.unwrap_or(bare))
    }

    fn describe(&self, row: &Row<'_>, bare: RawThread) -> rusqlite::Result<RawThread> {
        self.losses.names(row, 9)?;
        Ok(RawThread {
            title: self.losses.title(row, 0)?.unwrap_or_default(),
            updated_at: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            worktree: self.losses.text(row, 2, WORKTREE_BYTES)?,
            provider_thread: row.get(3)?,
            instance: name(row.get(4)?).or(name(row.get(5)?)),
            model: name(row.get(6)?).or(name(row.get(7)?)),
            has_pr_links: bare.has_pr_links || row.get::<_, Option<bool>>(8)?.unwrap_or(false),
            ..bare
        })
    }

    fn read_subs(&mut self, thread_id: &str) -> Result<(), ReadError> {
        let Some(sql) = &self.groups.subs else {
            return Ok(());
        };
        let query = Query {
            name: "thread_subagents",
            sql,
        };
        let main = self.groups.cx.main;
        let mut rows = main.rows(query, &[&thread_id], |row| sub_row(row, thread_id))?;
        if rows.len() > MAX_THREAD_SUBS {
            rows.truncate(MAX_THREAD_SUBS);
            self.cut_subs += 1;
        }
        for sub in rows {
            let Some(sub) = sub else {
                self.long_subs += 1;
                continue;
            };
            let named = sub.child_thread.as_deref().map(|child| self.named(child));
            match named {
                None | Some(Named::Kept) => self.group.subs.push(sub),
                Some(Named::Reported) => {}
                Some(Named::NotSubagent) => self.not_subagent += 1,
                Some(Named::Unresolved) => self.unresolved += 1,
            }
        }
        Ok(())
    }

    fn named(&mut self, child: &str) -> Named {
        if let Some(known) = self.named.get(child) {
            return *known;
        }
        let family = self.groups.cx.family;
        let found = if family.is_ambiguous(child) {
            Named::Unresolved
        } else if family.is_child(child) {
            Named::Reported
        } else {
            match self.exists(child) {
                Ok(true) => Named::NotSubagent,
                Ok(false) => Named::Kept,
                // The reader has already warned about the refused or failed lookup.
                Err(_) => Named::Unresolved,
            }
        };
        self.named.insert(child.to_owned(), found);
        found
    }

    fn exists(&self, id: &str) -> Result<bool, ReadError> {
        let cx = self.groups.cx;
        for table in THREAD_TABLES {
            if !cx.schema.has(table, "thread_id") {
                continue;
            }
            let sql = format!("SELECT 1 FROM {table} WHERE thread_id = ?1 LIMIT 1");
            let query = Query {
                name: "named_thread",
                sql: &sql,
            };
            if cx.main.one(query, &[&id], |_| Ok(()))?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn finish(mut self, read: Result<(), ReadError>) -> RawGroup {
        // The reader has already warned about the refused, failed or unaffordable statement.
        self.group.unread = read.is_err();
        let main = self.groups.cx.main;
        let report = main.report();
        let (threads, subs) = (self.group.threads.len(), self.group.subs.len());
        for (query, dropped, kept) in [
            (
                "group_threads",
                self.kin.len().saturating_sub(MAX_GROUP_THREADS),
                threads,
            ),
            ("thread_subagents", self.cut_subs, subs),
        ] {
            if dropped > 0 {
                report.cut_at_least("umcode_tree_rows_capped", Some(query), kept + dropped, kept);
            }
        }
        report.lost("umcode_child_not_subagent", None, self.not_subagent);
        report.lost("umcode_child_unresolved", None, self.unresolved);
        main.ids_too_long("thread_subagents", self.long_subs);
        self.losses.report(main, "group_threads");
        self.group
    }
}

/// The select of one V2 thread for `Walk::describe`.
fn v2_thread_sql(schema: &Schema) -> String {
    const T: &str = V2_THREADS;
    let has_payload = schema.has(T, "payload_json");
    let payload = |path: &str| {
        if has_payload {
            payload_text(path)
        } else {
            "NULL".to_owned()
        }
    };
    // A broken payload and links of a wrong type count as links, so the PR reader sees and reports them.
    let links = if has_payload {
        "CASE WHEN payload_json IS NULL THEN 0
           WHEN json_valid(payload_json) THEN CASE WHEN json_type(payload_json) = 'object' THEN
             CASE COALESCE(json_type(payload_json, '$.pullRequests'), 'absent')
             WHEN 'array' THEN json_array_length(payload_json, '$.pullRequests') > 0
             WHEN 'absent' THEN COALESCE(json_type(payload_json, '$.linkedPullRequest'), 'null') <> 'null'
             ELSE 1 END ELSE 1 END
           ELSE 1 END"
    } else {
        "0"
    };
    let names = [
        column(schema, T, "active_provider_thread_id"),
        payload("$.modelSelection.instanceId"),
        "NULL".to_owned(),
        payload("$.modelSelection.model"),
        "NULL".to_owned(),
    ];
    thread_sql(schema, T, &payload("$.worktreePath"), names, links)
}

/// Like `v2_thread_sql`; a selection that is no JSON object is the bare model name of an old version.
fn v1_thread_sql(schema: &Schema) -> String {
    const T: &str = V1_THREADS;
    let selection = if schema.has(T, "model_selection_json") {
        schema.text(T, "model_selection_json")
    } else {
        schema.text(T, "model")
    };
    let names = [
        "NULL".to_owned(),
        json_text(&selection, "$.instanceId"),
        json_text(&selection, "$.provider"),
        json_text(&selection, "$.model"),
        format!(
            "CASE WHEN NOT ({}) THEN {selection} END",
            is_object_sql(&selection)
        ),
    ];
    thread_sql(schema, T, &column(schema, T, "worktree_path"), names, "0")
}

/// `names` are the provider thread, two provider names and two model names, best first.
fn thread_sql(
    schema: &Schema,
    table: &str,
    worktree: &str,
    names: [String; 5],
    links: &str,
) -> String {
    let (names, long_names) = id_columns(names);
    format!(
        "SELECT {title}, {updated}, {worktree}, {names}, {links}, {long_names}
         FROM {table} WHERE thread_id = ?1",
        title = window_sql(&column(schema, table, "title"), TITLE_BYTES),
        updated = whole_sql(&column(schema, table, "updated_at"), TIME_BYTES),
        worktree = window_sql(worktree, WORKTREE_BYTES),
        names = names.join(", "),
    )
}

/// Queries the distinct parent thread ids that have any live subagent row, or None to fall back.
fn read_live_subagent_parents(cx: &Source<'_>) -> Option<HashSet<String>> {
    if !cx.schema.has(SUBAGENTS, "status") || !cx.schema.has(SUBAGENTS, "thread_id") {
        tracing::warn!(
            reason = "umcode_live_subagent_parents_fallback",
            cause = "missing_column",
            "Subagent status or thread_id column missing; falling back to per-kin subagent queries"
        );
        return None;
    }
    let sql = format!(
        "SELECT DISTINCT thread_id FROM {SUBAGENTS} \
         WHERE thread_id >= '' AND length(CAST(thread_id AS BLOB)) <= {MAX_ID_BYTES} \
           AND status IN ('pending', 'running', 'waiting') \
         ORDER BY thread_id LIMIT {}",
        MAX_LIVE_SUB_PARENTS + 1
    );
    let query = Query {
        name: "live_subagent_parents",
        sql: &sql,
    };
    let rows = match cx.main.rows(query, &[], |row| row.get::<_, String>(0)) {
        Ok(rows) => rows,
        Err(_) => return None,
    };
    if rows.len() > MAX_LIVE_SUB_PARENTS {
        tracing::warn!(
            reason = "umcode_live_subagent_parents_fallback",
            cause = "capped",
            cap = MAX_LIVE_SUB_PARENTS,
            "Live subagent parents exceeded cap; falling back to per-kin subagent queries"
        );
        return None;
    }
    Some(rows.into_iter().collect())
}

/// The group with the rows of its `kept` agents read again, or None when one names other threads now; a row that is gone stays as it was.
pub(super) fn reread_subs(
    cx: &Source<'_>,
    group: &RawGroup,
    kept: &[KeptAgent],
) -> Result<Option<RawGroup>, ReadError> {
    let mut group = group.clone();
    let sql = format!(
        "SELECT {}, CAST(thread_id AS TEXT) IS ?2 FROM {SUBAGENTS} WHERE subagent_id = ?1",
        sub_columns(cx.schema)
    );
    for agent in kept {
        let (AgentSource::Thread { sub: Some(at), .. } | AgentSource::SubOnly { sub: at }) =
            agent.source
        else {
            continue;
        };
        let Some(sub) = group.subs.get_mut(at) else {
            continue;
        };
        let query = Query {
            name: "kept_subagent",
            sql: &sql,
        };
        let parent = &sub.parent_thread;
        let row = cx.main.one(query, &[&sub.id, parent], |row| {
            let has_same_parent: bool = row.get(6)?;
            Ok(sub_row(row, parent)?.filter(|_| has_same_parent))
        })?;
        match row {
            None => {}
            Some(Some(now)) if now.child_thread == sub.child_thread => {
                sub.status = now.status;
                sub.started_at = now.started_at;
                sub.updated_at = now.updated_at;
            }
            Some(_) => return Ok(None),
        }
    }
    Ok(Some(group))
}

/// What `sub_row` reads.
fn sub_columns(schema: &Schema) -> String {
    let ([id, child], too_long) = id_columns([
        "subagent_id".to_owned(),
        column(schema, SUBAGENTS, "child_thread_id"),
    ]);
    let time = |name: &str| whole_sql(&column(schema, SUBAGENTS, name), TIME_BYTES);
    format!(
        "{too_long}, {id}, {child}, {status}, {started}, {updated}",
        status = clip_sql(&schema.text(SUBAGENTS, "status"), 64),
        started = time("started_at"),
        updated = time("updated_at"),
    )
}

/// The select of the subagent rows of one thread for `sub_row`.
fn subs_sql(schema: &Schema) -> String {
    format!(
        "SELECT {columns} FROM {SUBAGENTS} WHERE thread_id = ?1
         ORDER BY {order}subagent_id LIMIT {limit}",
        columns = sub_columns(schema),
        order = if schema.has(SUBAGENTS, "started_at") {
            "started_at, "
        } else {
            ""
        },
        limit = MAX_THREAD_SUBS + 1,
    )
}

/// One subagent row of `thread_id`, or None when it holds an over-long id.
fn sub_row(row: &Row<'_>, thread_id: &str) -> rusqlite::Result<Option<RawSub>> {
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
