// SPDX-License-Identifier: AGPL-3.0-only
//! What one scan could not read or keep, summed and logged once per reason and query.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

type Key = (&'static str, Option<&'static str>);

#[derive(Default)]
struct Sum {
    found: usize,
    kept: Option<usize>,
    /// `found` stops at a read limit, so the real number may be higher.
    at_least: bool,
    /// The number at which a count stopped.
    more_than: Option<usize>,
}

/// Logs its sums when the last reader of a scan is dropped, so a rejected scan reports them too.
#[derive(Default)]
pub(super) struct Report {
    sums: RefCell<BTreeMap<Key, Sum>>,
    /// Unreadable, shortened and read messages of the roots.
    root_messages: Cell<(usize, usize, usize)>,
}

impl Report {
    /// `count` things of one kind were left out; nothing is logged for zero.
    pub(super) fn lost(&self, reason: &'static str, query: Option<&'static str>, count: usize) {
        if count > 0 {
            self.add(reason, query, count, |_| {});
        }
    }

    /// A limit kept only `kept` of `found`; nothing is logged when it kept everything.
    pub(super) fn cut(
        &self,
        reason: &'static str,
        query: Option<&'static str>,
        found: usize,
        kept: usize,
    ) {
        if kept < found {
            self.add(reason, query, found, |sum| {
                *sum.kept.get_or_insert(0) += kept;
            });
        }
    }

    /// Like `cut`, for a `found` that is only a lower bound.
    pub(super) fn cut_at_least(
        &self,
        reason: &'static str,
        query: Option<&'static str>,
        found: usize,
        kept: usize,
    ) {
        self.add(reason, query, found, |sum| {
            *sum.kept.get_or_insert(0) += kept;
            sum.at_least = true;
        });
    }

    /// One more thing has over `limit` rows and was not counted further.
    pub(super) fn beyond(&self, reason: &'static str, query: &'static str, limit: usize) {
        self.add(reason, Some(query), 1, |sum| sum.more_than = Some(limit));
    }

    pub(super) fn root_messages(&self, unreadable: usize, shortened: usize, read: usize) {
        if unreadable > 0 || shortened > 0 {
            let (a, b, c) = self.root_messages.get();
            self.root_messages
                .set((a + unreadable, b + shortened, c + read));
        }
    }

    fn add(
        &self,
        reason: &'static str,
        query: Option<&'static str>,
        found: usize,
        and: impl FnOnce(&mut Sum),
    ) {
        let mut sums = self.sums.borrow_mut();
        let sum = sums.entry((reason, query)).or_default();
        sum.found += found;
        and(sum);
    }
}

impl Drop for Report {
    fn drop(&mut self) {
        for ((reason, query), sum) in std::mem::take(self.sums.get_mut()) {
            let found = sum.found;
            match sum {
                Sum {
                    more_than: Some(more_than),
                    ..
                } => tracing::warn!(reason, query, more_than, count = found),
                Sum {
                    kept: Some(kept),
                    at_least: true,
                    ..
                } => tracing::warn!(reason, query, found_at_least = found, kept),
                Sum {
                    kept: Some(kept), ..
                } => tracing::warn!(reason, query, found, kept),
                Sum { kept: None, .. } => tracing::warn!(reason, query, count = found),
            }
        }
        let (unreadable, shortened, read) = self.root_messages.get();
        if read > 0 {
            tracing::warn!(
                reason = "umcode_root_messages_cut",
                unreadable,
                shortened,
                read
            );
        }
    }
}
