use std::collections::BTreeSet;
use std::sync::Arc;

use crate::store::activity::ACTIVITY_KIND;
use crate::store::bounded::{
    BoundedRow, check_row, collect_rows, guide_pr_id, keep_newer, remove_row, rid, rrev,
    stale_or_unchanged, unindex_item, upsert, upsert_admitted,
};
use crate::store::replay::receipt_phase;
use crate::store::validate::check_owner_request;
use crate::store::{
    MAX_IMPORT_ITEMS, MAX_REQUESTS_RESIDENCY, ROUTE_EVENT_RESIDENCY, StoreSnapshot,
};
use crate::v1::event::Change;
use crate::{ClientError, v1};

impl StoreSnapshot {
    /// Applies one change; a refused malformed row is already counted and marked stale, so the error is dropped.
    pub fn apply_change(&mut self, change: Change) {
        let _ = self.try_apply_change(change);
    }

    pub fn try_apply_change(&mut self, change: Change) -> Result<(), ClientError> {
        let mut seen = BTreeSet::new();
        self.apply_change_with_seen(change, &mut seen)
    }

    pub(in crate::store) fn mark_stale(&mut self, kind: &str) {
        if !self.stale.contains(kind) {
            Arc::make_mut(&mut self.stale).insert(kind.to_owned());
        }
    }

    pub(in crate::store) fn note_rejection<T>(
        &mut self,
        result: Result<T, ClientError>,
    ) -> Result<T, ClientError> {
        if result.is_err() {
            self.rejected_malformed_events = self.rejected_malformed_events.saturating_add(1);
        }
        result
    }

    pub(in crate::store) fn apply_change_with_seen(
        &mut self,
        change: Change,
        seen: &mut BTreeSet<String>,
    ) -> Result<(), ClientError> {
        match change {
            Change::Project(project) => {
                let checked = check_row(&project);
                if checked.is_err() {
                    self.mark_stale("projects");
                }
                self.note_rejection(checked)?;
                let before = Arc::clone(&self.projects);
                upsert_admitted(&mut self.projects, project);
                self.note_projects_since(&before);
            }
            Change::Agent(a) => {
                let (id, rev) = (rid(&a.r#ref).to_owned(), rrev(&a.r#ref));
                if !id.is_empty() && !self.agents.contains_key(&id) {
                    self.raise_design_gate_epoch();
                }
                upsert(&mut self.agents, &id, rev, a, |x| rrev(&x.r#ref));
            }
            Change::Mission(m) => {
                let (id, rev) = (rid(&m.r#ref).to_owned(), rrev(&m.r#ref));
                upsert(&mut self.missions, &id, rev, m, |x| rrev(&x.r#ref));
            }
            Change::Wave(w) => {
                let (id, rev) = (rid(&w.r#ref).to_owned(), rrev(&w.r#ref));
                upsert(&mut self.waves, &id, rev, w, |x| rrev(&x.r#ref));
            }
            Change::QueueItem(q) => {
                let (id, rev) = (rid(&q.r#ref).to_owned(), rrev(&q.r#ref));
                upsert(&mut self.queue, &id, rev, q, |x| rrev(&x.r#ref));
            }
            Change::TranscriptItem(t) => {
                self.apply_transcript_item(t)?;
            }
            Change::OwnerRequest(r) => {
                let checked = check_owner_request(&r);
                if checked.is_err() {
                    self.mark_stale("requests");
                }
                self.note_rejection(checked)?;
                self.upsert_request(r);
            }
            Change::PlanNode(n) => {
                let (id, rev) = (n.id.clone(), n.revision);
                if stale_or_unchanged(&self.plan_nodes, &id, rev, &n, |x| x.revision) {
                    return Ok(());
                }
                // A finished step differs from an unfinished one only in its revision.
                self.raise_design_gate_epoch();
                remove_row(&mut self.lane_gates, n.id.as_str());
                upsert(&mut self.plan_nodes, &id, rev, n, |x| x.revision);
            }
            Change::Edge(e) => {
                let (id, rev) = (rid(&e.r#ref).to_owned(), rrev(&e.r#ref));
                upsert(&mut self.plan_edges, &id, rev, e, |x| rrev(&x.r#ref));
            }
            Change::Finding(f) => {
                let (id, rev) = (rid(&f.r#ref).to_owned(), rrev(&f.r#ref));
                if stale_or_unchanged(&self.findings, &id, rev, &f, |x| rrev(&x.r#ref)) {
                    return Ok(());
                }
                remove_row(&mut self.lane_gates, f.lane_id.as_str());
                upsert(&mut self.findings, &id, rev, f, |x| rrev(&x.r#ref));
            }
            Change::Pin(p) => {
                let (id, rev) = (p.agent_id.clone(), p.generation);
                upsert(&mut self.pins, &id, rev, p, |x| x.generation);
            }
            Change::Account(a) => {
                let (id, rev) = (rid(&a.r#ref).to_owned(), rrev(&a.r#ref));
                upsert(&mut self.accounts, &id, rev, a, |x| rrev(&x.r#ref));
            }
            Change::QuotaWindow(q) => {
                let (id, rev) = (rid(&q.r#ref).to_owned(), rrev(&q.r#ref));
                upsert(&mut self.quotas, &id, rev, q, |x| rrev(&x.r#ref));
            }
            Change::RouteEvent(e) => {
                let (id, rev) = (rid(&e.r#ref).to_owned(), rrev(&e.r#ref));
                upsert(&mut self.route_events, &id, rev, e, |x| rrev(&x.r#ref));
                if self.route_events.len() > ROUTE_EVENT_RESIDENCY {
                    let events = Arc::make_mut(&mut self.route_events);
                    while events.len() > ROUTE_EVENT_RESIDENCY {
                        events.pop_first();
                    }
                }
            }
            Change::Environment(e) => {
                let (id, rev) = (rid(&e.r#ref).to_owned(), rrev(&e.r#ref));
                upsert(&mut self.environments, &id, rev, e, |x| rrev(&x.r#ref));
            }
            Change::ConnectionRoute(r) => {
                let (id, rev) = (rid(&r.r#ref).to_owned(), rrev(&r.r#ref));
                upsert(&mut self.connection_routes, &id, rev, r, |x| rrev(&x.r#ref));
            }
            Change::PullRequest(pr) => {
                let (id, rev) = (rid(&pr.r#ref).to_owned(), rrev(&pr.r#ref));
                if stale_or_unchanged(&self.prs, &id, rev, &pr, |x| rrev(&x.r#ref)) {
                    return Ok(());
                }
                remove_row(&mut self.lane_gates, pr.lane_id.as_str());
                upsert(&mut self.prs, &id, rev, pr, |x| rrev(&x.r#ref));
            }
            Change::Receipt(r) => {
                self.note_rejection(receipt_phase(&r))?;
                self.reduce_receipt(r, seen);
            }
            Change::RecoveryBatch(b) => self.apply_recovery_batch(b),
            Change::RecoveryLead(l) => {
                Arc::make_mut(&mut self.recovery_leads)
                    .insert((l.recovery_id.clone(), l.lead_id.clone()), l);
            }
            Change::ScheduledTask(task) => {
                if let Err(error) = check_row(&task) {
                    self.rejected_malformed_events =
                        self.rejected_malformed_events.saturating_add(1);
                    self.mark_stale("scheduled_tasks");
                    return Err(error);
                }
                upsert_admitted(&mut self.scheduled_tasks, task);
            }
            Change::Activity(row) => {
                let error = "an activity row is checked against its delta, which is missing here";
                return self.refuse_activity(&row, ClientError::InvalidArgument(error.into()));
            }
            Change::Deleted(r) if r.kind == ACTIVITY_KIND => self.delete_activity(&r.id),
            Change::Deleted(r) => self.delete(&r),
            // Not `stale`: no read removes a kind from there.
            Change::Invalidated(r) if r.kind == "update_status" => {
                self.update_status_invalidations =
                    self.update_status_invalidations.saturating_add(1);
            }
            Change::Invalidated(r) if matches!(r.kind.as_str(), "guides" | "guide") => {
                if r.id.is_empty() {
                    self.mark_stale("guides");
                } else {
                    let pr_id = guide_pr_id(&r.id);
                    if !self.stale_pr_guides.contains(pr_id) {
                        Arc::make_mut(&mut self.stale_pr_guides).insert(pr_id.to_owned());
                    }
                }
            }
            Change::Invalidated(r) => {
                // These raise the epoch instead: no read removes a kind from `stale`.
                if matches!(
                    r.kind.as_str(),
                    "file_lock" | "file_locks" | "design_gate" | "design_gates"
                ) {
                    self.raise_design_gate_epoch();
                } else {
                    self.mark_stale(&r.kind);
                }
                if !self.lane_gates.is_empty()
                    && matches!(
                        r.kind.as_str(),
                        "pull_request"
                            | "prs"
                            | "landing_stage"
                            | "landing_stages"
                            | "file_lock"
                            | "file_locks"
                            | "lane_gate"
                            | "lane_gates"
                    )
                {
                    Arc::make_mut(&mut self.lane_gates).clear();
                }
            }
        }
        Ok(())
    }

    /// Upserts a request and keeps `resolved_request_ids` in step; above the residency cap only resolved rows are evicted.
    fn upsert_request(&mut self, r: v1::OwnerRequest) {
        let (id, rev) = (rid(&r.r#ref).to_owned(), rrev(&r.r#ref));
        if id.is_empty() {
            tracing::warn!(source_id = %r.source_id, "owner request without an id dropped");
            return;
        }
        if stale_or_unchanged(&self.requests, &id, rev, &r, |x| rrev(&x.r#ref)) {
            return;
        }
        let unanswered_before = self.unanswered_requests();
        let resolved = r.resolution.is_some();
        Arc::make_mut(&mut self.requests).insert(id.clone(), r);
        self.index_request(&id, resolved);
        self.evict_resolved_requests(&id);
        let unanswered = self.unanswered_requests();
        if unanswered_before <= MAX_REQUESTS_RESIDENCY && unanswered > MAX_REQUESTS_RESIDENCY {
            tracing::warn!(
                unanswered,
                cap = MAX_REQUESTS_RESIDENCY,
                "unanswered owner requests exceed the residency cap; all are kept"
            );
        }
    }

    fn unanswered_requests(&self) -> usize {
        self.requests
            .len()
            .saturating_sub(self.indexes.resolved_request_ids.len())
    }

    /// Evicts resolved requests, lowest key first, until the cap holds or only `written` and unanswered rows are left.
    fn evict_resolved_requests(&mut self, written: &str) {
        while self.requests.len() > MAX_REQUESTS_RESIDENCY {
            let mut resolved = self.indexes.resolved_request_ids.iter();
            let Some(victim) = resolved.find(|id| *id != written).cloned() else {
                return;
            };
            Arc::make_mut(&mut self.indexes.resolved_request_ids).remove(&victim);
            Arc::make_mut(&mut self.requests).remove(&victim);
            tracing::debug!(
                request_id = %victim,
                cap = MAX_REQUESTS_RESIDENCY,
                "resolved owner request evicted at the residency cap"
            );
        }
    }

    pub(super) fn index_request(&mut self, id: &str, resolved: bool) {
        if id.is_empty() || self.indexes.resolved_request_ids.contains(id) == resolved {
            return;
        }
        let index = Arc::make_mut(&mut self.indexes.resolved_request_ids);
        if resolved {
            index.insert(id.to_owned());
        } else {
            index.remove(id);
        }
    }

    /// Inserts an admitted import item, keeping `import_items_by_manifest` in step through moves and cap evictions.
    pub(in crate::store) fn upsert_import_item(&mut self, item: v1::ImportItem) {
        let Some(key) = item.row_key() else { return };
        let previous = match self.import_items.get(&key) {
            Some(current) if current.row_revision() > item.row_revision() || *current == item => {
                return;
            }
            current => current.map(|c| c.manifest_id.clone()),
        };
        let items = Arc::make_mut(&mut self.import_items);
        let index = Arc::make_mut(&mut self.indexes.import_items_by_manifest);
        match previous {
            Some(manifest_id) => unindex_item(index, &manifest_id, &key),
            None => {
                while items.len() >= MAX_IMPORT_ITEMS {
                    let Some((evicted, row)) = items.pop_first() else {
                        break;
                    };
                    unindex_item(index, &row.manifest_id, &evicted);
                }
            }
        }
        index
            .entry(item.manifest_id.clone())
            .or_default()
            .insert(key.clone());
        items.insert(key, item);
    }

    pub(super) fn remove_import_item(&mut self, id: &str) {
        let Some(manifest_id) = self.import_items.get(id).map(|i| i.manifest_id.clone()) else {
            return;
        };
        Arc::make_mut(&mut self.import_items).remove(id);
        unindex_item(
            Arc::make_mut(&mut self.indexes.import_items_by_manifest),
            &manifest_id,
            id,
        );
    }

    /// Drops one manifest's indexed items in `O(k log N)`, never scanning other manifests' items.
    pub(super) fn remove_manifest_items(&mut self, manifest_id: &str) {
        if !self
            .indexes
            .import_items_by_manifest
            .contains_key(manifest_id)
        {
            return;
        }
        let children = Arc::make_mut(&mut self.indexes.import_items_by_manifest)
            .remove(manifest_id)
            .unwrap_or_default();
        let items = Arc::make_mut(&mut self.import_items);
        for id in children {
            items.remove(&id);
        }
    }

    /// Replaces one manifest's admitted items via the index; a newer cached row survives the listing.
    pub(in crate::store) fn replace_manifest_items(
        &mut self,
        manifest_id: &str,
        rows: Vec<v1::ImportItem>,
    ) {
        let mut next = collect_rows(rows);
        keep_newer(&self.import_items, &mut next);
        let current = self.indexes.import_items_by_manifest.get(manifest_id);
        let unchanged = current.map_or(0, BTreeSet::len) == next.len()
            && next
                .iter()
                .all(|(key, row)| self.import_items.get(key) == Some(row));
        if unchanged {
            return;
        }
        self.remove_manifest_items(manifest_id);
        for row in next.into_values() {
            self.upsert_import_item(row);
        }
    }

    /// Accepts a batch only when its revision does not go backwards.
    pub(in crate::store) fn apply_recovery_batch(&mut self, batch: v1::RecoveryBatch) {
        if self
            .recovery_batches
            .get(&batch.recovery_id)
            .is_some_and(|current| current.revision > batch.revision)
        {
            return;
        }
        Arc::make_mut(&mut self.recovery_batches).insert(batch.recovery_id.clone(), batch);
    }
}
