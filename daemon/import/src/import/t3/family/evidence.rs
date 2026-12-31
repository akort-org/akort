// SPDX-License-Identifier: AGPL-3.0-only
//! Reads every row that says who the parent of a thread is.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use super::rows::{
    MEMBERS, Pages, SUBAGENTS, V1_THREADS, key_sql, member_columns, member_row, pages, sub_columns,
    sub_row, thread_row, thread_sql,
};
use super::{Kin, RowSource, TopState};
use crate::import::t3::assemble::Fork;
use crate::import::t3::raw::Relation;
use crate::import::t3::reader::{Query, ReadError, Reader, id_sql, id_too_long_sql};
use crate::import::t3::schema::Schema;
use crate::import::t3::threads::sql::{V2_THREADS, column, warn_capped};

const MESSAGES: [&str; 2] = [
    "orchestration_v2_projection_messages",
    "projection_thread_messages",
];
const DELEGATED: &str = "thread:delegated-task:";
/// The first text after every id that starts with `DELEGATED`.
const AFTER_DELEGATED: &str = "thread:delegated-task;";
/// The newest rows one lookup reads; Umcode writes one for each run of a child.
const MAX_CHILD_ROWS: usize = 16;
/// The strength of root evidence; that of a parent is lower and wins.
const ROOTS: u8 = 3;

/// Umcode gives every delegated task a thread id of this form.
pub(super) fn has_delegated_id(id: &str) -> bool {
    id.starts_with(DELEGATED)
}

#[derive(Clone, Copy)]
pub(super) struct Caps {
    /// Per thread table.
    pub threads: usize,
    pub members: usize,
    /// Subagent rows that name a child thread.
    pub subs: usize,
    pub page: usize,
}

impl Caps {
    /// A hundred times the 1,000 threads an import lists, two runs for each, and 300 pages in all.
    pub(super) const DEFAULT: Self = Self {
        threads: 100_000,
        members: 100_000,
        subs: 200_000,
        page: 1_000,
    };
}

pub(super) struct Thread {
    pub row: RowSource,
    /// None when the lineage is missing or says nothing.
    pub lineage: Option<Relation>,
    pub parent: Option<String>,
    pub root: Option<String>,
    pub deleted: bool,
    pub archived: bool,
}

pub(super) struct Member {
    pub parent: Option<String>,
    pub root: Option<String>,
    pub deleted: bool,
}

/// A subagent row that names a child thread; the greatest one is the latest run.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SubLink {
    pub started: String,
    pub id: String,
    /// None when it is over the id limit.
    pub parent: Option<String>,
}

#[derive(Default)]
pub(super) struct Evidence {
    pub threads: HashMap<String, Thread>,
    /// The ids of `threads`, the newest rows of each table first.
    order: Vec<String>,
    members: HashMap<String, Member>,
    /// Latest first.
    subs: HashMap<String, Vec<SubLink>>,
    /// Ids that rows name but that are nowhere in the source.
    pub absent: HashSet<String>,
    pub ambiguous: HashSet<String>,
    pub blind: bool,
    pub partial: bool,
    message_only: bool,
}

impl Evidence {
    pub(super) fn read(
        main: &Reader<'_>,
        schema: &Schema,
        fork: Option<&Fork<'_>>,
        caps: Caps,
    ) -> Self {
        let mut collector = Collector {
            main,
            schema,
            fork: member_reader(fork),
            caps,
            unread: Unread::default(),
            found: Self::default(),
        };
        collector.scan();
        collector.recover();
        collector.settle();
        collector.found
    }

    pub(super) fn is_child(&self, id: &str) -> bool {
        match self.threads.get(id).and_then(|thread| thread.lineage) {
            Some(Relation::Fork) => false,
            Some(Relation::Subagent | Relation::SideChat) => true,
            Some(Relation::Top) | None => {
                has_delegated_id(id) || self.members.contains_key(id) || self.subs.contains_key(id)
            }
        }
    }

    /// `SideChat` or `Subagent`, for a child.
    pub(super) fn relation(&self, id: &str) -> Relation {
        match self.threads.get(id).and_then(|thread| thread.lineage) {
            Some(Relation::SideChat) => Relation::SideChat,
            _ => Relation::Subagent,
        }
    }

    /// The thread row decides; a member row only speaks for a thread without one.
    pub(super) fn is_deleted(&self, id: &str) -> bool {
        match self.threads.get(id) {
            Some(thread) if thread.row != RowSource::Messages => thread.deleted,
            _ => self.members.get(id).is_some_and(|member| member.deleted),
        }
    }

    pub(super) fn top_state(&self, id: &str) -> TopState {
        match self.threads.get(id) {
            Some(top) if top.deleted || top.archived => TopState::ArchivedOrDeleted,
            Some(top) if top.row == RowSource::Messages && !self.message_only => TopState::Unlisted,
            _ => TopState::Listed,
        }
    }

    pub(super) fn kin(&self, id: &str, parent: &str) -> Kin {
        Kin {
            id: id.to_owned(),
            parent: parent.to_owned(),
            relation: self.relation(id),
            row: self
                .threads
                .get(id)
                .map_or(RowSource::Messages, |thread| thread.row),
            deleted: self.is_deleted(id),
        }
    }

    /// The existing parents that rows name for `id`, strongest first, each with its strength.
    pub(super) fn parents(&self, id: &str) -> Vec<(u8, &str)> {
        let mut parents = self.named(id);
        parents.retain(|(_, parent)| self.threads.contains_key(*parent));
        parents
    }

    /// The top-level thread that the lineage root, or else the member root, of `id` names.
    pub(super) fn named_top(&self, id: &str) -> Option<&str> {
        let roots = self.parents(id).into_iter();
        let mut tops = roots.filter(|(strength, root)| *strength >= ROOTS && !self.is_child(root));
        tops.next().map(|(_, top)| top)
    }

    fn named(&self, id: &str) -> Vec<(u8, &str)> {
        let thread = self.threads.get(id);
        let member = self.members.get(id);
        let subs = self.subs.get(id).into_iter().flatten();
        let subs = subs.map(|sub| (2, sub.parent.as_deref()));
        let own = [
            (0, thread.and_then(|thread| thread.parent.as_deref())),
            (1, member.and_then(|member| member.parent.as_deref())),
        ];
        let roots = [
            (ROOTS, thread.and_then(|thread| thread.root.as_deref())),
            (ROOTS + 1, member.and_then(|member| member.root.as_deref())),
        ];
        own.into_iter()
            .chain(subs)
            .chain(roots)
            .filter_map(|(strength, parent)| Some((strength, parent?)))
            .filter(|(_, parent)| !parent.trim().is_empty() && *parent != id)
            .collect()
    }

    fn add_thread(&mut self, id: String, thread: Thread) {
        if !self.threads.contains_key(&id) {
            self.order.push(id.clone());
            self.threads.insert(id, thread);
        }
    }

    pub(super) fn add_sub(&mut self, child: String, link: SubLink) {
        let links = self.subs.entry(child).or_default();
        if let Err(at) = links.binary_search_by(|known| link.cmp(known)) {
            links.insert(at, link);
        }
    }

    /// True for a thread that is listed now but would not be with more evidence.
    fn could_be_listed(&self, id: &str) -> bool {
        self.threads.get(id).is_some_and(|thread| {
            !thread.deleted && !thread.archived && thread.lineage != Some(Relation::Fork)
        }) && !self.is_child(id)
    }
}

/// The member rows, unless this fork database has no links in them.
fn member_reader<'f>(fork: Option<&Fork<'f>>) -> Option<&'f Reader<'f>> {
    let fork = fork?;
    if !fork.shape.member_links {
        tracing::warn!(reason = "umcode_member_links_missing", query = MEMBERS);
        return None;
    }
    Some(fork.reader)
}

/// The tables of which some rows were not read.
#[derive(Default)]
struct Unread {
    v2: bool,
    v1: bool,
    members: bool,
    subs: bool,
}

struct Collector<'r> {
    main: &'r Reader<'r>,
    schema: &'r Schema,
    fork: Option<&'r Reader<'r>>,
    caps: Caps,
    unread: Unread,
    found: Evidence,
}

impl Collector<'_> {
    fn scan(&mut self) {
        self.unread.v2 = !self.list(RowSource::V2);
        self.unread.v1 = !self.list(RowSource::V1);
        // A member table that cannot be read at all counts as absent; its reader marks the fork unread.
        self.unread.members = self.read_members() == Pages::Partial;
        self.unread.subs = self.read_subs() != Pages::Complete;
        let has_threads = self.schema.has_table(V2_THREADS) || self.schema.has_table(V1_THREADS);
        self.found.message_only = !has_threads;
        let unlisted = self.found.message_only && !self.read_delegated();
        let unread = &self.unread;
        self.found.blind = unread.v2 || unread.v1 || unread.members || unread.subs;
        self.found.partial = self.found.blind || unlisted;
    }

    /// Reads one thread table, newest rows first; false when some rows are left.
    fn list(&mut self, source: RowSource) -> bool {
        let Some(select) = thread_sql(self.schema, source) else {
            return true;
        };
        let cap = self.caps.threads;
        let sql = format!("{} ORDER BY rowid DESC LIMIT {}", select.sql, cap + 1);
        let query = Query {
            name: select.list,
            sql: &sql,
        };
        let (mut seen, mut long) = (0, 0);
        let found = &mut self.found;
        let read = self.main.family_threads_until(query, &[], |row| {
            seen += 1;
            if seen > cap {
                return Ok(false);
            }
            let (id, thread, too_long) = thread_row(row, source)?;
            long += usize::from(too_long);
            if let Some(id) = id {
                found.add_thread(id, thread);
            }
            Ok(true)
        });
        self.main.ids_too_long(select.list, long);
        if seen > cap {
            warn_capped("umcode_family_capped", select.list, seen, cap);
        }
        read.is_ok() && seen <= cap
    }

    fn read_members(&mut self) -> Pages {
        let Some(fork) = self.fork else {
            return Pages::Complete;
        };
        let sql = format!(
            "SELECT {}, {} FROM {MEMBERS} WHERE thread_id > ?1 ORDER BY thread_id LIMIT ?2 OFFSET ?3",
            key_sql("thread_id"),
            member_columns()
        );
        let query = Query {
            name: "family_members",
            sql: &sql,
        };
        let found = &mut self.found;
        pages(fork, &query, self.caps.members, self.caps.page, |row| {
            let id: Option<String> = row.get(0)?;
            let (member, long) = member_row(row, 1)?;
            if let Some(id) = id {
                found.members.insert(id, member);
            }
            Ok(long)
        })
    }

    fn read_subs(&mut self) -> Pages {
        if !self.schema.has_table(SUBAGENTS) {
            return Pages::Complete;
        }
        let needed = ["subagent_id", "thread_id", "child_thread_id"];
        if let Some(missing) = needed
            .into_iter()
            .find(|name| !self.schema.has(SUBAGENTS, name))
        {
            tracing::warn!(
                reason = "umcode_subagent_links_missing",
                query = SUBAGENTS,
                missing
            );
            return Pages::Complete;
        }
        // The plus keeps SQLite from trading the key order for the index on the child.
        let sql = format!(
            "SELECT {}, {} FROM {SUBAGENTS}
             WHERE subagent_id > ?1 AND +child_thread_id IS NOT NULL
             ORDER BY subagent_id LIMIT ?2 OFFSET ?3",
            key_sql("subagent_id"),
            sub_columns(self.schema)
        );
        let query = Query {
            name: "family_subagents",
            sql: &sql,
        };
        let found = &mut self.found;
        pages(self.main, &query, self.caps.subs, self.caps.page, |row| {
            sub_row(row, 1, found)
        })
    }

    /// Finds delegated tasks in a database without thread rows, one index seek for each.
    fn read_delegated(&mut self) -> bool {
        for table in MESSAGES {
            if !self.schema.has(table, "thread_id") {
                continue;
            }
            let sql = format!(
                "SELECT {} FROM {table} WHERE thread_id > ?1 AND thread_id < ?2
                   AND typeof(thread_id) = 'text' AND NOT {}
                 ORDER BY thread_id LIMIT 1",
                id_sql("thread_id"),
                id_too_long_sql(&["thread_id".to_owned()])
            );
            let mut after = DELEGATED.to_owned();
            for read in 0.. {
                let query = Query {
                    name: "family_delegated",
                    sql: &sql,
                };
                let next = self
                    .main
                    .family_rows(query, &[&after, &AFTER_DELEGATED], |row| {
                        row.get::<_, String>(0)
                    });
                let Ok(mut next) = next else {
                    return false;
                };
                let Some(id) = next.pop() else {
                    break;
                };
                if read == self.caps.threads {
                    warn_capped("umcode_family_capped", "family_delegated", read + 1, read);
                    return false;
                }
                after.clone_from(&id);
                self.found.add_thread(id, Thread::from_messages());
            }
        }
        true
    }

    /// Looks up by id what a partial read left out, first for the threads that would be listed.
    fn recover(&mut self) {
        if !self.found.blind {
            return;
        }
        let order = self.found.order.clone();
        if self.unread.v2 {
            for id in &order {
                self.prefer_v2(id);
            }
        }
        let (listed, rest): (Vec<_>, Vec<_>) = order
            .into_iter()
            .partition(|id| self.found.could_be_listed(id));
        for id in &listed {
            self.recover_links(id);
        }
        for id in &rest {
            let thread = &self.found.threads[id];
            if thread.lineage != Some(Relation::Fork) && thread.parent.is_none() {
                self.recover_links(id);
            }
        }
    }

    /// Replaces a V1 row by the V2 row of the same thread, which decides about it.
    fn prefer_v2(&mut self, id: &str) {
        if self.found.threads[id].row != RowSource::V1 {
            return;
        }
        match self.find_row(id, RowSource::V2) {
            Ok(Some(thread)) => {
                self.found.threads.insert(id.to_owned(), thread);
            }
            Ok(None) => {}
            Err(_) => {
                self.found.ambiguous.insert(id.to_owned());
            }
        }
    }

    /// Reads the member and subagent rows of `id`; a thread that may still be a child is ambiguous.
    fn recover_links(&mut self, id: &str) {
        let read_all = self.find_member(id).is_ok() & self.find_subs(id).is_ok();
        if !read_all && self.found.could_be_listed(id) {
            self.found.ambiguous.insert(id.to_owned());
        }
    }

    fn find_member(&mut self, id: &str) -> Result<(), ReadError> {
        let Some(fork) = self.fork.filter(|_| self.unread.members) else {
            return Ok(());
        };
        if self.found.members.contains_key(id) {
            return Ok(());
        }
        let name = "family_member";
        let sql = format!(
            "SELECT {} FROM {MEMBERS} WHERE thread_id = ?1",
            member_columns()
        );
        let rows = fork.family_rows(Query { name, sql: &sql }, &[&id], |row| member_row(row, 0))?;
        for (member, long) in rows {
            fork.ids_too_long(name, usize::from(long));
            self.found.members.insert(id.to_owned(), member);
        }
        Ok(())
    }

    fn find_subs(&mut self, id: &str) -> Result<(), ReadError> {
        if !self.unread.subs {
            return Ok(());
        }
        let name = "family_child_subagents";
        let indexes = self.schema.indexes(SUBAGENTS);
        let indexed = indexes
            .iter()
            .any(|columns| columns.first().is_some_and(|c| c.is("child_thread_id")));
        if !indexed {
            return Err(ReadError::NoIndex(name));
        }
        let sql = format!(
            "SELECT {} FROM {SUBAGENTS} WHERE child_thread_id = ?1
             ORDER BY {} DESC, subagent_id DESC LIMIT {MAX_CHILD_ROWS}",
            sub_columns(self.schema),
            column(self.schema, SUBAGENTS, "started_at")
        );
        let found = &mut self.found;
        let query = Query { name, sql: &sql };
        let long = self
            .main
            .family_rows(query, &[&id], |row| sub_row(row, 0, found))?;
        let long = long.into_iter().filter(|long| *long).count();
        self.main.ids_too_long(name, long);
        Ok(())
    }

    /// Finds out which of the named threads exist, and where; a found one may name more.
    fn settle(&mut self) {
        let found = &self.found;
        let ids = found.threads.keys().chain(found.members.keys());
        let mut named: BTreeSet<String> = found.members.keys().cloned().collect();
        named.extend(found.subs.keys().cloned());
        for id in ids.chain(found.subs.keys()) {
            named.extend(found.named(id).into_iter().map(|(_, id)| id.to_owned()));
        }
        let mut queue: VecDeque<String> = named.into_iter().collect();
        while let Some(id) = queue.pop_front() {
            let found = &self.found;
            let is_known = found.threads.contains_key(&id)
                || found.absent.contains(&id)
                || found.ambiguous.contains(&id);
            if is_known {
                continue;
            }
            match self.locate(&id) {
                Ok(Some(thread)) => {
                    self.found.add_thread(id.clone(), thread);
                    self.recover_links(&id);
                    let more = self.found.named(&id).into_iter();
                    queue.extend(more.map(|(_, id)| id.to_owned()));
                }
                Ok(None) => {
                    self.found.absent.insert(id);
                }
                Err(_) => {
                    self.found.ambiguous.insert(id);
                    self.found.partial = true;
                }
            }
        }
    }

    fn locate(&self, id: &str) -> Result<Option<Thread>, ReadError> {
        for (unread, source) in [
            (self.unread.v2, RowSource::V2),
            (self.unread.v1, RowSource::V1),
        ] {
            if unread && let Some(thread) = self.find_row(id, source)? {
                return Ok(Some(thread));
            }
        }
        for table in MESSAGES {
            if !self.schema.has(table, "thread_id") {
                continue;
            }
            let sql = format!("SELECT 1 FROM {table} WHERE thread_id = ?1 LIMIT 1");
            let query = Query {
                name: "family_messages",
                sql: &sql,
            };
            let rows = self.main.family_rows(query, &[&id], |_| Ok(()))?;
            if !rows.is_empty() {
                return Ok(Some(Thread::from_messages()));
            }
        }
        Ok(None)
    }

    fn find_row(&self, id: &str, source: RowSource) -> Result<Option<Thread>, ReadError> {
        let Some(select) = thread_sql(self.schema, source) else {
            return Ok(None);
        };
        let sql = format!("{} WHERE thread_id = ?1", select.sql);
        let query = Query {
            name: select.lookup,
            sql: &sql,
        };
        let rows = self
            .main
            .family_rows(query, &[&id], |row| thread_row(row, source))?;
        let long = rows.iter().filter(|(_, _, long)| *long).count();
        self.main.ids_too_long(select.lookup, long);
        Ok(rows.into_iter().next().map(|(_, thread, _)| thread))
    }
}

impl Thread {
    fn from_messages() -> Self {
        Self {
            row: RowSource::Messages,
            lineage: None,
            parent: None,
            root: None,
            deleted: false,
            archived: false,
        }
    }
}
