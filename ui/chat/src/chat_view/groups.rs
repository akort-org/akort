//! The Coordinator's batches, worker cards and route switch, placed among the messages that mention them.

use std::collections::{BTreeMap, HashMap, HashSet};

use akort_client::{ThreadWindow, WindowDiff};
use gpui::SharedString;

use super::mentions::Mentions;
use super::model::{ChatModel, CoordinatorModel, RouteSwitch};
use super::route_switch::SwitchPlace;
use super::rows::{Extra, ItemRow, Mark, RowId, Sparse};
use crate::coordinator::JumpFilter;
use crate::v1;
use akort_ui_kit::theme::AgentState;
use akort_ui_session::session::DesktopSession;

/// Workers without a spawn notice are listed up to this many per group; the Tree has the rest.
const UNANNOUNCED_WORKER_LIMIT: usize = 8;

/// Workers of each batch, or of none, that no spawn notice announced.
type Unannounced<'a> = HashMap<Option<&'a str>, Vec<&'a str>>;

#[derive(Default)]
pub(super) struct Groups {
    mentions: Mentions,
    switch: Option<SwitchPlace>,
}

fn shared(id: &str) -> SharedString {
    SharedString::from(id.to_owned())
}

fn worker(id: &str) -> RowId {
    RowId::Worker(shared(id))
}

/// Marks by window index, and the rows after the last message.
#[derive(Default)]
struct Draft {
    marks: BTreeMap<usize, Mark>,
    end: Vec<Extra>,
}

impl Draft {
    /// Rows go before message `index`, or to the end when there is none.
    fn before(&mut self, index: usize, messages: usize) -> &mut Vec<Extra> {
        if index < messages {
            &mut self.marks.entry(index).or_default().before
        } else {
            &mut self.end
        }
    }
}

fn push_workers(rows: &mut Vec<Extra>, batch: Option<&str>, workers: &[&str]) {
    let listed = workers.iter().take(UNANNOUNCED_WORKER_LIMIT);
    rows.extend(listed.map(|id| Extra::from(worker(id))));
    let hidden_workers = workers.len().saturating_sub(UNANNOUNCED_WORKER_LIMIT);
    if hidden_workers > 0 {
        rows.push(Extra {
            id: RowId::MoreWorkers(batch.map(shared)),
            hidden_workers,
        });
    }
}

impl Groups {
    /// Follows the window from `old` to the model's; true when `rows` would differ.
    pub(super) fn update(
        &mut self,
        old: &ThreadWindow,
        model: &ChatModel,
        switch: Option<&RouteSwitch>,
        diff: &WindowDiff,
    ) -> bool {
        let new = &*model.window;
        let had_handoff = old.latest_handoff().is_some();
        let mut is_changed = self.mentions.update(old, new, diff);
        is_changed |= had_handoff != new.latest_handoff().is_some();
        let at = switch.map(|switch| switch.occurred_at);
        match (&mut self.switch, at) {
            (Some(place), Some(at)) if place.is_for(at) => {
                is_changed |= place.update(old, new, diff)
            }
            (None, None) => {}
            (place, at) => {
                *place = at.map(|at| SwitchPlace::find(new, at));
                is_changed = true;
            }
        }
        is_changed
    }

    /// Whether a list of errors has any row; a handoff is an error, and without one the switch shows.
    pub(super) fn has_errors(&self) -> bool {
        !self.mentions.errors.is_empty() || self.switch.is_some()
    }

    /// `origin` is the key of the first message; `waiting` are the messages that do not show yet.
    pub(super) fn rows(
        &self,
        window: &ThreadWindow,
        of: &CoordinatorModel,
        origin: i64,
        waiting: &[usize],
    ) -> Sparse {
        let messages = window.len();
        let mut draft = Draft::default();
        if of.filter != JumpFilter::Decisions
            && window.latest_handoff().is_none()
            && let (Some(switch), Some(place)) = (&of.route_switch, &self.switch)
        {
            let row = Extra::from(RowId::RouteSwitch(switch.key.clone()));
            let index = place.index(window);
            draft
                .before(self.next_shown(window, of.filter, index), messages)
                .push(row);
        }
        if of.filter == JumpFilter::Errors {
            for id in &self.mentions.errors {
                if let Some(index) = window.index_of(id) {
                    draft.marks.entry(index).or_default().item = ItemRow::Shown;
                }
            }
        } else {
            self.place_groups(&mut draft, window, of);
            for index in waiting {
                draft.marks.entry(*index).or_default().item = ItemRow::Hidden;
            }
        }
        let marks = draft.marks.into_iter().map(|(index, mark)| {
            let index = i64::try_from(index).expect("a window has fewer rows than i64 counts");
            (origin + index, mark)
        });
        Sparse::new(of.filter != JumpFilter::Errors, marks, draft.end)
    }

    /// The first message at `index` or after it that `filter` lists.
    fn next_shown(&self, window: &ThreadWindow, filter: JumpFilter, index: usize) -> usize {
        if filter != JumpFilter::Errors {
            return index;
        }
        let index_of = |id: &String| window.index_of(id);
        let errors = &self.mentions.errors;
        let next = errors.partition_point(|id| index_of(id).is_some_and(|held| held < index));
        errors.get(next).and_then(index_of).unwrap_or(window.len())
    }

    fn place_groups(&self, draft: &mut Draft, window: &ThreadWindow, of: &CoordinatorModel) {
        let messages = window.len();
        let shows_workers = of.filter == JumpFilter::Latest;
        let batches = self.anchored_batches(window, of);
        let unannounced = if shows_workers {
            self.unannounced_workers(of, &batches)
        } else {
            HashMap::new()
        };
        if let Some(loose) = unannounced.get(&None) {
            push_workers(&mut draft.end, None, loose);
        }
        for (wave_id, index) in batches {
            let rows = draft.before(index, messages);
            rows.push(RowId::Batch(shared(wave_id)).into());
            if let Some(members) = unannounced.get(&Some(wave_id)) {
                push_workers(rows, Some(wave_id), members);
            }
        }
        let mut announced = HashSet::new();
        for spawn in &self.mentions.spawns {
            let Some(index) = window.index_of(&spawn.item) else {
                tracing::error!(item = %spawn.item, "a listed spawn notice is not loaded");
                continue;
            };
            draft.marks.entry(index).or_default().item =
                if shows_workers && announced.insert(&spawn.child) {
                    ItemRow::As(worker(&spawn.child))
                } else {
                    ItemRow::Hidden
                };
        }
    }

    /// The thread's batches in generation order with the message each precedes, never out of that order.
    fn anchored_batches<'a>(
        &self,
        window: &ThreadWindow,
        of: &'a CoordinatorModel,
    ) -> Vec<(&'a str, usize)> {
        let mut spawned: HashMap<&str, usize> = HashMap::new();
        for spawn in &self.mentions.spawns {
            let wave = of
                .agents
                .get(&spawn.child)
                .and_then(|child| child.wave_id.as_deref());
            if let (Some(wave), Some(index)) = (wave, window.index_of(&spawn.item)) {
                spawned.entry(wave).or_insert(index);
            }
        }
        let first = |firsts: &HashMap<String, String>, key: &str| window.index_of(firsts.get(key)?);
        // Waves carry no start time, so a batch with no trace goes last.
        let anchor = |id: &str, wave: &v1::Wave| {
            let named = first(&self.mentions.waves, id).into_iter();
            named.chain(spawned.get(id).copied()).min().or_else(|| {
                let result = wave.wake_receipt.as_ref()?.result.as_ref()?;
                first(&self.mentions.continuations, &result.id).filter(|_| !result.id.is_empty())
            })
        };
        let own = of
            .waves
            .iter()
            .filter(|(_, wave)| wave.parent_id == *of.root_id);
        let mut waves: Vec<(&String, &v1::Wave)> = own.collect();
        waves.sort_by_key(|(id, wave)| (wave.generation, *id));
        let mut limit = window.len();
        let mut batches: Vec<(&str, usize)> = waves
            .into_iter()
            .rev()
            .map(|(id, wave)| {
                limit = anchor(id, wave).map_or(limit, |index| limit.min(index));
                (id.as_str(), limit)
            })
            .collect();
        batches.reverse();
        batches
    }

    /// Unfinished work first in each group.
    fn unannounced_workers<'a>(
        &self,
        of: &'a CoordinatorModel,
        batches: &[(&'a str, usize)],
    ) -> Unannounced<'a> {
        let known: HashSet<&str> = batches.iter().map(|(id, _)| *id).collect();
        let spawns = self.mentions.spawns.iter();
        let announced: HashSet<&str> = spawns.map(|spawn| spawn.child.as_str()).collect();
        let mut workers: Vec<(bool, &str, Option<&str>)> = of
            .agents
            .iter()
            .filter(|(id, agent)| {
                agent.parent_id.as_deref() == Some(&*of.root_id) && !announced.contains(id.as_str())
            })
            .map(|(id, agent)| {
                let is_finished = matches!(
                    DesktopSession::agent_state(agent),
                    Some(AgentState::Done | AgentState::Failed | AgentState::Stopped)
                );
                let batch = agent.wave_id.as_deref().filter(|id| known.contains(id));
                (is_finished, id.as_str(), batch)
            })
            .collect();
        workers.sort_unstable();
        let mut groups = Unannounced::new();
        for (_, id, batch) in workers {
            groups.entry(batch).or_default().push(id);
        }
        groups
    }
}
