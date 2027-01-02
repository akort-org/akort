//! The decision-scoped transaction: staged rows, events, effects and nested savepoints.

use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::event::Change;
use chrono::{DateTime, Utc};
use prost::Message;
use rusqlite::Connection;

use super::events::change_identity;
use super::flush::flush;
use super::internal_rows;
use super::staged::{Flushed, Staged};
use crate::activity::Journal;
use crate::error::DaemonError;
use crate::event_scope::{EventScope, event_scope};
use crate::identity::ActorKind;
use crate::provider_catalog::ProviderCatalog;
use crate::state::{DaemonState, Entity, InternalState, TableEntity, Tables};
use crate::transcript::Transcripts;

/// The environment of every Tx that reached the S8 interlock in a writer.
#[cfg(test)]
pub(super) static INTERLOCK_CONSULTED: parking_lot::Mutex<Vec<String>> =
    parking_lot::Mutex::new(Vec::new());

pub(super) type Undo = Box<dyn FnOnce(&mut Tables) + Send>;

#[derive(Clone)]
pub(super) struct RowWrite {
    pub(super) kind: &'static str,
    pub(super) key: String,
    pub(super) body: Option<Vec<u8>>,
}

/// A refused row write; `cause` leaves with the first check that reports it.
pub(super) struct RowFailure {
    reason: String,
    cause: Option<DaemonError>,
}

pub(super) struct OutboxIntent {
    pub(super) key: String,
    pub(super) kind: String,
    pub(super) target_kind: &'static str,
    pub(super) target_id: String,
    pub(super) payload: Vec<u8>,
}

/// Rollback callbacks owned by a transaction or savepoint; `Drop` guarantees cleanup on early exit.
#[derive(Default)]
pub(super) struct RollbackHooks(Vec<Box<dyn FnOnce() + Send>>);

impl RollbackHooks {
    pub(super) fn push(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.0.push(Box::new(hook));
    }

    pub(super) fn len(&self) -> usize {
        self.0.len()
    }

    pub(super) fn split_off(&mut self, at: usize) -> Self {
        Self(self.0.split_off(at))
    }

    pub(super) fn run(&mut self) {
        for hook in self.0.drain(..).rev() {
            hook();
        }
    }

    pub(super) fn disarm(&mut self) {
        self.0.clear();
    }
}

impl Drop for RollbackHooks {
    fn drop(&mut self) {
        self.run();
    }
}

/// Decision-scoped view of the writer: mutations are recorded for the commit and undoable on rejection.
pub struct Tx<'a> {
    pub(super) state: &'a mut DaemonState,
    pub sql: &'a Connection,
    pub now: DateTime<Utc>,
    pub env: &'a str,
    pub actor: &'a str,
    /// Who sent the command this transaction runs; `None` for the daemon's own work.
    pub sender: Option<&'a ActorKind>,
    pub device: &'a str,
    pub request_id: Option<&'a str>,
    pub next_cursor: u64,
    pub(super) undo: Vec<Undo>,
    pub(super) writes: Vec<RowWrite>,
    pub(super) events: Vec<(Change, EventScope)>,
    pub(super) settled_receipts: Vec<(String, String, v1::Receipt)>,
    pub(super) outbox: Vec<OutboxIntent>,
    /// Wake the agent outbox worker once this tx commits, for a durable request that enqueues no intent.
    pub(super) wake_outbox: bool,
    pub(super) internal_backup: Option<InternalState>,
    pub(super) epoch: &'a str,
    pub(super) flushed: Flushed,
    /// A savepoint left the SQL tx unusable; row writes are refused and the writer aborts instead of committing.
    pub(super) fatal: Option<String>,
    /// A row write SQLite refused; only the savepoint that made it, once rolled back, clears it.
    pub(super) failed: Option<RowFailure>,
    /// First-touch encoded value of every `file_locks` key this transaction wrote (S8 before-image).
    pub(super) file_lock_before: std::collections::BTreeMap<String, Option<Vec<u8>>>,
    pub(super) mesh_effects: Vec<crate::mesh::MeshEffect>,
    pub(super) rollback_hooks: RollbackHooks,
    pub(crate) journal: Journal,
}

impl<'a> Tx<'a> {
    pub fn state(&self) -> &DaemonState {
        self.state
    }

    pub fn get<T: TableEntity>(&self, key: &str) -> Option<&T> {
        T::table(&self.state.tables).get(key)
    }

    pub fn rows<T: TableEntity>(&self) -> &std::collections::BTreeMap<String, T> {
        T::table(&self.state.tables)
    }

    /// The transcript as this transaction sees it, its own rows included.
    pub fn transcripts(&self) -> Transcripts<'_> {
        Transcripts::new(self.sql)
    }

    /// No further row or event is taken once the transaction or its open savepoint can only roll back.
    fn is_doomed(&self) -> bool {
        self.fatal.is_some() || self.failed.is_some()
    }

    /// Why nothing staged may be written or committed any more.
    pub(super) fn refusal(&mut self) -> Option<DaemonError> {
        if let Some(reason) = &self.fatal {
            return Some(DaemonError::Invalid(reason.clone()));
        }
        let failed = self.failed.as_mut()?;
        let reason = || DaemonError::Invalid(failed.reason.clone());
        Some(failed.cause.take().unwrap_or_else(reason))
    }

    /// Records a row write or read SQLite refused, so the open savepoint, or else the whole tx, rolls back.
    pub(crate) fn fail_row(&mut self, kind: &str, id: &str, error: DaemonError) {
        if self.is_doomed() {
            return;
        }
        tracing::warn!(%kind, %id, %error, "a row write failed; its savepoint or tx rolls back");
        let reason = format!("{kind} {id}: {error}");
        if !self.sql.is_autocommit() {
            let cause = Some(error);
            self.failed = Some(RowFailure { reason, cause });
            return;
        }
        self.fatal = Some(reason);
        // SQLite ended the tx; a later raw write must land in one that `fatal` makes roll back.
        if let Err(error) = self.sql.execute_batch("BEGIN") {
            tracing::error!(%kind, %id, %error, "no tx could be reopened; later writes of this decision autocommit");
        }
    }

    /// The cursor the next emitted event will have; settled receipts only ever follow the events.
    pub(crate) fn next_event_cursor(&self) -> u64 {
        self.flushed_head() + self.events.len() as u64 + 1
    }

    pub fn put<T: Entity>(&mut self, value: T) {
        if self.is_doomed() {
            return;
        }
        let key = value.key();
        if let Err(reason) = value.admit() {
            tracing::warn!(kind = T::KIND, %key, %reason, "refusing an inadmissible row; the tx aborts");
            self.fatal = Some(format!("{} {key}: {reason}", T::KIND));
            return;
        }
        let event = value.change().unwrap_or_else(|| {
            Change::Invalidated(v1::Ref {
                kind: T::KIND.to_owned(),
                id: key.clone(),
                revision: 0,
                environment_id: self.env.to_owned(),
            })
        });
        value.store(self, key);
        if self.is_doomed() {
            return;
        }
        let scope = event_scope(self.state, &event);
        self.events.push((event, scope));
    }

    /// Removes a row; its deletion event keeps the scope of the row's last value.
    pub fn remove<T: Entity>(&mut self, key: &str) -> Option<T> {
        if self.is_doomed() {
            return None;
        }
        let previous = T::stored(self, key)?;
        let deleted = Change::Deleted(v1::Ref {
            kind: T::KIND.to_owned(),
            id: key.to_owned(),
            revision: 0,
            environment_id: self.env.to_owned(),
        });
        let last = previous.change();
        let scope = event_scope(self.state, last.as_ref().unwrap_or(&deleted));
        T::erase(self, key);
        if self.is_doomed() {
            return None;
        }
        self.events.push((deleted, scope));
        Some(previous)
    }

    /// Writes a row to the projection now and to `entities` at the commit; undone in memory on rollback.
    pub(crate) fn store_in_table<T: TableEntity>(&mut self, key: String, value: T) {
        let body = value.encode_to_vec();
        let previous = T::table_mut(&mut self.state.tables).insert(key.clone(), value);
        self.staged_write::<T>(key, Some(body), previous);
    }

    /// The removing counterpart of [`Self::store_in_table`].
    pub(crate) fn erase_from_table<T: TableEntity>(&mut self, key: &str) {
        if let Some(previous) = T::table_mut(&mut self.state.tables).remove(key) {
            self.staged_write::<T>(key.to_owned(), None, Some(previous));
        }
    }

    fn staged_write<T: TableEntity>(
        &mut self,
        key: String,
        body: Option<Vec<u8>>,
        previous: Option<T>,
    ) {
        if T::KIND == v1::FileLock::KIND {
            self.file_lock_before
                .entry(key.clone())
                .or_insert_with(|| previous.as_ref().map(Message::encode_to_vec));
        }
        self.journal.note(&key, previous.as_ref());
        let undo_key = key.clone();
        self.undo.push(Box::new(move |tables| {
            let table = T::table_mut(tables);
            match previous {
                Some(old) => {
                    table.insert(undo_key, old);
                }
                None => {
                    table.remove(&undo_key);
                }
            }
        }));
        self.writes.push(RowWrite {
            kind: T::KIND,
            key,
            body,
        });
    }

    pub fn internal(&mut self) -> &mut InternalState {
        if self.internal_backup.is_none() {
            self.internal_backup = Some(self.state.internal.clone());
        }
        &mut self.state.internal
    }

    pub fn internal_ref(&self) -> &InternalState {
        &self.state.internal
    }

    /// Names the installed providers; host configuration, so it outlives a rolled-back transaction.
    pub fn install_providers(&mut self, providers: Arc<ProviderCatalog>) {
        self.state.providers = providers;
    }

    pub fn sql(&self) -> &Connection {
        self.sql
    }

    /// Every `FileLock` put this tx made (savepoint-flushed first), in order, paired with its key's first-touch before-image.
    pub(crate) fn file_lock_puts(
        &self,
    ) -> impl Iterator<Item = (v1::FileLock, Option<v1::FileLock>)> + '_ {
        self.flushed
            .file_lock_writes
            .iter()
            .chain(&self.writes)
            .filter(|write| write.kind == v1::FileLock::KIND)
            .filter_map(|write| {
                let put = v1::FileLock::decode(write.body.as_deref()?).ok()?;
                let before = self
                    .file_lock_before
                    .get(&write.key)
                    .and_then(|before| before.as_deref())
                    .and_then(|bytes| v1::FileLock::decode(bytes).ok());
                Some((put, before))
            })
    }

    /// Applied to the mesh runtime only after this transaction commits, before the projection unlocks.
    pub(crate) fn after_commit(&mut self, effect: crate::mesh::MeshEffect) {
        self.mesh_effects.push(effect);
    }

    /// Runs in LIFO order on savepoint rollback, rejection, or outer SQLite commit failure; disarmed after commit.
    #[doc(hidden)]
    pub fn on_rollback(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.rollback_hooks.push(hook);
    }

    pub fn emit(&mut self, change: Change) {
        if self.is_doomed() {
            return;
        }
        if let Err(reason) = crate::state::admit_change(&change) {
            let (kind, id) = change_identity(&change);
            tracing::warn!(%kind, %id, %reason, "refusing an inadmissible event; the tx aborts");
            self.fatal = Some(format!("{kind} {id}: {reason}"));
            return;
        }
        let scope = event_scope(self.state, &change);
        self.events.push((change, scope));
    }

    pub fn settle_receipt(
        &mut self,
        actor: impl Into<String>,
        device_id: impl Into<String>,
        receipt: v1::Receipt,
    ) {
        let actor = actor.into();
        let device_id = device_id.into();
        if receipt.client_request_id.is_empty() || actor.is_empty() || device_id.is_empty() {
            return;
        }
        self.settled_receipts.push((actor, device_id, receipt));
    }

    /// Records an idempotent effect intent against its target entity; a repeated key keeps the first.
    pub fn enqueue(
        &mut self,
        key: impl Into<String>,
        kind: impl Into<String>,
        target: (&'static str, &str),
        payload: Vec<u8>,
    ) {
        self.outbox.push(OutboxIntent {
            key: key.into(),
            kind: kind.into(),
            target_kind: target.0,
            target_id: target.1.to_owned(),
            payload,
        });
    }

    /// Wakes the agent outbox worker after this tx commits; a rolled-back tx or savepoint drops it.
    pub fn wake_outbox(&mut self) {
        self.wake_outbox = true;
    }

    /// Wakes the workers registered for `key` after this tx commits; only needed where no outbox row of that kind is enqueued.
    pub fn wake(&mut self, key: &'static str) {
        self.flushed.wake_keys.push(key);
    }

    /// True when an intent of one of `kinds` for `target` is staged in this tx and not yet written to `outbox`.
    pub fn has_staged_outbox_for(&self, target: (&str, &str), kinds: &[&str]) -> bool {
        self.outbox.iter().any(|intent| {
            intent.target_kind == target.0
                && intent.target_id == target.1
                && kinds.contains(&intent.kind.as_str())
        })
    }

    pub fn next_id(&mut self, prefix: &str) -> String {
        let internal = self.internal();
        internal.sequence += 1;
        format!("{prefix}-{:06}", internal.sequence)
    }

    pub fn make_ref(&self, kind: &str, id: &str, revision: u64) -> v1::Ref {
        v1::Ref {
            kind: kind.to_owned(),
            id: id.to_owned(),
            revision,
            environment_id: self.env.to_owned(),
        }
    }

    /// Runs `body` in a nested SQL savepoint that flushes everything it staged; `Ok(Err)` undid only `body`, `Err` aborts the whole tx at the writer.
    pub fn savepoint<T, E: From<DaemonError>>(
        &mut self,
        body: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<Result<T, E>, DaemonError> {
        if let Some(reason) = &self.fatal {
            return Err(DaemonError::Invalid(format!(
                "savepoint after a fatal savepoint error: {reason}"
            )));
        }
        let result = self.savepoint_inner(body);
        if let Err(error) = &result {
            self.fatal.get_or_insert_with(|| error.to_string());
        }
        result
    }

    fn savepoint_inner<T, E: From<DaemonError>>(
        &mut self,
        body: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<Result<T, E>, DaemonError> {
        self.flush_staged()?;
        self.sql.execute_batch("SAVEPOINT tx_segment")?;
        let flushed = self.flushed.mark();
        let undo = self.undo.len();
        let mesh_effects = self.mesh_effects.len();
        let rollback_hooks = self.rollback_hooks.len();
        let journal = self.journal.mark();
        let outer_backup = self.internal_backup.take();
        let result = body(self).and_then(|value| {
            self.flush_staged()?;
            let cursor = self.flushed_head();
            internal_rows::persist(
                self.sql,
                cursor,
                self.internal_backup.as_ref(),
                &mut self.flushed.internal_keys,
                flushed.internal_keys,
                &self.state.internal,
            )?;
            Ok(value)
        });
        let segment_backup = self.internal_backup.take();
        match result {
            Ok(value) => {
                self.internal_backup = outer_backup.or(segment_backup);
                self.sql.execute_batch("RELEASE tx_segment")?;
                Ok(Ok(value))
            }
            Err(error) => {
                Staged {
                    undo: self.undo.split_off(undo),
                    internal_backup: segment_backup,
                    rollback_hooks: self.rollback_hooks.split_off(rollback_hooks),
                    ..Staged::default()
                }
                .rollback(self.state);
                self.events.clear();
                self.settled_receipts.clear();
                self.outbox.clear();
                self.wake_outbox = false;
                self.writes.clear();
                self.mesh_effects.truncate(mesh_effects);
                self.journal.rewind(journal);
                self.internal_backup = outer_backup;
                self.flushed.rewind(flushed);
                self.sql
                    .execute_batch("ROLLBACK TO tx_segment; RELEASE tx_segment")?;
                self.failed = None;
                Ok(Err(error))
            }
        }
    }

    /// The cursor of the last event already written to `event_log` in this tx.
    fn flushed_head(&self) -> u64 {
        self.flushed
            .batch
            .as_ref()
            .map_or(self.next_cursor.saturating_sub(1), |batch| batch.head)
    }

    /// Writes every staged row, event, settled receipt and outbox intent now; they publish only after the commit.
    fn flush_staged(&mut self) -> Result<(), DaemonError> {
        // A fatal nested error ended the SQL tx; flushing now would autocommit.
        if let Some(refusal) = self.refusal() {
            return Err(refusal);
        }
        let mut segment = Staged {
            writes: std::mem::take(&mut self.writes),
            events: std::mem::take(&mut self.events),
            settled_receipts: std::mem::take(&mut self.settled_receipts),
            outbox: std::mem::take(&mut self.outbox),
            ..Staged::default()
        };
        let kinds: Vec<String> = segment.outbox.iter().map(|i| i.kind.clone()).collect();
        let file_locks: Vec<RowWrite> = segment
            .writes
            .iter()
            .filter(|write| write.kind == v1::FileLock::KIND)
            .cloned()
            .collect();
        let batch = flush(
            self.sql,
            self.env,
            self.epoch,
            self.flushed_head(),
            &mut segment,
            &self.state.internal,
            None,
            self.request_id,
            self.now,
        )?;
        self.flushed.outbox_kinds.extend(kinds);
        self.flushed.file_lock_writes.extend(file_locks);
        if std::mem::take(&mut self.wake_outbox) {
            self.flushed.wakes += 1;
        }
        match &mut self.flushed.batch {
            Some(flushed) => {
                flushed.events.extend(batch.events);
                flushed.head = batch.head;
            }
            None => self.flushed.batch = Some(batch),
        }
        Ok(())
    }

    /// Ends the decision: a poisoned tx aborts with its reason and never reaches the S8 interlock or the journal.
    pub(super) fn close<R>(
        mut self,
        decision: Result<R, crate::error::Rejection>,
    ) -> (
        Staged,
        Result<Result<R, crate::error::Rejection>, DaemonError>,
    ) {
        if let Some(refusal) = self.refusal() {
            return (self.into_staged(), Err(refusal));
        }
        let decision = decision.and_then(|value| self.check_interlock().map(|()| value));
        if decision.is_ok() {
            self.write_journal();
            if let Some(refusal) = self.refusal() {
                return (self.into_staged(), Err(refusal));
            }
        }
        (self.into_staged(), Ok(decision))
    }

    fn check_interlock(&self) -> Result<(), crate::error::Rejection> {
        #[cfg(test)]
        INTERLOCK_CONSULTED.lock().push(self.env.to_owned());
        crate::mesh::interlock::check_writes(self)
    }

    pub(super) fn into_staged(self) -> Staged {
        Staged {
            undo: self.undo,
            writes: self.writes,
            events: self.events,
            settled_receipts: self.settled_receipts,
            outbox: self.outbox,
            wake_outbox: self.wake_outbox,
            internal_backup: self.internal_backup,
            flushed: self.flushed,
            mesh_effects: self.mesh_effects,
            rollback_hooks: self.rollback_hooks,
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::Notify;

    use super::*;
    use crate::storage::{OpenOptions, Store};
    use crate::test_support::{TempDir, two_made_up_providers};

    fn agent() -> v1::Agent {
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: "agents".into(),
                id: "a1".into(),
                revision: 1,
                environment_id: "env".into(),
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn installed_providers_survive_a_rolled_back_tx() {
        let dir = TempDir::new("tx-providers");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir.0,
                environment_id: Some("env"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store");
        assert!(store.state.read().providers.entries().is_empty());

        let providers = two_made_up_providers();
        let installed = providers.clone();
        let decided = store
            .run(move |writer| {
                writer.internal(|tx| {
                    tx.install_providers(installed);
                    tx.next_id("x");
                    tx.put(agent());
                    Err::<(), _>(crate::error::invalid())
                })
            })
            .await
            .expect("run")
            .expect("no storage error");
        assert!(decided.is_err());

        let state = store.state.read();
        assert!(Arc::ptr_eq(&state.providers, &providers));
        assert!(state.tables.agents.is_empty(), "the rows rolled back");
        assert_eq!(state.internal.sequence, 0, "the counters rolled back");
    }

    #[test]
    fn installed_providers_survive_a_rolled_back_savepoint() {
        let providers = two_made_up_providers();
        let mut state = DaemonState::default();
        super::super::store::run_detached(&mut state, "env", Utc::now(), |tx| {
            let segment = tx.savepoint(|tx| {
                tx.install_providers(providers.clone());
                tx.put(agent());
                Err::<(), _>(DaemonError::Invalid("refused".into()))
            });
            assert!(segment.expect("the savepoint rolled back").is_err());
            assert!(Arc::ptr_eq(&tx.state().providers, &providers));
            Ok(())
        })
        .expect("no storage error")
        .expect("accepted");
        assert!(Arc::ptr_eq(&state.providers, &providers));
        assert!(state.tables.agents.is_empty(), "the row rolled back");
    }
}
