// SPDX-License-Identifier: AGPL-3.0-only
//! Reads every row that says who the parent of a thread is.

use std::collections::{HashMap, HashSet};

use super::certainty::Gap;
use super::rows::{
    MEMBERS, Pages, SUBAGENTS, V1_THREADS, member_columns, member_row, pages, pages_sql,
    sub_columns, sub_row, thread_row, thread_sql,
};
use super::{Kin, RowSource, TopState};
use crate::import::t3::assemble::Fork;
use crate::import::t3::raw::Relation;
use crate::import::t3::reader::{Query, Reader, id_sql, id_too_long_sql};
use crate::import::t3::schema::Schema;
use crate::import::t3::threads::MAX_CANDIDATES;
use crate::import::t3::threads::sql::{V2_THREADS, warn_capped};

pub(super) const MESSAGES: [&str; 2] = [
    "orchestration_v2_projection_messages",
    "projection_thread_messages",
];
const DELEGATED: &str = "thread:delegated-task:";
/// The first text after every id that starts with `DELEGATED`.
const AFTER_DELEGATED: &str = "thread:delegated-task;";
/// The strength of a subagent row, below those of a lineage parent (0) and a member parent (1).
pub(super) const SUBAGENT_ROW: u8 = 2;
/// The strength of root evidence; that of a parent is lower and wins.
pub(super) const ROOTS: u8 = 3;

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
    /// Top-level threads per table that a partial read must prove, one less than a list reads.
    pub candidates: usize,
}

impl Caps {
    /// A hundred times the 1,000 threads an import lists, two runs for each, and 300 pages in all.
    pub(super) const DEFAULT: Self = Self {
        threads: 100_000,
        members: 100_000,
        subs: 200_000,
        page: 1_000,
        candidates: MAX_CANDIDATES,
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
    pub settled: bool,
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
    pub order: Vec<String>,
    pub members: HashMap<String, Member>,
    /// Latest first once `sort_subs` has run.
    pub subs: HashMap<String, Vec<SubLink>>,
    /// Ids that rows name but that are nowhere in the source.
    pub absent: HashSet<String>,
    pub ambiguous: HashSet<String>,
    pub blind: bool,
    pub partial: bool,
    pub message_only: bool,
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
            asked: HashSet::new(),
            gaps: HashMap::new(),
            confirmed: HashSet::new(),
            found: Self::default(),
        };
        collector.scan();
        collector.found.sort_subs();
        collector.recover();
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
            Some(top) if top.settled => TopState::Settled,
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

    pub(super) fn named(&self, id: &str) -> Vec<(u8, &str)> {
        let thread = self.threads.get(id);
        let member = self.members.get(id);
        let subs = self.subs.get(id).into_iter().flatten();
        let subs = subs.map(|sub| (SUBAGENT_ROW, sub.parent.as_deref()));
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

    pub(super) fn add_thread(&mut self, id: String, thread: Thread) {
        if !self.threads.contains_key(&id) {
            self.order.push(id.clone());
            self.threads.insert(id, thread);
        }
    }

    pub(super) fn add_sub(&mut self, child: String, link: SubLink) {
        self.subs.entry(child).or_default().push(link);
    }

    pub(super) fn sort_subs(&mut self) {
        self.subs.values_mut().for_each(latest_first);
    }

    /// True for a thread that is listed now but would not be with more evidence.
    pub(super) fn could_be_listed(&self, id: &str) -> bool {
        let thread = self.threads.get(id);
        thread.is_some_and(|thread| !thread.deleted && !thread.archived && !thread.settled)
            && self.could_be_child(id)
    }

    /// True for a top-level thread that more evidence could make a child.
    pub(super) fn could_be_child(&self, id: &str) -> bool {
        !self.is_child(id) && !self.is_fork(id)
    }

    pub(super) fn is_fork(&self, id: &str) -> bool {
        let thread = self.threads.get(id);
        thread.is_some_and(|thread| thread.lineage == Some(Relation::Fork))
    }
}

/// Sorts and removes doubles in one pass, because one child may have every row of the table.
pub(super) fn latest_first<T: Ord>(links: &mut Vec<T>) {
    links.sort_unstable_by(|a, b| b.cmp(a));
    links.dedup();
}

/// The member rows, unless this fork database has no links in them.
fn member_reader<'f>(fork: Option<&Fork<'f>>) -> Option<&'f Reader<'f>> {
    let fork = fork?;
    if !fork.shape.member_links {
        fork.reader.unusable("umcode_member_links_missing", MEMBERS);
        return None;
    }
    Some(fork.reader)
}

/// The tables of which some rows were not read.
#[derive(Default)]
pub(super) struct Unread {
    pub v2: bool,
    pub v1: bool,
    pub members: bool,
    pub subs: bool,
}

pub(super) struct Collector<'r> {
    pub main: &'r Reader<'r>,
    pub schema: &'r Schema,
    pub fork: Option<&'r Reader<'r>>,
    pub caps: Caps,
    pub unread: Unread,
    /// Ids whose member and subagent rows were looked up, with or without success.
    pub asked: HashSet<String>,
    /// The ones of `asked` with rows that stayed unread.
    pub gaps: HashMap<String, Gap>,
    /// Ids whose row in `threads` is the one that decides, whatever else was not read.
    pub confirmed: HashSet<String>,
    pub found: Evidence,
}

impl Collector<'_> {
    fn scan(&mut self) {
        self.unread.v2 = !self.list(RowSource::V2);
        self.unread.v1 = !self.list(RowSource::V1);
        // When the first page fails, the main database decides for all but the rows read before; the reader marks the fork unread.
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
        let columns = format!("{}, {}", id_sql("thread_id"), member_columns());
        let sql = pages_sql(MEMBERS, "thread_id", &columns, "");
        let query = Query {
            name: "family_members",
            sql: &sql,
        };
        let found = &mut self.found;
        pages(fork, &query, self.caps.members, self.caps.page, |row| {
            let id: Option<String> = row.get(1)?;
            let (member, long) = member_row(row, 2)?;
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
        let sql = pages_sql(
            SUBAGENTS,
            "subagent_id",
            &sub_columns(self.schema),
            "AND +child_thread_id IS NOT NULL",
        );
        let query = Query {
            name: "family_subagents",
            sql: &sql,
        };
        let found = &mut self.found;
        pages(self.main, &query, self.caps.subs, self.caps.page, |row| {
            sub_row(row, found)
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
}

impl Thread {
    pub(super) fn from_messages() -> Self {
        Self {
            row: RowSource::Messages,
            lineage: None,
            parent: None,
            root: None,
            deleted: false,
            archived: false,
            settled: false,
        }
    }
}
