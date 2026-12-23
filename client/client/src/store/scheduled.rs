use std::collections::BTreeMap;
use std::sync::Arc;

use super::bounded::{admit_rows, collect_rows, upsert_admitted};
use super::load::ScopedRows;
use super::scoped_rows::ScopedRow;
use super::{MAX_SCHEDULED_TASKS, State};
use crate::sync::{Collection, InterestSpec};
use crate::v1;

const MAX_SCHEDULED_TASK_WATERMARK_ENTRIES: usize = MAX_SCHEDULED_TASKS * 2;

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ScheduledTasksFilter<'a> {
    pub(super) project_id: Option<&'a str>,
    pub(super) prefix: Option<&'a str>,
    pub(super) scheduled_task_id: Option<&'a str>,
}

impl<'a> ScheduledTasksFilter<'a> {
    pub(super) fn from_spec(spec: &'a InterestSpec) -> Option<Self> {
        if !matches!(
            spec.collection,
            Collection::All | Collection::ScheduledTasks
        ) {
            return None;
        }
        if spec
            .target
            .mission_id
            .as_deref()
            .is_some_and(|s| !s.is_empty())
            || spec
                .target
                .node_id
                .as_deref()
                .is_some_and(|s| !s.is_empty())
            || spec
                .target
                .thread_id
                .as_deref()
                .is_some_and(|s| !s.is_empty())
            || spec
                .target
                .turn_id
                .as_deref()
                .is_some_and(|s| !s.is_empty())
        {
            return None;
        }
        Some(Self {
            project_id: spec.target.project_id.as_deref().filter(|s| !s.is_empty()),
            prefix: (!spec.filter.is_empty()).then_some(spec.filter.as_str()),
            scheduled_task_id: spec.target.entity_id.as_deref().filter(|s| !s.is_empty()),
        })
    }

    fn is_covering(&self) -> bool {
        self.prefix.is_none() && self.scheduled_task_id.is_none()
    }

    fn matches(&self, task: &v1::ScheduledTask) -> bool {
        self.project_id.is_none_or(|p| task.project_id == p)
            && self.prefix.is_none_or(|pfx| task.id.starts_with(pfx))
            && self.scheduled_task_id.is_none_or(|id| task.id == id)
    }

    fn to_owned(self) -> OwnedScheduledTasksFilter {
        OwnedScheduledTasksFilter {
            project_id: self.project_id.map(str::to_owned),
            prefix: self.prefix.map(str::to_owned),
            scheduled_task_id: self.scheduled_task_id.map(str::to_owned),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct OwnedScheduledTasksFilter {
    project_id: Option<String>,
    prefix: Option<String>,
    scheduled_task_id: Option<String>,
}

impl OwnedScheduledTasksFilter {
    fn matches(&self, task: &v1::ScheduledTask) -> bool {
        self.project_id
            .as_deref()
            .is_none_or(|p| task.project_id == p)
            && self
                .prefix
                .as_deref()
                .is_none_or(|pfx| task.id.starts_with(pfx))
            && self
                .scheduled_task_id
                .as_deref()
                .is_none_or(|id| task.id == id)
    }
}

pub(super) fn covers_scheduled_tasks(spec: &InterestSpec) -> Option<Option<&str>> {
    let filter = ScheduledTasksFilter::from_spec(spec)?;
    filter.is_covering().then_some(filter.project_id)
}

fn trim_cursor_map<K: Ord + Clone>(map: &mut BTreeMap<K, u64>) {
    while map.len() > MAX_SCHEDULED_TASK_WATERMARK_ENTRIES {
        let oldest = map
            .iter()
            .min_by_key(|&(_, &cursor)| cursor)
            .map(|(k, _)| k.clone());
        let Some(key) = oldest else { break };
        map.remove(&key);
    }
}

#[derive(Default)]
pub(super) struct ScheduledTasksWatermark {
    epoch: String,
    global_cursor: Option<u64>,
    scoped_cursors: BTreeMap<String, u64>,
    filtered_cursors: BTreeMap<OwnedScheduledTasksFilter, u64>,
    last_event_gen: u64,
    deleted_at: BTreeMap<String, u64>,
    upserted_at: BTreeMap<String, u64>,
}

impl ScheduledTasksWatermark {
    pub(super) fn observe_epoch(&mut self, epoch: &str) {
        if epoch.is_empty() {
            return;
        }
        if self.epoch.is_empty() {
            self.epoch = epoch.to_owned();
        } else if self.epoch != epoch {
            self.epoch = epoch.to_owned();
            self.global_cursor = None;
            self.scoped_cursors.clear();
            self.filtered_cursors.clear();
            self.deleted_at.clear();
            self.upserted_at.clear();
        }
    }

    fn advance_filtered_cursor(&mut self, filter: ScheduledTasksFilter<'_>, cursor: u64) {
        if cursor == 0 || filter.is_covering() {
            return;
        }
        let key = filter.to_owned();
        let entry = self.filtered_cursors.entry(key).or_insert(0);
        *entry = (*entry).max(cursor);
        trim_cursor_map(&mut self.filtered_cursors);
    }

    fn has_newer_filtered_cursor(&self, task: &v1::ScheduledTask, at_cursor: u64) -> bool {
        self.filtered_cursors
            .iter()
            .any(|(filter, &cursor)| cursor > at_cursor && filter.matches(task))
    }

    pub(super) fn advance_cursor(&mut self, scope: Option<&str>, cursor: u64) {
        if cursor == 0 {
            return;
        }
        match scope {
            None => {
                self.global_cursor = Some(self.global_cursor.map_or(cursor, |c| c.max(cursor)));
            }
            Some(project_id) => {
                let entry = self
                    .scoped_cursors
                    .entry(project_id.to_owned())
                    .or_insert(0);
                *entry = (*entry).max(cursor);
            }
        }
    }

    pub(super) fn note_upsert(&mut self, id: &str, cursor: Option<u64>, generation: u64) {
        self.last_event_gen = self.last_event_gen.max(generation);
        if let Some(cursor) = cursor.filter(|&c| c > 0) {
            if self.deleted_at.get(id).is_some_and(|&del_c| del_c > cursor)
                || self.upserted_at.get(id).is_some_and(|&up_c| up_c > cursor)
            {
                return;
            }
            self.deleted_at.remove(id);
            self.upserted_at.insert(id.to_owned(), cursor);
            trim_cursor_map(&mut self.upserted_at);
        }
    }

    pub(super) fn note_delete(&mut self, id: &str, cursor: Option<u64>, generation: u64) {
        self.last_event_gen = self.last_event_gen.max(generation);
        if let Some(cursor) = cursor.filter(|&c| c > 0) {
            if self.deleted_at.get(id).is_some_and(|&del_c| del_c > cursor)
                || self.upserted_at.get(id).is_some_and(|&up_c| up_c > cursor)
            {
                return;
            }
            self.upserted_at.remove(id);
            self.deleted_at.insert(id.to_owned(), cursor);
            trim_cursor_map(&mut self.deleted_at);
        }
    }

    fn note_listed_row(&mut self, id: &str, cursor: u64) {
        if cursor == 0 {
            return;
        }
        if self
            .deleted_at
            .get(id)
            .is_some_and(|&del_c| del_c >= cursor)
            || self.upserted_at.get(id).is_some_and(|&up_c| up_c > cursor)
        {
            return;
        }
        self.deleted_at.remove(id);
        self.upserted_at.insert(id.to_owned(), cursor);
        trim_cursor_map(&mut self.upserted_at);
    }

    fn covering_cursor(&self, scope: Option<&str>) -> Option<u64> {
        match scope {
            None => self.global_cursor,
            Some(project_id) => match (
                self.global_cursor,
                self.scoped_cursors.get(project_id).copied(),
            ) {
                (Some(g), Some(s)) => Some(g.max(s)),
                (Some(g), None) => Some(g),
                (None, Some(s)) => Some(s),
                (None, None) => None,
            },
        }
    }
}

impl State {
    fn live_scheduled_tasks_cursor(&self, scope: Option<&str>) -> Option<u64> {
        let mut best = self.scheduled_tasks_watermark.covering_cursor(scope);
        for status in self.table.statuses() {
            if status.phase != crate::sync::InterestPhase::Live {
                continue;
            }
            let Some(applied) = status.applied_cursor.filter(|&c| c > 0) else {
                continue;
            };
            let Some(interest_scope) = self
                .table
                .spec(&status.interest_id)
                .and_then(covers_scheduled_tasks)
            else {
                continue;
            };
            if interest_scope.is_none() || interest_scope == scope {
                best = Some(best.map_or(applied, |c| c.max(applied)));
            }
        }
        best
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn install_scheduled_tasks_listing(
        &mut self,
        interest_id: &str,
        filter: Option<ScheduledTasksFilter<'_>>,
        unscoped: bool,
        generation: u64,
        start_epoch: Option<&str>,
        at: Option<&v1::Cursor>,
        listed: ScopedRows<v1::ScheduledTask>,
    ) {
        let ScopedRows {
            rows,
            scope,
            complete,
        } = listed;
        let project_filter = filter.and_then(|f| f.project_id).or(scope.as_deref());
        let is_covering = filter.is_some_and(|f| f.is_covering());
        let mut cursor_pos: Option<u64> = None;
        if let Some(at_cursor) = at {
            let at_epoch = at_cursor.stream_epoch.as_str();
            if !at_epoch.is_empty() {
                let current_epoch = self.table.epoch().filter(|e| !e.is_empty()).or((!self
                    .scheduled_tasks_watermark
                    .epoch
                    .is_empty())
                .then_some(self.scheduled_tasks_watermark.epoch.as_str()));
                if let Some(live_epoch) = current_epoch
                    && live_epoch != at_epoch
                {
                    if start_epoch == Some(at_epoch) {
                        return;
                    }
                    self.scheduled_tasks_watermark.observe_epoch(at_epoch);
                } else {
                    self.scheduled_tasks_watermark.observe_epoch(at_epoch);
                }
            }
            if at_cursor.cursor > 0 || !at_epoch.is_empty() {
                cursor_pos = Some(at_cursor.cursor);
            }
        }

        if let Some(at_cursor) = cursor_pos {
            let covering = self.live_scheduled_tasks_cursor(project_filter);
            if covering.is_some_and(|committed| at_cursor < committed) {
                return;
            }
            let accepted = match (is_covering, project_filter) {
                (true, Some(scope_id)) => {
                    self.accept_scope("scheduled_tasks", scope_id, generation)
                }
                (true, None) => {
                    self.accept_listing("scheduled_tasks", interest_id, unscoped, generation)
                }
                (false, _) => {
                    self.accept_listing("scheduled_tasks", interest_id, false, generation)
                }
            };
            if !accepted {
                return;
            }

            let mut admitted = admit_rows(rows, &mut self.view.rejected_malformed_events);
            if let Some(scope_id) = project_filter {
                let before = admitted.len();
                admitted.retain(|row| row.scope_id() == scope_id);
                self.view.rejected_malformed_events = self
                    .view
                    .rejected_malformed_events
                    .saturating_add((before - admitted.len()) as u64);
            }
            let incoming = collect_rows(admitted);

            let allow_prune = complete
                && filter.is_some_and(|f| {
                    f.project_id.is_some()
                        || f.prefix.is_some()
                        || f.scheduled_task_id.is_some()
                        || (unscoped && !self.has_newer_scoped("scheduled_tasks", generation))
                });
            if allow_prune && let Some(filter) = filter {
                let drop_ids: Vec<String> = self
                    .view
                    .scheduled_tasks
                    .iter()
                    .filter(|(id, existing)| {
                        if !filter.matches(existing) || incoming.contains_key(*id) {
                            return false;
                        }
                        if self
                            .scheduled_tasks_watermark
                            .upserted_at
                            .get(*id)
                            .is_some_and(|&up_c| up_c > at_cursor)
                        {
                            return false;
                        }
                        if filter.project_id.is_none()
                            && self
                                .live_scheduled_tasks_cursor(Some(&existing.project_id))
                                .is_some_and(|c| c > at_cursor)
                        {
                            return false;
                        }
                        if self
                            .scheduled_tasks_watermark
                            .has_newer_filtered_cursor(existing, at_cursor)
                        {
                            return false;
                        }
                        true
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                if !drop_ids.is_empty() {
                    let map = Arc::make_mut(&mut self.view.scheduled_tasks);
                    for id in &drop_ids {
                        map.remove(id);
                    }
                    for id in drop_ids {
                        self.scheduled_tasks_watermark.note_delete(
                            &id,
                            Some(at_cursor),
                            generation,
                        );
                    }
                }
            }

            for (id, row) in incoming {
                if self
                    .scheduled_tasks_watermark
                    .deleted_at
                    .get(&id)
                    .is_some_and(|&del_c| del_c >= at_cursor)
                {
                    continue;
                }
                if project_filter.is_none()
                    && self
                        .live_scheduled_tasks_cursor(Some(&row.project_id))
                        .is_some_and(|c| c > at_cursor)
                {
                    continue;
                }
                if self
                    .scheduled_tasks_watermark
                    .has_newer_filtered_cursor(&row, at_cursor)
                {
                    continue;
                }
                if self
                    .scheduled_tasks_watermark
                    .upserted_at
                    .get(&id)
                    .is_some_and(|&up_c| up_c > at_cursor)
                {
                    continue;
                }
                upsert_admitted(&mut self.view.scheduled_tasks, row);
                self.scheduled_tasks_watermark
                    .note_listed_row(&id, at_cursor);
            }

            if allow_prune {
                if is_covering {
                    self.scheduled_tasks_watermark
                        .advance_cursor(project_filter, at_cursor);
                } else if let Some(filter) = filter {
                    self.scheduled_tasks_watermark
                        .advance_filtered_cursor(filter, at_cursor);
                }
            }
            return;
        }

        if generation < self.scheduled_tasks_watermark.last_event_gen {
            return;
        }
        let accepted = match (is_covering, project_filter) {
            (true, Some(scope_id)) => self.accept_scope("scheduled_tasks", scope_id, generation),
            (true, None) => {
                self.accept_listing("scheduled_tasks", interest_id, unscoped, generation)
            }
            (false, _) => self.accept_listing("scheduled_tasks", interest_id, false, generation),
        };
        if !accepted {
            return;
        }
        let mut admitted = admit_rows(rows, &mut self.view.rejected_malformed_events);
        if let Some(scope_id) = project_filter {
            let before = admitted.len();
            admitted.retain(|row| row.scope_id() == scope_id);
            self.view.rejected_malformed_events = self
                .view
                .rejected_malformed_events
                .saturating_add((before - admitted.len()) as u64);
        }
        let incoming = collect_rows(admitted);
        let allow_prune = complete
            && filter.is_some_and(|f| {
                f.project_id.is_some() || !self.has_newer_scoped("scheduled_tasks", generation)
            });
        if allow_prune && let Some(filter) = filter {
            let drop_ids: Vec<String> = self
                .view
                .scheduled_tasks
                .iter()
                .filter(|(id, existing)| filter.matches(existing) && !incoming.contains_key(*id))
                .map(|(id, _)| id.clone())
                .collect();
            if !drop_ids.is_empty() {
                let map = Arc::make_mut(&mut self.view.scheduled_tasks);
                for id in drop_ids {
                    map.remove(&id);
                }
            }
        }
        for (_, row) in incoming {
            upsert_admitted(&mut self.view.scheduled_tasks, row);
        }
    }
}
