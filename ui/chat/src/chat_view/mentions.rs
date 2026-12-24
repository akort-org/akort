//! Where a conversation first mentions each batch, wake result and worker, and which messages report errors.

use std::collections::HashMap;
use std::ops::Range;

use akort_client::{ThreadWindow, WindowDiff};

use crate::v1::{self, transcript_item::Body};

/// Item IDs, so older pages and new messages leave every entry valid.
#[derive(Default)]
pub(super) struct Mentions {
    /// The first message of each batch, by batch ID.
    pub(super) waves: HashMap<String, String>,
    /// The first message that continues from each wake result, by result ID.
    pub(super) continuations: HashMap<String, String>,
    /// Every spawn notice in message order.
    pub(super) spawns: Vec<Spawn>,
    /// Failed tools and handoffs in message order.
    pub(super) errors: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Spawn {
    pub(super) item: String,
    pub(super) child: String,
}

impl Spawn {
    fn new(item: &str, child: &str) -> Self {
        Self {
            item: item.to_owned(),
            child: child.to_owned(),
        }
    }
}

#[derive(PartialEq, Eq)]
struct Facts<'a> {
    wave: Option<&'a str>,
    continuation: Option<&'a str>,
    child: Option<&'a str>,
    is_error: bool,
}

impl<'a> Facts<'a> {
    fn of(item: &'a v1::TranscriptItem) -> Self {
        let failed = [v1::ToolOutcome::Failed, v1::ToolOutcome::Ambiguous].map(|o| Some(o as i32));
        let (mut continuation, mut child, mut is_error) = (None, None, false);
        match &item.body {
            Some(Body::Spawn(notice)) => child = Some(notice.child_agent_id.as_str()),
            Some(Body::Text(text)) => {
                continuation = text.continuation_ref.as_ref().map(|result| &*result.id);
            }
            Some(Body::Handoff(_)) => is_error = true,
            Some(Body::Tool(tool)) => is_error = failed.contains(&tool.outcome),
            _ => {}
        }
        Self {
            wave: Some(item.wave_id.as_str()).filter(|id| !id.is_empty()),
            continuation,
            child,
            is_error,
        }
    }
}

/// Counts a message read outside rendering it.
pub(super) fn read(window: &ThreadWindow, index: usize) -> Option<(&String, &v1::TranscriptItem)> {
    #[cfg(any(test, feature = "test-support"))]
    akort_ui_kit::scale_counters::visited(akort_ui_kit::scale_counters::Surface::Coordinator, 1);
    Some((window.id(index)?, window.row(index)?))
}

/// Makes `id` the first mention of `key` unless an earlier message is.
fn claim(
    firsts: &mut HashMap<String, String>,
    key: &str,
    id: &str,
    index: usize,
    window: &ThreadWindow,
) -> bool {
    let held = firsts.get(key).and_then(|held| window.index_of(held));
    if held.is_some_and(|held| held <= index) {
        return false;
    }
    firsts.insert(key.to_owned(), id.to_owned());
    true
}

impl Mentions {
    pub(super) fn of(window: &ThreadWindow) -> Self {
        let mut mentions = Self::default();
        mentions.add(window, 0..window.len());
        mentions
    }

    /// Follows the window from `old` to `new`; true when any mention moved, came or went.
    pub(super) fn update(
        &mut self,
        old: &ThreadWindow,
        new: &ThreadWindow,
        diff: &WindowDiff,
    ) -> bool {
        let WindowDiff::Delta {
            trimmed_front,
            prepended,
            appended,
            changed,
        } = diff
        else {
            *self = Self::of(new);
            return true;
        };
        let mut is_changed = *trimmed_front > 0;
        if is_changed && self.lost_an_anchor(new) {
            *self = Self::of(new);
            return true;
        }
        is_changed |= self.add(new, 0..*prepended);
        is_changed |= self.add(new, new.len() - appended..new.len());
        for index in changed.iter().cloned().flatten() {
            let was = read(old, index + trimmed_front - prepended);
            let (Some((_, was)), Some((id, is))) = (was, read(new, index)) else {
                tracing::error!(index, "a changed message is missing from its window");
                continue;
            };
            let (was, is) = (Facts::of(was), Facts::of(is));
            if was == is {
                continue;
            }
            let is_first = |firsts: &HashMap<String, String>, was: Option<&str>, is| {
                was != is && was.and_then(|key| firsts.get(key)) == Some(id)
            };
            // Only a scan finds the next message that names what this one no longer does.
            if is_first(&self.waves, was.wave, is.wave)
                || is_first(&self.continuations, was.continuation, is.continuation)
            {
                *self = Self::of(new);
                return true;
            }
            self.claim_all(&is, id, index, new);
            let spawn = is.child.map(|child| Spawn::new(id, child));
            place(&mut self.spawns, new, index, |spawn| &spawn.item, spawn);
            let error = is.is_error.then(|| id.clone());
            place(&mut self.errors, new, index, |id| id, error);
            is_changed = true;
        }
        is_changed
    }

    /// Drops what the window no longer holds; true when a later message may take over an anchor.
    fn lost_an_anchor(&mut self, window: &ThreadWindow) -> bool {
        let is_held = |id: &String| window.index_of(id).is_some();
        self.spawns.retain(|spawn| is_held(&spawn.item));
        self.errors.retain(is_held);
        let mut anchors = self.waves.values().chain(self.continuations.values());
        !anchors.all(is_held)
    }

    /// Reads the messages of `range`, which `self` has not seen and which lie on one side of the rest.
    fn add(&mut self, window: &ThreadWindow, range: Range<usize>) -> bool {
        let is_front = range.start == 0;
        let (mut spawns, mut errors, mut is_changed) = (Vec::new(), Vec::new(), false);
        for index in range {
            let Some((id, item)) = read(window, index) else {
                tracing::error!(index, "a new message is missing from its window");
                continue;
            };
            let facts = Facts::of(item);
            is_changed |= self.claim_all(&facts, id, index, window);
            spawns.extend(facts.child.map(|child| Spawn::new(id, child)));
            if facts.is_error {
                errors.push(id.clone());
            }
        }
        is_changed |= !spawns.is_empty() || !errors.is_empty();
        let (spawn_at, error_at) = if is_front {
            (0, 0)
        } else {
            (self.spawns.len(), self.errors.len())
        };
        self.spawns.splice(spawn_at..spawn_at, spawns);
        self.errors.splice(error_at..error_at, errors);
        is_changed
    }

    /// Notes the batch and wake result of a message; true when it is the first to name one.
    fn claim_all(
        &mut self,
        facts: &Facts<'_>,
        id: &str,
        index: usize,
        window: &ThreadWindow,
    ) -> bool {
        let mut is_first = false;
        if let Some(wave) = facts.wave {
            is_first |= claim(&mut self.waves, wave, id, index, window);
        }
        if let Some(result) = facts.continuation {
            is_first |= claim(&mut self.continuations, result, id, index, window);
        }
        is_first
    }
}

/// Puts `entry` where message `index` stands in a list in message order, instead of its old entry.
fn place<T>(
    list: &mut Vec<T>,
    window: &ThreadWindow,
    index: usize,
    id_of: impl Fn(&T) -> &String,
    entry: Option<T>,
) {
    let index_of = |held: &T| window.index_of(id_of(held));
    let at = list.partition_point(|held| index_of(held).is_some_and(|held| held < index));
    let is_listed = list.get(at).and_then(index_of) == Some(index);
    list.splice(at..at + usize::from(is_listed), entry);
}
