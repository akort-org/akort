// SPDX-License-Identifier: AGPL-3.0-only
//! Looks up by id what a partial read left out, before the family index is frozen.

use std::collections::{BTreeSet, VecDeque};

use super::RowSource;
use super::evidence::{Collector, MESSAGES, Thread, latest_first};
use super::place::place;
use super::rows::{
    MEMBERS, SUBAGENTS, member_columns, member_row, sub_columns, sub_row, thread_row, thread_sql,
};
use crate::import::t3::reader::{Query, ReadError};
use crate::import::t3::threads::sql::column;
use crate::import::t3::threads::{MAX_WALKED, next_message_thread_sql, ranked_ids_sql};

/// The newest rows one lookup keeps; Umcode writes one for each run of a child.
const MAX_CHILD_ROWS: usize = 16;
/// New links may move a child into a cycle, so its parent is judged again this many times.
const MAX_ROUNDS: usize = 8;

impl Collector<'_> {
    /// Proves the threads that the lists would take first, then finds parents for the children.
    pub(super) fn recover(&mut self) {
        if !self.found.blind {
            self.settle();
            return;
        }
        self.prove_candidates();
        let order = self.found.order.clone();
        if self.unread.v2 {
            for id in &order {
                self.prefer_v2(id);
            }
        }
        for id in &order {
            if self.found.could_be_listed(id) {
                self.recover_links(id);
            }
        }
        self.settle();
        self.recover_parents();
    }

    /// Walks each thread list in its own order until it would be full.
    fn prove_candidates(&mut self) {
        for source in [RowSource::V2, RowSource::V1] {
            let mut proven = 0;
            for id in self.ranked(source) {
                if proven > self.caps.candidates {
                    break;
                }
                proven += usize::from(self.prove(&id, source));
            }
        }
        if self.found.message_only {
            for table in MESSAGES {
                self.prove_message_threads(table);
            }
        }
    }

    /// The ids of one thread table in list order, without the ones already known as children.
    fn ranked(&self, source: RowSource) -> Vec<String> {
        let Some((name, sql)) = ranked_ids_sql(self.schema, source) else {
            return Vec::new();
        };
        let sql = format!("{sql} LIMIT {MAX_WALKED}");
        let found = &self.found;
        let mut ids = Vec::new();
        let read = self
            .main
            .family_threads_until(Query { name, sql: &sql }, &[], |row| {
                if row.get::<_, bool>(0)? {
                    return Ok(true);
                }
                let id: String = row.get(1)?;
                let row = found.threads.get(&id).map(|thread| thread.row);
                if row != Some(source) || !found.is_child(&id) {
                    ids.push(id);
                }
                Ok(true)
            });
        if read.is_err() {
            tracing::warn!(
                reason = "umcode_family_walk_cut",
                query = name,
                kept = ids.len()
            );
        }
        ids
    }

    /// True when `id`, a row of `source`, is a top-level thread by every row that could say otherwise.
    fn prove(&mut self, id: &str, source: RowSource) -> bool {
        let known = self.found.threads.get(id);
        if known.is_none_or(|thread| thread.row != source) {
            let Ok(Some(thread)) = self.find_row(id, source) else {
                self.found.ambiguous.insert(id.to_owned());
                return false;
            };
            self.put_thread(id, thread);
        }
        self.confirmed.insert(id.to_owned());
        self.is_proven_top(id)
    }

    fn is_proven_top(&mut self, id: &str) -> bool {
        self.recover_links(id);
        !self.found.is_child(id) && !self.found.ambiguous.contains(id)
    }

    fn prove_message_threads(&mut self, table: &str) {
        if !self.schema.has(table, "thread_id") {
            return;
        }
        let name = "family_message_threads";
        let sql = next_message_thread_sql(table);
        let (mut after, mut proven) = (String::new(), 0);
        for _ in 0..MAX_WALKED {
            if proven > self.caps.candidates {
                return;
            }
            let next = self
                .main
                .family_rows(Query { name, sql: &sql }, &[&after], |row| {
                    row.get::<_, String>(0)
                });
            let Ok(mut next) = next else {
                tracing::warn!(
                    reason = "umcode_family_walk_cut",
                    query = name,
                    kept = proven
                );
                return;
            };
            let Some(id) = next.pop() else {
                return;
            };
            self.found.add_thread(id.clone(), Thread::from_messages());
            proven += usize::from(self.is_proven_top(&id));
            after = id;
        }
    }

    fn put_thread(&mut self, id: &str, thread: Thread) {
        if let Some(known) = self.found.threads.get_mut(id) {
            *known = thread;
        } else {
            self.found.add_thread(id.to_owned(), thread);
        }
    }

    /// Replaces a V1 row by the V2 row of the same thread, which decides about it.
    fn prefer_v2(&mut self, id: &str) {
        if self.confirmed.contains(id) || self.found.threads[id].row != RowSource::V1 {
            return;
        }
        match self.find_row(id, RowSource::V2) {
            Ok(Some(thread)) => self.put_thread(id, thread),
            Ok(None) => {}
            Err(_) => {
                self.found.ambiguous.insert(id.to_owned());
            }
        }
    }

    /// Looks up the children whose place rests on weak evidence, or that no chain ties to a top.
    fn recover_parents(&mut self) {
        if !self.unread.members && !self.unread.subs {
            return;
        }
        for round in 0.. {
            let weak = self.weak_children();
            if weak.is_empty() {
                return;
            }
            if round == MAX_ROUNDS {
                tracing::warn!(
                    reason = "umcode_family_recovery_capped",
                    count = weak.len(),
                    rounds = MAX_ROUNDS
                );
                return;
            }
            for id in &weak {
                self.recover_links(id);
            }
            self.settle();
        }
    }

    fn weak_children(&self) -> Vec<String> {
        let owners = place(&self.found).owners;
        let ids = self.found.order.iter();
        let weak = ids.filter(|id| {
            !self.asked.contains(*id)
                && owners
                    .get(*id)
                    .is_some_and(|owner| owner.is_none() || !self.found.has_lineage_parent(id))
        });
        weak.cloned().collect()
    }

    /// Reads the member and subagent rows of `id` once; a thread that may still be a child is ambiguous.
    fn recover_links(&mut self, id: &str) {
        if !self.asked.insert(id.to_owned()) {
            return;
        }
        let member = self.find_member(id);
        let subs = self.find_subs(id);
        if member.and(subs).is_err() && self.found.could_be_listed(id) {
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
            "SELECT rowid, {} FROM {SUBAGENTS} WHERE child_thread_id = ?1
             ORDER BY {} DESC, subagent_id DESC LIMIT {}",
            sub_columns(self.schema),
            column(self.schema, SUBAGENTS, "started_at"),
            MAX_CHILD_ROWS + 1
        );
        let found = &mut self.found;
        let query = Query { name, sql: &sql };
        let (mut seen, mut long) = (0, 0);
        let read = self.main.family_rows(query, &[&id], |row| {
            seen += 1;
            if seen <= MAX_CHILD_ROWS {
                long += usize::from(sub_row(row, found)?);
            }
            Ok(())
        });
        if let Some(links) = found.subs.get_mut(id) {
            latest_first(links);
        }
        let report = self.main.report();
        self.main.ids_too_long(name, long);
        report.lost(
            "umcode_family_links_cut",
            Some(name),
            usize::from(seen > MAX_CHILD_ROWS),
        );
        read.map(|_| ())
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
