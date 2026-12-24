//! Where a route switch that no message records stands among the dated messages.

use std::ops::Range;

use akort_client::{ThreadWindow, WindowDiff};

use super::mentions::read;

pub(crate) type Timestamp = (i64, i32);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Anchor {
    /// After the last message dated no later than the switch.
    After(String),
    /// Every dated message is later; before the first of them.
    Before(String),
    /// The switch or every message is undated.
    End,
}

pub(super) struct SwitchPlace {
    at: Option<Timestamp>,
    anchor: Anchor,
}

fn date(window: &ThreadWindow, index: usize) -> Option<Timestamp> {
    let (_, item) = read(window, index)?;
    item.occurred_at.map(|at| (at.seconds, at.nanos))
}

fn id(window: &ThreadWindow, index: usize) -> Option<String> {
    window.id(index).cloned()
}

fn last_not_after(window: &ThreadWindow, range: Range<usize>, at: Timestamp) -> Option<Anchor> {
    let index = range
        .rev()
        .find(|index| date(window, *index).is_some_and(|date| date <= at))?;
    id(window, index).map(Anchor::After)
}

/// Only for a range without a message dated at or before the switch.
fn first_dated(window: &ThreadWindow, mut range: Range<usize>) -> Option<Anchor> {
    let index = range.find(|index| date(window, *index).is_some())?;
    id(window, index).map(Anchor::Before)
}

/// Index of the message a route switch at this time goes before; the length of the window puts it last.
pub(crate) fn switch_index(window: &ThreadWindow, at: Option<Timestamp>) -> usize {
    SwitchPlace::find(window, at).index(window)
}

impl SwitchPlace {
    pub(super) fn find(window: &ThreadWindow, at: Option<Timestamp>) -> Self {
        let all = 0..window.len();
        let anchor = at.and_then(|at| {
            last_not_after(window, all.clone(), at).or_else(|| first_dated(window, all))
        });
        Self {
            at,
            anchor: anchor.unwrap_or(Anchor::End),
        }
    }

    pub(super) fn is_for(&self, at: Option<Timestamp>) -> bool {
        self.at == at
    }

    /// Window index the switch goes before; the length of the window puts it last.
    pub(super) fn index(&self, window: &ThreadWindow) -> usize {
        let index = match &self.anchor {
            Anchor::After(id) => window.index_of(id).map(|index| index + 1),
            Anchor::Before(id) => window.index_of(id),
            Anchor::End => None,
        };
        index.unwrap_or(window.len())
    }

    /// Follows the window from `old` to `new`; true when the switch moved among its neighbours.
    pub(super) fn update(
        &mut self,
        old: &ThreadWindow,
        new: &ThreadWindow,
        diff: &WindowDiff,
    ) -> bool {
        let Some(at) = self.at else {
            return false;
        };
        // After the last message it stood at the end; a new message now comes after it.
        let was_last = matches!(&self.anchor, Anchor::After(id) if old.index_of(id) == old.len().checked_sub(1));
        let is_overtaken = was_last && self.index(new) < new.len();
        let next = self.next(old, new, diff, at);
        let Some(next) = next.filter(|next| *next != self.anchor) else {
            return is_overtaken;
        };
        self.anchor = next;
        true
    }

    fn next(
        &self,
        old: &ThreadWindow,
        new: &ThreadWindow,
        diff: &WindowDiff,
        at: Timestamp,
    ) -> Option<Anchor> {
        let search = || Some(Self::find(new, self.at).anchor);
        let WindowDiff::Delta {
            trimmed_front,
            prepended,
            appended,
            changed,
        } = diff
        else {
            return search();
        };
        let is_lost = match &self.anchor {
            Anchor::After(id) | Anchor::Before(id) => new.index_of(id).is_none(),
            Anchor::End => false,
        };
        let was = |index: usize| index + trimmed_front - prepended;
        let mut indices = changed.iter().cloned().flatten();
        if is_lost || indices.any(|index| date(old, was(index)) != date(new, index)) {
            return search();
        }
        let (older, newer) = (0..*prepended, new.len() - appended..new.len());
        if let Some(later) = last_not_after(new, newer.clone(), at) {
            return Some(later);
        }
        if matches!(self.anchor, Anchor::After(_)) {
            return None;
        }
        last_not_after(new, older.clone(), at)
            .or_else(|| first_dated(new, older))
            .or_else(|| match self.anchor {
                Anchor::End => first_dated(new, newer),
                _ => None,
            })
    }
}
