//! Follows the window and computes again only the rows that a change can reach.

use std::collections::BTreeSet;

use akort_client::{ThreadWindow, WindowDiff};
use gpui::SharedString;

use super::pictures::openers;
use super::step::{HandsOn, Row, step};
use super::{Key, Part, Replies, goes_on_from, id_of, key_after, key_before, key_of, text_of};
use crate::v1::transcript_item::Body;

impl Replies {
    /// Follows the window from `old` to `new`. Returns the rows to measure: new, or with another `Part` or picture.
    pub(crate) fn update(
        &mut self,
        old: &ThreadWindow,
        new: &ThreadWindow,
        diff: &WindowDiff,
    ) -> Vec<String> {
        self.note_cut_off(old, new);
        let WindowDiff::Delta {
            trimmed_front,
            prepended,
            appended,
            changed,
        } = diff
        else {
            return self.reset(new);
        };
        let loose = self.trim((0..*trimmed_front).filter_map(|index| old.id(index)));
        let mut must = BTreeSet::new();
        for index in changed.iter().cloned().flatten() {
            let Some(id) = new.id(index) else {
                tracing::error!(index, "a changed message is missing from its window");
                continue;
            };
            let Some(key) = key_of(id) else {
                continue;
            };
            match (self.is_text(new, index), self.rows.contains_key(id)) {
                (true, true) => must.insert(key),
                (false, false) => continue,
                _ => {
                    tracing::warn!(
                        code = "chat_reply_row_changed_kind",
                        item = %id,
                        "a row of a reply changed its kind; all replies are computed again"
                    );
                    return self.reset(new);
                }
            };
        }
        let older = self.add(new, 0..*prepended);
        let newer = self.add(new, new.len() - appended..new.len());
        for key in &newer {
            must.extend(key_before(key).filter(|before| self.rows.contains_key(&id_of(before))));
        }
        must.extend(newer.iter().cloned());
        self.resolve(new, &older, &mut must);
        let mut measured = self.advance(new, must, loose);
        measured.extend(older.iter().chain(&newer).map(id_of));
        measured.into_iter().collect()
    }

    /// Computes every row; the first loaded one keeps what it received.
    fn reset(&mut self, window: &ThreadWindow) -> Vec<String> {
        let mut old = std::mem::take(self);
        self.cut_off = old.cut_off.take();
        let keys = self.add(window, 0..window.len());
        if let Some(first) = keys.first()
            && let Some(row) = old.rows.get(&id_of(first))
            && matches!(row.part, Part::Known { .. })
        {
            self.put(first, row.clone());
        }
        self.advance(window, keys.into_iter().collect(), BTreeSet::new());
        let looks_same = |id: &String, row: &Row| {
            old.rows.get(id).is_some_and(|was| was.part == row.part)
                && openers(row).all(|opener| old.pictures.get(opener) == self.pictures.get(opener))
        };
        let rows = self.rows.iter().filter(|(id, row)| !looks_same(id, row));
        rows.map(|(id, _)| id.clone()).collect()
    }

    /// Notes when the message right above the first one that stays is the text it goes on from.
    fn note_cut_off(&mut self, old: &ThreadWindow, new: &ThreadWindow) {
        let Some(first) = new.id(0) else {
            return;
        };
        let above = old.index_of(first).and_then(|index| index.checked_sub(1));
        if let Some(above) = above.and_then(|above| old.id(above)) {
            self.cut_off = goes_on_from(old, above, first).then(|| first.clone());
        }
    }

    /// Whether the message at `index` is text; it counts as read.
    fn is_text(&mut self, window: &ThreadWindow, index: usize) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.read += 1;
        }
        let item = window.row(index);
        item.is_some_and(|item| matches!(item.body, Some(Body::Text(_))))
    }

    /// Forgets rows that left at the front. Returns the pictures they held a part of.
    fn trim<'a>(&mut self, ids: impl Iterator<Item = &'a String>) -> BTreeSet<SharedString> {
        let mut loose = BTreeSet::new();
        for id in ids {
            let Some(row) = self.rows.remove(id) else {
                continue;
            };
            loose.extend(openers(&row).cloned());
            let Some(key) = key_of(id) else {
                continue;
            };
            self.waiting.remove(&key);
            self.sources.remove(&key);
            if !self.lacking.remove(&key) {
                continue;
            }
            let next = key_after(&key).filter(|next| self.is_unresolved(next));
            self.lacking.extend(next);
        }
        loose
    }

    /// Notes the text rows of `range`, about which nothing is known yet, in the order of the window.
    fn add(&mut self, window: &ThreadWindow, range: std::ops::Range<usize>) -> Vec<Key> {
        let mut keys = Vec::new();
        for index in range {
            let Some(id) = window.id(index) else {
                tracing::error!(index, "a new message is missing from its window");
                continue;
            };
            if let Some(key) = key_of(id).filter(|_| self.is_text(window, index)) {
                self.put(&key, Part::Unknown.into());
                keys.push(key);
            }
        }
        keys
    }

    /// Adds the rows whose start came with `older` to `must`; the others stay as they are.
    fn resolve(&mut self, window: &ThreadWindow, older: &[Key], must: &mut BTreeSet<Key>) {
        let firsts: BTreeSet<Key> = self.lacking.iter().chain(older).cloned().collect();
        self.lacking.clear();
        for first in firsts {
            let before = key_before(&first).map(|before| id_of(&before));
            if before.as_ref().is_some_and(|id| self.rows.contains_key(id)) {
                continue;
            }
            if before.is_some_and(|id| window.index_of(&id).is_none()) {
                self.lacking.insert(first);
                continue;
            }
            let keys = std::iter::successors(Some(first), key_after);
            must.extend(keys.take_while(|key| self.is_unresolved(key)));
        }
    }

    fn is_unresolved(&self, key: &Key) -> bool {
        let part = self.part(&id_of(key));
        part.is_some_and(|part| !matches!(part, Part::Known { .. }))
    }

    /// Computes the rows of `must`, and those behind them until one hands on what it did before.
    fn advance(
        &mut self,
        window: &ThreadWindow,
        mut must: BTreeSet<Key>,
        mut pictures: BTreeSet<SharedString>,
    ) -> BTreeSet<String> {
        let mut changed = BTreeSet::new();
        while let Some(first) = must.pop_first() {
            let mut next = Some(first);
            while let Some(key) = next.take() {
                must.remove(&key);
                let id = id_of(&key);
                let after = key_after(&key).filter(|after| self.rows.contains_key(&id_of(after)));
                let row = self.compute(window, &key, &id, after.is_some());
                pictures.extend(openers(&row).cloned());
                let Some(old) = self.put(&key, row) else {
                    continue;
                };
                pictures.extend(openers(&old).cloned());
                let is = &self.rows[&id];
                let is_same = old.hands_on().is_some() && old.hands_on() == is.hands_on();
                if old.part != is.part {
                    changed.insert(id);
                }
                let must_go_on = must
                    .range(key.clone()..)
                    .next()
                    .is_some_and(|more| more.0 == key.0);
                next = after.filter(|_| !is_same || must_go_on);
            }
        }
        changed.extend(self.update_pictures(window, &pictures));
        changed
    }

    fn compute(&mut self, window: &ThreadWindow, key: &Key, id: &str, has_next: bool) -> Row {
        let received = match self.received(window, key, id) {
            Ok(received) => received,
            Err(part) => {
                let before = key_before(key).map(|before| id_of(&before));
                if before.is_none_or(|before| !self.rows.contains_key(&before)) {
                    self.lacking.insert(key.clone());
                }
                return (*part).into();
            }
        };
        let Some(text) = text_of(window, id) else {
            tracing::error!(item = id, "a reply row is missing from its window");
            return Part::Unknown.into();
        };
        step(received, id, text, has_next)
    }

    /// What a row gets from the one before it, or how it is shown without that.
    fn received(&self, window: &ThreadWindow, key: &Key, id: &str) -> Result<HandsOn, Box<Part>> {
        let own = self.rows.get(id);
        let is_source = |row: Option<&Row>| row.is_some_and(|row| row.part == Part::Source);
        let Some(before) = key_before(key).map(|before| id_of(&before)) else {
            return Ok(HandsOn::default());
        };
        let known = match self.rows.get(&before) {
            Some(before) => before.hands_on(),
            None if window.index_of(&before).is_some() => Some(HandsOn::default()),
            // The row before was trimmed; what it handed on cannot change.
            None => own.and_then(Row::received),
        };
        known.ok_or_else(|| {
            Box::new(if is_source(own) || is_source(self.rows.get(&before)) {
                Part::Source
            } else {
                Part::Unknown
            })
        })
    }
}
