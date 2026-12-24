//! The agent table and its eagerly maintained `thread_id -> agent keys` index.

use std::collections::{BTreeMap, btree_map};
use std::ops::Deref;

use akort_proto::v1;

use super::secondary::{Secondary, link, unlink};

/// Every agent, an empty thread id included, is indexed under its thread.
#[derive(Debug, Default, Clone)]
pub struct IndexedAgentTable {
    rows: BTreeMap<String, v1::Agent>,
    by_thread: Secondary,
}

impl Deref for IndexedAgentTable {
    type Target = BTreeMap<String, v1::Agent>;

    fn deref(&self) -> &Self::Target {
        visited(self.rows.len());
        &self.rows
    }
}

impl<'a> IntoIterator for &'a IndexedAgentTable {
    type Item = (&'a String, &'a v1::Agent);
    type IntoIter = btree_map::Iter<'a, String, v1::Agent>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl IndexedAgentTable {
    pub fn insert(&mut self, key: String, value: v1::Agent) -> Option<v1::Agent> {
        let thread_id = value.thread_id.clone();
        let previous = self.rows.insert(key.clone(), value);
        if let Some(old) = &previous {
            if old.thread_id == thread_id {
                return previous;
            }
            unlink(&mut self.by_thread, &old.thread_id, &key);
        }
        link(&mut self.by_thread, &thread_id, &key);
        previous
    }

    pub fn remove(&mut self, key: &str) -> Option<v1::Agent> {
        let previous = self.rows.remove(key)?;
        unlink(&mut self.by_thread, &previous.thread_id, key);
        Some(previous)
    }

    /// The agent on `thread_id`; when several share it, the one with the lowest key.
    pub fn on_thread(&self, thread_id: &str) -> Option<&str> {
        let first = self.by_thread.get(thread_id)?.first()?;
        visited(1);
        Some(first)
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Test-only count of agents reached on this thread; borrowing the whole map counts every one.
#[inline]
#[cfg_attr(not(any(test, feature = "test-support")), allow(unused_variables))]
fn visited(agents: usize) {
    #[cfg(any(test, feature = "test-support"))]
    VISITED.set(VISITED.get() + agents);
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support;
#[cfg(test)]
mod tests;
