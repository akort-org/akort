use std::sync::Arc;

use super::bounded::{BoundedRow, SelectRows, admit_rows, check_row, install_rows};
use super::listing::{ListReport, ListSource};
use super::reduce::ProjectReadGuard;
use super::state_cell::StateGuard;
use super::{ConnectionState, Inner, PagedList, PendingPhase, State, StoreSnapshot};
use crate::client::Rpc;
use crate::outbox::LocalBatch;
use crate::{ClientError, v1};

/// Fails the call without reaching the transport when its request did not validate.
pub(super) fn dispatch<Req, Resp: Send + 'static>(
    request: Result<Req, ClientError>,
    call: impl FnOnce(Req) -> Rpc<Resp>,
) -> Rpc<Resp> {
    match request {
        Ok(request) => call(request),
        Err(error) => Box::pin(async move { Err(error) }),
    }
}

impl State {
    /// Whether readers must learn of the interests now: anything but a cursor that only moved forward.
    pub(super) fn has_new_interest_status(&self) -> bool {
        let published = &self.view.interests;
        let current = self.table.statuses();
        current.len() != published.len()
            || current.iter().zip(published.iter()).any(|(now, seen)| {
                let is_only_ahead = match (seen.applied_cursor, now.applied_cursor) {
                    (Some(seen), Some(now)) => seen <= now,
                    (seen, now) => seen == now,
                };
                !is_only_ahead
                    || now.interest_id != seen.interest_id
                    || now.generation != seen.generation
                    || now.phase != seen.phase
                    || now.caught_up != seen.caught_up
            })
    }
}

impl Inner {
    pub(super) fn set_connection(&self, connection: ConnectionState) {
        let mut state = self.state.lock();
        if state.view.connection != connection {
            let was_live = state.view.connection == ConnectionState::Live;
            state.view.connection = connection;
            if was_live || connection == ConnectionState::Closed {
                state.end_reads();
            }
            self.publish(&mut state);
        }
    }

    /// Runs a fallible snapshot reduction, counting a refusal, then publishes either way.
    pub(super) fn reduce<T>(
        &self,
        f: impl FnOnce(&mut StoreSnapshot) -> Result<T, ClientError>,
    ) -> Result<T, ClientError> {
        let mut state = self.state.lock();
        let result = f(&mut state.view);
        let result = state.view.note_rejection(result);
        self.publish(&mut state);
        result
    }

    /// Like `reduce`, but refuses a malformed read even when superseded, then drops it if a later refresh of `key` landed.
    pub(super) fn reduce_fresh(
        &self,
        key: &str,
        generation: u64,
        checked: Result<(), ClientError>,
        f: impl FnOnce(&mut StoreSnapshot) -> Result<(), ClientError>,
    ) -> Result<(), ClientError> {
        let mut state = self.state.lock();
        if checked.is_err() {
            let result = state.view.note_rejection(checked);
            self.publish(&mut state);
            return result;
        }
        if !state.accept_generation(key, generation) {
            return Ok(());
        }
        let result = f(&mut state.view);
        let result = state.view.note_rejection(result);
        self.publish(&mut state);
        result
    }

    pub(super) fn install_listed_projects(
        &self,
        generation: u64,
        mut listed: PagedList<v1::Project>,
        at: Option<v1::Cursor>,
        mut read_guard: ProjectReadGuard,
    ) -> PagedList<v1::Project> {
        let mut state = self.state.lock();
        read_guard.finish(&mut state);
        if let Some(epoch) = at.as_ref().map(|c| c.stream_epoch.as_str()) {
            state.table.observe_epoch(epoch);
            state.project_sync.observe_epoch(epoch);
        }
        if !state.accept_generation("projects", generation) {
            if !state.view.projects_hydrated {
                state.view.projects_hydrated = true;
                self.publish(&mut state);
            }
            listed.rows.retain(|row| check_row(row).is_ok());
            return listed;
        }
        let listing_cut = at.as_ref().map_or(0, |c| c.cursor);
        let replace = listed.complete && !state.has_newer_scoped("projects", generation);
        let prune_floor = state.project_prune_floor(listing_cut);
        let rows = {
            let State {
                view, project_sync, ..
            } = &mut *state;
            let rows = admit_rows(
                std::mem::take(&mut listed.rows),
                &mut view.rejected_malformed_events,
            );
            project_sync.reconcile_listing(
                &mut view.projects,
                rows.clone(),
                listing_cut,
                replace,
                None,
                prune_floor,
            );
            view.projects_hydrated = true;
            rows
        };
        listed.rows = rows;
        let report = ListReport::new("projects", &listed);
        state.note_list(report, ListSource::refresh(generation));
        self.publish(&mut state);
        listed
    }

    /// Installs one listed Wave 4 collection unless a newer refresh of `key` landed; only a complete listing from the first page replaces it.
    pub(super) fn install_listed<T: BoundedRow>(
        &self,
        key: &'static str,
        generation: u64,
        select: SelectRows<T>,
        mut listed: PagedList<T>,
        from_start: bool,
    ) -> PagedList<T> {
        let mut state = self.state.lock();
        if !state.accept_generation(key, generation) {
            listed.rows.retain(|row| check_row(row).is_ok());
            return listed;
        }
        let replace = from_start && listed.complete && !state.has_newer_scoped(key, generation);
        let view = &mut state.view;
        let rows = admit_rows(
            std::mem::take(&mut listed.rows),
            &mut view.rejected_malformed_events,
        );
        install_rows(select(view), rows.clone(), replace);
        listed.rows = rows;
        if from_start {
            let report = ListReport::new(key, &listed);
            state.note_list(report, ListSource::refresh(generation));
        }
        self.publish(&mut state);
        listed
    }

    /// Publishes under the state lock; the replaced snapshot is freed after the lock is released.
    pub(super) fn publish(&self, state: &mut StateGuard<'_>) {
        state.publish();
    }

    /// Sends a frame now; under the state lock use `StateGuard::send`, which keeps frames in state order.
    pub(super) fn send(&self, frame: v1::ClientFrame) {
        self.uplink.queue(frame);
        self.uplink.flush();
    }

    pub(super) fn mark_unknown(&self, id: &str) {
        let mut state = self.state.lock();
        if let Some(p) = Arc::make_mut(&mut state.view.pending).get_mut(id) {
            p.phase = PendingPhase::Unknown;
        }
        self.publish(&mut state);
    }

    pub(super) async fn settle(&self, receipt: v1::Receipt) -> Result<(), ClientError> {
        let id = receipt.client_request_id.clone();
        {
            let mut state = self.state.lock();
            let State { view, seen, .. } = &mut *state;
            view.reduce_receipt(receipt, seen);
            state.commands.remove(&id);
            self.publish(&mut state);
        }
        let mut batch = LocalBatch::new(self.scope.clone());
        batch.remove_intents.push(id);
        self.storage.commit(batch).await
    }

    pub(super) async fn forget(&self, id: &str) -> Result<(), ClientError> {
        {
            let mut state = self.state.lock();
            Arc::make_mut(&mut state.view.pending).remove(id);
            state.commands.remove(id);
            self.publish(&mut state);
        }
        let mut batch = LocalBatch::new(self.scope.clone());
        batch.remove_intents.push(id.to_owned());
        self.storage.commit(batch).await
    }

    /// Follows a committed outcome; only explicit absence permits resending an eligible identical intent.
    pub(super) fn reconcile(inner: Arc<Self>, id: String) -> Rpc<v1::Receipt> {
        Box::pin(async move {
            let lookup = inner
                .client
                .get_receipt(v1::ReceiptQuery {
                    environment_id: inner.scope.environment_id.clone(),
                    device_id: inner.scope.device_id.clone(),
                    client_request_id: id.clone(),
                })
                .await?;
            match lookup.lookup {
                Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => {
                    inner.settle(receipt.clone()).await?;
                    Ok(receipt)
                }
                Some(v1::receipt_lookup::Lookup::Absent(_)) => {
                    let command = inner.state.lock().commands.get(&id).cloned();
                    match command {
                        Some(command) if command.resend_eligible() => {
                            let receipt = command.dispatch(inner.client.as_ref()).await?;
                            inner.settle(receipt.clone()).await?;
                            Ok(receipt)
                        }
                        _ => Err(ClientError::Transport(format!(
                            "outcome of {id} unknown; held for validation"
                        ))),
                    }
                }
                None => Err(ClientError::IncompatibleProtocol(
                    "empty receipt lookup".into(),
                )),
            }
        })
    }
}
