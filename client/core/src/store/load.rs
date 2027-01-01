use std::collections::BTreeSet;
use std::sync::{Arc, Weak};
use std::time::Duration;

use super::activity::check_answer;
use super::bounded::{admit_rows, rid, rrev, upsert};
use super::design_gates::LockListing;
use super::listing::{ListReport, ListSource};
use super::page_reads::PageRead;
use super::reduce::ProjectReadGuard;
use super::scheduled::{ScheduledTasksFilter, covers_scheduled_tasks};
use super::stream::backoff;
use super::transcript_tail::{TranscriptTail, whole_thread};
use super::{Inner, PagedList, ProviderListing, State};
use crate::sync::{Collection, LoadFailure, SyncAction};
use crate::v1::event::Change;
use crate::{ClientError, v1};

/// A read the host keeps owner-only for this viewer hydrates nothing; any other error fails the load.
pub(super) fn optional<T>(result: Result<T, ClientError>) -> Result<Option<T>, ClientError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(ClientError::OwnerOnly(_) | ClientError::Unauthorized(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Rows of one snapshot page set, applied atomically with the buffered deltas.
#[allow(clippy::large_enum_variant)]
pub(super) enum Loaded {
    Change(Change),
    /// How complete one of the lists of this load is.
    List(ListReport),
    TranscriptTail(TranscriptTail),
    Projects {
        rows: Vec<v1::Project>,
        complete: bool,
        cut: u64,
        scoped_project_id: Option<String>,
    },
    Policy(v1::FallbackPolicy),
    Harness(v1::Harness),
    Model(v1::Model),
    Pool(v1::Pool),
    FileLock(v1::FileLock),
    UsageSample(v1::UsageSample),
    UsagePagesComplete(bool),
    AccountSources(Vec<v1::AccountSource>, bool, Option<String>),
    /// Apart from the account rows, because a host that refuses those still says why.
    Providers(ProviderListing),
    ImportManifests(Vec<v1::ImportManifest>, bool),
    ThreadReadGrants(Vec<v1::ThreadReadGrant>, bool),
    TabBindings(Vec<v1::BrowserTabBinding>, bool),
    UpdateStatus(v1::UpdateStatus),
    PrChecks(ScopedRows<v1::PrCheck>),
    PrThreads(ScopedRows<v1::ReviewThread>),
    PrChanges(ScopedRows<v1::ChangedFile>),
    PrHunks(ScopedRows<v1::Hunk>),
    Markers(ScopedRows<v1::Marker>),
    ScheduledTasks(ScopedRows<v1::ScheduledTask>, Option<v1::Cursor>),
    Activity(v1::ActivityJournal),
}

/// One listing of a scoped collection: `scope` is the PR, file or thread id the interest targets, if any.
pub(super) struct ScopedRows<T> {
    pub(super) rows: Vec<T>,
    pub(super) scope: Option<String>,
    pub(super) complete: bool,
}

impl<T> ScopedRows<T> {
    pub(super) fn new(listed: PagedList<T>, scope: Option<String>) -> Self {
        Self {
            rows: listed.rows,
            scope,
            complete: listed.complete,
        }
    }
}

pub(super) fn scope_of(id: Option<&str>) -> Option<String> {
    id.filter(|id| !id.is_empty()).map(str::to_owned)
}

/// Holds the store only once `delay` is over, and leaves an interest that has started over since then alone.
async fn load_again(weak: Weak<Inner>, interest_id: String, generation: u64, delay: Duration) {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let Some(inner) = weak.upgrade() else { return };
    let mut state = inner.state.lock();
    if state.table.is_current(&interest_id, generation)
        && let Some(frame) = state.table.rebase(&interest_id)
    {
        state.follow_feeds();
        state.send(frame);
    }
}

impl Inner {
    /// Publishes a permanent failure, and starts any other load over after a growing delay.
    fn end_failed_load(
        self: &Arc<Self>,
        interest_id: String,
        generation: u64,
        error: &ClientError,
    ) {
        let mut state = self.state.lock();
        let failure = state.table.load_failed(&interest_id, generation, error);
        let spec = state.table.spec(&interest_id);
        let is_journal = spec.is_some_and(|spec| spec.collection == Collection::Activity);
        let is_news = failure.is_some() && is_journal && state.view.note_activity_load_failed();
        match failure {
            None => {}
            Some(LoadFailure::Stop(frame)) => {
                tracing::error!(%error, interest = %interest_id, "snapshot load failed for good; the next connection tries again");
                state.send(*frame);
                self.publish(&mut state);
            }
            Some(LoadFailure::Retry { attempt }) => {
                let delay = backoff(attempt);
                tracing::warn!(%error, interest = %interest_id, attempt, ?delay, "snapshot load failed; starting over");
                if is_news {
                    self.publish(&mut state);
                }
                let weak = Arc::downgrade(self);
                tokio::spawn(load_again(weak, interest_id, generation, delay));
            }
        }
    }

    pub(super) async fn load_snapshot(
        self: Arc<Self>,
        interest_id: String,
        generation: u64,
        cut: u64,
    ) {
        let Some(spec) = self.state.lock().table.spec(&interest_id).cloned() else {
            return;
        };
        let (epoch, generation_fetch, page_read) = {
            let mut state = self.state.lock();
            (
                state.table.epoch().map(str::to_owned),
                state.begin_refresh(),
                whole_thread(&spec).map(|id| PageRead::for_interest(&self, &mut state, id)),
            )
        };
        let unscoped = spec.is_unscoped();
        let mut read_guard = matches!(spec.collection, Collection::All | Collection::Projects)
            .then(|| ProjectReadGuard::new(self.clone()));
        let loaded = match self.fetch(&spec, generation, cut, epoch.clone()).await {
            Ok(loaded) => loaded,
            Err(error) => {
                drop(read_guard);
                self.end_failed_load(interest_id, generation, &error);
                return;
            }
        };
        {
            let mut state = self.state.lock();
            if let Some(guard) = read_guard.as_mut() {
                guard.finish(&mut state);
            }
            if !state.table.is_current(&interest_id, generation) {
                return;
            }
            let (rows, at) = loaded;
            if let Some(ended) = epoch.as_deref()
                && page_read.is_some()
                && at.as_ref().is_some_and(|at| at.stream_epoch == ended)
                && state.table.epoch() != Some(ended)
            {
                tracing::warn!(interest = %interest_id, %ended, "newest page is from an ended stream epoch; loading again");
                if let Some(frame) = state.table.rebase(&interest_id) {
                    state.follow_feeds();
                    state.send(frame);
                }
                return;
            }
            let refused = rows.iter().find_map(|row| match row {
                Loaded::Activity(journal) => {
                    let subscribed = state.table.subscribed_epoch(&interest_id);
                    check_answer(journal, subscribed, cut).err()
                }
                _ => None,
            });
            if let Some(error) = refused {
                drop(state);
                self.end_failed_load(interest_id, generation, &error);
                return;
            }
            if let Some(ep) = at.as_ref().map(|c| c.stream_epoch.clone()) {
                state.table.observe_epoch(&ep);
                state.scheduled_tasks_watermark.observe_epoch(&ep);
                state.project_sync.observe_epoch(&ep);
            }
            state.follow_epoch();
            let Some(SyncAction::Apply { cursor, events, .. }) =
                state.table.snapshot_installed(&interest_id, generation)
            else {
                return;
            };
            state.follow_feeds();
            let mut listed_locks = Vec::new();
            let mut listed_nodes = BTreeSet::new();
            for row in rows {
                match row {
                    Loaded::Change(change) => {
                        if let Change::PlanNode(node) = &change {
                            listed_nodes.insert(node.id.clone());
                        }
                        let State { view, seen, .. } = &mut *state;
                        let _ = view.apply_change_with_seen(change, seen);
                    }
                    Loaded::List(report) => {
                        let source = ListSource::interest(&interest_id, unscoped, generation_fetch);
                        state.note_list(report, source);
                    }
                    Loaded::TranscriptTail(tail) => {
                        state.note_transcript_tail(tail, generation_fetch);
                    }
                    Loaded::Projects {
                        rows,
                        complete,
                        cut: listing_cut,
                        scoped_project_id,
                    } => {
                        let accepted = match &scoped_project_id {
                            Some(pid) => state.accept_scope("projects", pid, generation_fetch),
                            None => state.accept_listing(
                                "projects",
                                &interest_id,
                                unscoped,
                                generation_fetch,
                            ),
                        };
                        if accepted {
                            let replace = complete
                                && match &scoped_project_id {
                                    Some(_) => spec.filter.is_empty(),
                                    None => {
                                        unscoped
                                            && !state.has_newer_scoped("projects", generation_fetch)
                                    }
                                };
                            let prune_floor = state.project_prune_floor(listing_cut);
                            let State {
                                view, project_sync, ..
                            } = &mut *state;
                            let admitted = admit_rows(rows, &mut view.rejected_malformed_events);
                            let before = Arc::clone(&view.projects);
                            project_sync.reconcile_listing(
                                &mut view.projects,
                                admitted,
                                listing_cut,
                                replace,
                                scoped_project_id.as_deref(),
                                prune_floor,
                            );
                            view.note_projects_since(&before);
                            if scoped_project_id.is_none() {
                                view.projects_hydrated = true;
                            }
                        } else if scoped_project_id.is_none() {
                            state.view.projects_hydrated = true;
                        }
                    }
                    Loaded::Policy(policy) => {
                        let (id, rev) = (rid(&policy.r#ref).to_owned(), rrev(&policy.r#ref));
                        upsert(&mut state.view.policies, &id, rev, policy, |x| {
                            rrev(&x.r#ref)
                        });
                    }
                    Loaded::Harness(harness) => {
                        let id = if rid(&harness.r#ref).is_empty() {
                            harness.harness_key.clone()
                        } else {
                            rid(&harness.r#ref).to_owned()
                        };
                        let rev = rrev(&harness.r#ref);
                        upsert(&mut state.view.harnesses, &id, rev, harness, |x| {
                            rrev(&x.r#ref)
                        });
                    }
                    Loaded::Model(model) => {
                        let id = if rid(&model.r#ref).is_empty() {
                            format!("{}/{}", model.harness_key, model.model_key)
                        } else {
                            rid(&model.r#ref).to_owned()
                        };
                        let rev = rrev(&model.r#ref);
                        upsert(&mut state.view.models, &id, rev, model, |x| rrev(&x.r#ref));
                    }
                    Loaded::Pool(pool) => {
                        let id = if rid(&pool.r#ref).is_empty() {
                            pool.pool_key.clone()
                        } else {
                            rid(&pool.r#ref).to_owned()
                        };
                        let rev = rrev(&pool.r#ref);
                        upsert(&mut state.view.pools, &id, rev, pool, |x| rrev(&x.r#ref));
                    }
                    Loaded::FileLock(lock) => listed_locks.push(lock),
                    Loaded::UsageSample(sample) => {
                        let id = if rid(&sample.r#ref).is_empty() {
                            sample.event_id.clone()
                        } else {
                            rid(&sample.r#ref).to_owned()
                        };
                        let rev = rrev(&sample.r#ref);
                        upsert(&mut state.view.usage_samples, &id, rev, sample, |x| {
                            rrev(&x.r#ref)
                        });
                    }
                    Loaded::UsagePagesComplete(complete) => {
                        state.view.usage_pages_complete = complete;
                    }
                    Loaded::Providers(listing) => {
                        state.install_provider_listing(generation_fetch, listing);
                    }
                    Loaded::AccountSources(rows, complete, root) => {
                        state.view.set_accounts_root(root);
                        if state.accept_listing(
                            "account_sources",
                            &interest_id,
                            unscoped,
                            generation_fetch,
                        ) {
                            let replace = complete
                                && unscoped
                                && !state.has_newer_scoped("account_sources", generation_fetch);
                            state
                                .view
                                .hydrate(|v| &mut v.account_sources, rows, replace);
                        }
                    }
                    Loaded::ImportManifests(rows, complete) => {
                        if state.accept_listing(
                            "import_manifests",
                            &interest_id,
                            unscoped,
                            generation_fetch,
                        ) {
                            let replace = complete
                                && unscoped
                                && !state.has_newer_scoped("import_manifests", generation_fetch);
                            state
                                .view
                                .hydrate(|v| &mut v.import_manifests, rows, replace);
                        }
                    }
                    Loaded::ThreadReadGrants(rows, complete) => {
                        if state.accept_listing(
                            "thread_read_grants",
                            &interest_id,
                            unscoped,
                            generation_fetch,
                        ) {
                            let replace = complete
                                && unscoped
                                && !state.has_newer_scoped("thread_read_grants", generation_fetch);
                            state
                                .view
                                .hydrate(|v| &mut v.thread_read_grants, rows, replace);
                        }
                    }
                    Loaded::TabBindings(rows, complete) => {
                        if state.accept_listing(
                            "tab_bindings",
                            &interest_id,
                            unscoped,
                            generation_fetch,
                        ) {
                            let replace = complete
                                && unscoped
                                && !state.has_newer_scoped("tab_bindings", generation_fetch);
                            state.view.hydrate(|v| &mut v.tab_bindings, rows, replace);
                        }
                    }
                    Loaded::UpdateStatus(status) => {
                        if state.accept_listing(
                            "update_status",
                            &interest_id,
                            unscoped,
                            generation_fetch,
                        ) {
                            let applied = state.view.apply_update_status(status);
                            let _ = state.view.note_rejection(applied);
                        }
                    }
                    Loaded::PrChecks(listed) => state.install_scoped_listing(
                        "pr_checks",
                        &interest_id,
                        unscoped,
                        generation_fetch,
                        listed,
                    ),
                    Loaded::PrThreads(listed) => state.install_scoped_listing(
                        "pr_threads",
                        &interest_id,
                        unscoped,
                        generation_fetch,
                        listed,
                    ),
                    Loaded::PrChanges(listed) => state.install_scoped_listing(
                        "pr_changes",
                        &interest_id,
                        unscoped,
                        generation_fetch,
                        listed,
                    ),
                    Loaded::PrHunks(listed) => state.install_scoped_listing(
                        "pr_hunks",
                        &interest_id,
                        unscoped,
                        generation_fetch,
                        listed,
                    ),
                    Loaded::Markers(listed) => state.install_scoped_listing(
                        "markers",
                        &interest_id,
                        unscoped,
                        generation_fetch,
                        listed,
                    ),
                    Loaded::Activity(journal) => {
                        let head = journal.at.as_ref().map_or(cut, |at| at.cursor);
                        state.view.install_activity(journal, head);
                    }
                    Loaded::ScheduledTasks(listed, list_at) => {
                        let filter = ScheduledTasksFilter::from_spec(&spec);
                        let effective_at = list_at
                            .filter(|c| c.cursor > 0 || !c.stream_epoch.is_empty())
                            .or_else(|| {
                                (cut > 0).then(|| v1::Cursor {
                                    environment_id: String::new(),
                                    stream_epoch: epoch.clone().unwrap_or_default(),
                                    cursor: cut,
                                })
                            });
                        state.install_scheduled_tasks_listing(
                            &interest_id,
                            filter,
                            unscoped,
                            generation_fetch,
                            epoch.as_deref(),
                            effective_at.as_ref(),
                            listed,
                        );
                    }
                }
            }
            if matches!(spec.collection, Collection::All | Collection::Plan) {
                let listing = LockListing {
                    spec: &spec,
                    generation: generation_fetch,
                    nodes: &listed_nodes,
                };
                state.install_file_locks(listing, listed_locks);
                state.view.raise_design_gate_epoch();
            }
            for (at, event) in events {
                state.apply_delta(event, at, cursor);
            }
            if let Some(read) = page_read {
                read.finish(&mut state);
            }
            if let Some(scope) = covers_scheduled_tasks(&spec) {
                state
                    .scheduled_tasks_watermark
                    .advance_cursor(scope, cursor);
            }
            self.note_applied(&mut state, &interest_id, generation, cursor);
            if let Some(frame) = state.table.resume_after_overflow(&interest_id, generation) {
                state.send(frame);
            }
            self.publish(&mut state);
        }
    }
}
