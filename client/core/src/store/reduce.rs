use std::sync::Arc;

use super::activity::ACTIVITY_KIND;
use super::bounded::{guide_pr_id, rid};
use super::load::ScopedRows;
use super::request_rows::request_row;
use super::scoped_rows::ScopedRow;
use super::{Inner, SEEN_EVENT_IDS, State};
use crate::sync::Collection;
use crate::v1;
use crate::v1::event::Change;

impl State {
    pub(super) fn project_prune_floor(&self, listing_cut: u64) -> Option<u64> {
        if self.in_flight_project_reads > 0 {
            return None;
        }
        let mut min_applied: Option<u64> = None;
        for status in self.table.statuses() {
            // The journal delivers no projects, and a host may not serve it at all.
            let spec = self.table.spec(&status.interest_id);
            if spec.is_some_and(|spec| spec.collection == Collection::Activity) {
                continue;
            }
            if status.phase != crate::sync::InterestPhase::Live {
                return None;
            }
            let applied = status.applied_cursor?;
            min_applied = Some(min_applied.map_or(applied, |cur| cur.min(applied)));
        }
        Some(min_applied.map_or(listing_cut, |min_c| listing_cut.min(min_c)))
    }
    /// Issues a refresh generation; capture it before calling the peer.
    pub(super) fn begin_refresh(&mut self) -> u64 {
        self.refresh_requests += 1;
        self.refresh_requests
    }

    /// Only an unscoped snapshot advances the global replacement generation; a scoped one orders merges per interest.
    pub(super) fn accept_listing(
        &mut self,
        base: &str,
        interest_id: &str,
        unscoped: bool,
        generation: u64,
    ) -> bool {
        if unscoped {
            self.accept_generation(base, generation)
        } else if self.accept_generation(&format!("{base}:scope:{interest_id}"), generation) {
            let latest = self
                .refresh_scoped_latest
                .entry(base.to_owned())
                .or_insert(0);
            *latest = (*latest).max(generation);
            true
        } else {
            false
        }
    }

    /// Orders reads of one scope (a PR, file or thread) across interests and refreshes, and marks `base` as scoped-merged; a newer global listing of `base` rejects it.
    pub(super) fn accept_scope(&mut self, base: &str, scope: &str, generation: u64) -> bool {
        if self
            .refresh_applied
            .get(base)
            .is_some_and(|&global| generation < global)
        {
            return false;
        }
        if !self.accept_generation(&format!("{base}:id:{scope}"), generation) {
            return false;
        }
        let latest = self
            .refresh_scoped_latest
            .entry(base.to_owned())
            .or_insert(0);
        *latest = (*latest).max(generation);
        true
    }

    /// Installs one interest snapshot of a scoped collection; a complete scoped listing replaces only its scope.
    pub(super) fn install_scoped_listing<T: ScopedRow>(
        &mut self,
        base: &str,
        interest_id: &str,
        unscoped: bool,
        generation: u64,
        listed: ScopedRows<T>,
    ) {
        let ScopedRows {
            rows,
            scope,
            complete,
        } = listed;
        let accepted = match &scope {
            Some(scope) => self.accept_scope(base, scope, generation),
            None => self.accept_listing(base, interest_id, unscoped, generation),
        };
        if !accepted {
            return;
        }
        let replace =
            complete && (scope.is_some() || (unscoped && !self.has_newer_scoped(base, generation)));
        self.view.install_scoped(scope.as_deref(), rows, replace);
    }

    /// Whether a later-issued scoped read of `base` already landed since `generation` started.
    pub(super) fn has_newer_scoped(&self, base: &str, generation: u64) -> bool {
        self.refresh_scoped_latest
            .get(base)
            .is_some_and(|&latest| latest > generation)
    }

    /// Whether a later-issued refresh of `key` already landed.
    pub(super) fn is_superseded(&self, key: &str, generation: u64) -> bool {
        let applied = self.refresh_applied.get(key);
        applied.is_some_and(|&applied| generation < applied)
    }

    /// Records `generation` for `key` unless a later-issued refresh of that key already landed; returns whether it may apply.
    pub(super) fn accept_generation(&mut self, key: &str, generation: u64) -> bool {
        if self.is_superseded(key, generation) {
            return false;
        }
        self.refresh_applied.insert(key.to_owned(), generation);
        true
    }

    /// A guide read may land only when issued after every guide invalidation covering `pr_id`.
    pub(super) fn accept_guide_generation(&mut self, pr_id: &str, generation: u64) -> bool {
        generation >= self.global_guide_invalidated_gen
            && self.accept_generation(&format!("pr_guide:{pr_id}"), generation)
    }

    /// Supersedes guide reads already in flight so they cannot clear the stale mark this invalidation sets.
    fn note_guide_invalidation(&mut self, id: &str) {
        let generation = self.begin_refresh();
        if id.is_empty() {
            self.global_guide_invalidated_gen = generation;
        } else {
            self.refresh_applied
                .insert(format!("pr_guide:{}", guide_pr_id(id)), generation);
        }
    }

    /// Stores `summary` unless a later-issued request for the mission already landed; returns whether it did.
    pub(super) fn apply_roi_summary(
        &mut self,
        mission_id: &str,
        generation: u64,
        summary: v1::MissionRoiSummary,
    ) -> bool {
        if !self.accept_generation(&format!("roi:{mission_id}"), generation) {
            return false;
        }
        Arc::make_mut(&mut self.view.roi_summaries).insert(mission_id.to_owned(), summary);
        true
    }

    fn note_request_event(&mut self, id: &str) {
        if self.seen.insert(id.to_owned()) {
            self.seen_order.push_back(id.to_owned());
            while self.seen_order.len() > SEEN_EVENT_IDS {
                if let Some(old) = self.seen_order.pop_front() {
                    self.seen.remove(&old);
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn apply_event(&mut self, event: v1::Event) {
        self.apply_event_at(event, 0);
    }

    /// Applies the event of the delta at cursor `at`; `applied` is where the interest stands after its whole batch.
    pub(super) fn apply_delta(&mut self, event: v1::Event, at: u64, applied: u64) {
        match event.change {
            // The journal reports what a command did elsewhere, so it never settles the command.
            Some(Change::Activity(row)) => self.view.apply_activity(row, at),
            Some(Change::Deleted(r)) if r.kind == ACTIVITY_KIND => self.view.delete_activity(&r.id),
            _ => self.apply_event_at(event, applied),
        }
    }

    pub(super) fn apply_event_at(&mut self, event: v1::Event, fallback_cursor: u64) {
        let project_cursor = crate::project_sync::event_cursor(&event, fallback_cursor);
        let sched_cursor = (fallback_cursor > 0).then_some(fallback_cursor);
        let Some(change) = event.change else { return };
        if matches!(change, Change::TranscriptItem(_)) {
            self.sync_transcript_epoch();
        }
        let request_row = request_row(event.client_request_id.as_deref(), &change);
        if let Some(id) = event.client_request_id.as_deref()
            && !matches!(change, Change::Receipt(_))
        {
            self.note_request_event(id);
            self.view.change_sent(id, |row, _| *row = None);
        }
        if let Change::Invalidated(r) = &change
            && matches!(r.kind.as_str(), "guides" | "guide")
        {
            self.note_guide_invalidation(&r.id);
        }
        let sched_event = match &change {
            Change::ScheduledTask(task) => Some((true, task.id.clone())),
            Change::Deleted(r) if r.kind == "scheduled_tasks" => Some((false, r.id.clone())),
            _ => None,
        };
        let project_delta = match &change {
            Change::Project(project) => Some((rid(&project.r#ref).to_owned(), true)),
            Change::Deleted(r) if r.kind == "projects" => Some((r.id.clone(), false)),
            _ => None,
        };
        if let Some((ref id, _)) = project_delta
            && !self.project_sync.should_apply_event(id, project_cursor)
        {
            return;
        }
        let receipt_of = match &change {
            Change::Receipt(receipt) => Some(receipt.client_request_id.clone()),
            _ => None,
        };
        // A refused row is counted and marked stale on the view; the stream keeps applying.
        let applied = match change {
            Change::TranscriptItem(item) => self.apply_transcript_row(item),
            change => {
                if let Change::Deleted(r) = &change {
                    self.note_deleted_row(r);
                }
                self.view.apply_change_with_seen(change, &mut self.seen)
            }
        };
        if let Some(id) = receipt_of {
            self.show_sent(&id);
        }
        if applied.is_ok() {
            if let Some((request_id, item_id)) = request_row {
                self.view.note_request_row(&request_id, &item_id);
            }
            if let Some((is_upsert, id)) = sched_event {
                let gen_now = self.begin_refresh();
                if is_upsert {
                    self.scheduled_tasks_watermark
                        .note_upsert(&id, sched_cursor, gen_now);
                } else {
                    self.scheduled_tasks_watermark
                        .note_delete(&id, sched_cursor, gen_now);
                }
            }
            if let Some((id, is_upsert)) = project_delta {
                if is_upsert {
                    self.project_sync.record_upsert(&id, project_cursor);
                } else {
                    self.project_sync.record_delete(&id, project_cursor);
                }
            }
        }
    }
}

pub(super) struct ProjectReadGuard {
    inner: Arc<Inner>,
    active: bool,
}

impl ProjectReadGuard {
    pub(super) fn new(inner: Arc<Inner>) -> Self {
        inner.state.lock().in_flight_project_reads += 1;
        Self {
            inner,
            active: true,
        }
    }

    pub(super) fn finish(&mut self, state: &mut State) {
        if self.active {
            self.active = false;
            state.in_flight_project_reads = state.in_flight_project_reads.saturating_sub(1);
        }
    }
}

impl Drop for ProjectReadGuard {
    fn drop(&mut self) {
        if self.active {
            let mut state = self.inner.state.lock();
            state.in_flight_project_reads = state.in_flight_project_reads.saturating_sub(1);
        }
    }
}
