//! SQLite WAL event store: one writer thread per state database, an atomic commit of projection
//! rows + ordered events + receipt + outbox, and short read transactions on a separate connection.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::thread::JoinHandle;

use akort_proto::v1;
use akort_proto::v1::event::Change;
use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use prost::Message;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, broadcast, oneshot};

use crate::clock::digest_hex;
use crate::error::{DaemonError, issue};
use crate::state::{DaemonState, Entity, InternalState, Tables};
use crate::stream::{EventScope, event_scope, receipt_scope};

pub const DATABASE_FILE: &str = "akortd.sqlite3";
const INTERNAL_SNAPSHOT_KEY: &str = "internal";
const MAILBOX_DEPTH: usize = 256;
const EVENT_FANOUT_DEPTH: usize = 1024;

/// Append-only migrations: never rewrite a shipped entry, add a new numbered file instead.
const MIGRATIONS: &[(i64, &str)] = &[
    (1, include_str!("../migrations/0001_initial.sql")),
    (2, include_str!("../migrations/0002_staged_chunks.sql")),
    (
        3,
        include_str!("../migrations/0003_outbox_targets_event_scope.sql"),
    ),
    (
        4,
        include_str!("../migrations/0004_receipt_format_and_scrub.sql"),
    ),
    (
        5,
        include_str!("../migrations/0005_mcp_gateway_and_handoff.sql"),
    ),
    (
        6,
        include_str!("../migrations/0006_mesh_dispatch_and_creds.sql"),
    ),
    (
        7,
        include_str!("../migrations/0007_usage_and_roi_telemetry.sql"),
    ),
    (
        8,
        include_str!("../migrations/0008_lead_scope_and_project_docs.sql"),
    ),
    (9, include_str!("../migrations/0009_mesh_runtime.sql")),
    (10, include_str!("../migrations/0010_credential_fences.sql")),
    (11, include_str!("../migrations/0011_peer_lane.sql")),
    (
        12,
        include_str!("../migrations/0012_wave4_v1_completion.sql"),
    ),
    (13, include_str!("../migrations/0013_wave4_hardening.sql")),
    (
        14,
        include_str!("../migrations/0014_rowid_sentinel_legacy.sql"),
    ),
    (15, include_str!("../migrations/0015_remediation_v1.sql")),
    (16, include_str!("../migrations/0016_scheduled_tasks.sql")),
    (
        17,
        include_str!("../migrations/0017_project_settings_and_multirepo.sql"),
    ),
    (
        18,
        include_str!("../migrations/0018_commit_dag_outcomes.sql"),
    ),
    (
        19,
        include_str!("../migrations/0019_speculative_pipelining.sql"),
    ),
];

/// The newest schema version this binary ships; a database recording anything newer fails closed.
pub const LATEST_SCHEMA_VERSION: i64 = MIGRATIONS[MIGRATIONS.len() - 1].0;

/// Outbox kind for a post-update agent resume; outside `AGENT_OUTBOX_KINDS` so no predecessor worker claims it.
pub const UPDATE_RESUME_OUTBOX_KIND: &str = "update.resume_agent";

#[derive(Debug, Clone)]
pub struct CommitBatch {
    pub events: Vec<(u64, v1::Event, EventScope)>,
    pub head: u64,
}

/// What a decision returns when it accepts a command.
#[derive(Debug, Clone, Default)]
pub struct Accepted {
    pub phase: Option<v1::ReceiptPhase>,
    pub revision: u64,
    pub result: Option<v1::Ref>,
}

impl Accepted {
    pub fn intent(revision: u64, result: Option<v1::Ref>) -> Self {
        Self {
            phase: Some(v1::ReceiptPhase::Accepted),
            revision,
            result,
        }
    }

    pub fn completed(revision: u64, result: Option<v1::Ref>) -> Self {
        Self {
            phase: Some(v1::ReceiptPhase::Completed),
            revision,
            result,
        }
    }
}

pub type Decision = Result<Accepted, crate::error::Rejection>;

/// Identity and canonical bytes of one client command, used for durable idempotent replay.
#[derive(Debug, Clone)]
pub struct CommandEnvelope {
    pub method: &'static str,
    pub actor: String,
    pub device: String,
    pub request_id: String,
    pub target: Option<v1::Target>,
    /// Feeds the idempotency digest exactly as earlier releases did.
    pub request: Vec<u8>,
    /// Stored in `receipts.request` instead of `request` when the command redacts fields.
    pub redacted_request: Option<Vec<u8>>,
}

type Undo = Box<dyn FnOnce(&mut Tables) + Send>;

#[derive(Clone)]
struct RowWrite {
    kind: &'static str,
    key: String,
    body: Option<Vec<u8>>,
}

struct OutboxIntent {
    key: String,
    kind: String,
    target_kind: &'static str,
    target_id: String,
    payload: Vec<u8>,
}

/// The environment of every Tx that reached the S8 interlock in a writer.
#[cfg(test)]
static INTERLOCK_CONSULTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Rollback callbacks owned by a transaction or savepoint; `Drop` guarantees cleanup on early exit.
#[derive(Default)]
struct RollbackHooks(Vec<Box<dyn FnOnce() + Send>>);

impl RollbackHooks {
    fn push(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.0.push(Box::new(hook));
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn split_off(&mut self, at: usize) -> Self {
        Self(self.0.split_off(at))
    }

    fn run(&mut self) {
        for hook in self.0.drain(..).rev() {
            hook();
        }
    }

    fn disarm(&mut self) {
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
    state: &'a mut DaemonState,
    pub sql: &'a Connection,
    pub now: DateTime<Utc>,
    pub env: &'a str,
    pub actor: &'a str,
    pub device: &'a str,
    pub request_id: Option<&'a str>,
    pub next_cursor: u64,
    undo: Vec<Undo>,
    writes: Vec<RowWrite>,
    events: Vec<(Change, EventScope)>,
    settled_receipts: Vec<(String, String, v1::Receipt)>,
    outbox: Vec<OutboxIntent>,
    /// Wake the agent outbox worker once this tx commits, for a durable request that enqueues no intent.
    wake_outbox: bool,
    internal_backup: Option<InternalState>,
    epoch: &'a str,
    flushed: Flushed,
    /// A savepoint left the SQL tx unusable; row writes are refused and the writer aborts instead of committing.
    fatal: Option<String>,
    /// First-touch encoded value of every `file_locks` key this transaction wrote (S8 before-image).
    file_lock_before: std::collections::BTreeMap<String, Option<Vec<u8>>>,
    mesh_effects: Vec<crate::mesh::MeshEffect>,
    rollback_hooks: RollbackHooks,
}

impl<'a> Tx<'a> {
    pub fn state(&self) -> &DaemonState {
        self.state
    }

    pub fn get<T: Entity>(&self, key: &str) -> Option<&T> {
        T::table(&self.state.tables).get(key)
    }

    pub fn rows<T: Entity>(&self) -> &std::collections::BTreeMap<String, T> {
        T::table(&self.state.tables)
    }

    pub fn put<T: Entity>(&mut self, value: T) {
        if self.fatal.is_some() {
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
        let body = value.encode_to_vec();
        let previous = T::table_mut(&mut self.state.tables).insert(key.clone(), value);
        if T::KIND == v1::FileLock::KIND {
            self.file_lock_before
                .entry(key.clone())
                .or_insert_with(|| previous.as_ref().map(Message::encode_to_vec));
        }
        let scope = event_scope(self.state, &event);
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
            body: Some(body),
        });
        self.events.push((event, scope));
    }

    /// Removes a row; its deletion event keeps the scope of the row's last value.
    pub fn remove<T: Entity>(&mut self, key: &str) -> Option<T> {
        if self.fatal.is_some() {
            return None;
        }
        let deleted = Change::Deleted(v1::Ref {
            kind: T::KIND.to_owned(),
            id: key.to_owned(),
            revision: 0,
            environment_id: self.env.to_owned(),
        });
        let last = T::table(&self.state.tables).get(key)?.change();
        let scope = event_scope(self.state, last.as_ref().unwrap_or(&deleted));
        let previous = T::table_mut(&mut self.state.tables).remove(key)?;
        if T::KIND == v1::FileLock::KIND {
            self.file_lock_before
                .entry(key.to_owned())
                .or_insert_with(|| Some(previous.encode_to_vec()));
        }
        let restore = previous.clone();
        let undo_key = key.to_owned();
        self.undo.push(Box::new(move |tables| {
            T::table_mut(tables).insert(undo_key, restore);
        }));
        self.writes.push(RowWrite {
            kind: T::KIND,
            key: key.to_owned(),
            body: None,
        });
        self.events.push((deleted, scope));
        Some(previous)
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
    pub(crate) fn on_rollback(&mut self, hook: impl FnOnce() + Send + 'static) {
        self.rollback_hooks.push(hook);
    }

    pub fn emit(&mut self, change: Change) {
        if self.fatal.is_some() {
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

    pub fn resolve_legacy_receipt_device(
        &self,
        actor: &str,
        client_request_id: &str,
    ) -> Result<Option<String>, DaemonError> {
        if actor.is_empty() || client_request_id.is_empty() {
            return Ok(None);
        }
        let mut stmt = self.sql.prepare(
            "SELECT device_id FROM receipts
             WHERE actor = ?1 AND environment_id = ?2 AND client_request_id = ?3
               AND is_legacy_pre_0006 = 1 AND provenance_unknown = 0
             LIMIT 2",
        )?;
        let rows = stmt
            .query_map(params![actor, self.env, client_request_id], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<Vec<_>, _>>()?;
        match rows.as_slice() {
            [device_id] if !device_id.is_empty() => Ok(Some(device_id.clone())),
            _ => Ok(None),
        }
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
        let outer_backup = self.internal_backup.take();
        let result = body(self).and_then(|value| {
            self.flush_staged()?;
            if self.internal_backup.is_some() {
                persist_snapshot(self.sql, self.flushed_head(), &self.state.internal)?;
            }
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
                self.internal_backup = outer_backup;
                self.flushed.rewind(flushed);
                self.sql
                    .execute_batch("ROLLBACK TO tx_segment; RELEASE tx_segment")?;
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
        if let Some(reason) = &self.fatal {
            return Err(DaemonError::Invalid(format!(
                "flush after a fatal savepoint error: {reason}"
            )));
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

    /// Ends the decision: a poisoned tx aborts with its reason and never reaches the S8 interlock.
    fn close<R>(
        mut self,
        decision: Result<R, crate::error::Rejection>,
    ) -> (
        Staged,
        Result<Result<R, crate::error::Rejection>, DaemonError>,
    ) {
        if let Some(reason) = self.fatal.take() {
            return (self.into_staged(), Err(DaemonError::Invalid(reason)));
        }
        let decision = decision.and_then(|value| self.check_interlock().map(|()| value));
        (self.into_staged(), Ok(decision))
    }

    fn check_interlock(&self) -> Result<(), crate::error::Rejection> {
        #[cfg(test)]
        INTERLOCK_CONSULTED.lock().push(self.env.to_owned());
        crate::mesh::interlock::check_writes(self)
    }

    fn into_staged(self) -> Staged {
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

/// What savepoints already wrote in this tx: their events, still unpublished, and their outbox kinds.
#[derive(Default)]
struct Flushed {
    batch: Option<CommitBatch>,
    outbox_kinds: Vec<String>,
    wakes: usize,
    file_lock_writes: Vec<RowWrite>,
}

/// How much of [`Flushed`] existed when a savepoint opened.
type FlushedMark = (Option<u64>, usize, usize, usize, usize);

impl Flushed {
    fn mark(&self) -> FlushedMark {
        (
            self.batch.as_ref().map(|batch| batch.head),
            self.batch.as_ref().map_or(0, |batch| batch.events.len()),
            self.outbox_kinds.len(),
            self.wakes,
            self.file_lock_writes.len(),
        )
    }

    /// Forgets what a rolled-back savepoint and its released children wrote, so none of it publishes.
    fn rewind(&mut self, (head, events, kinds, wakes, file_locks): FlushedMark) {
        match head {
            Some(head) => {
                if let Some(batch) = self.batch.as_mut() {
                    batch.events.truncate(events);
                    batch.head = head;
                }
            }
            None => self.batch = None,
        }
        self.outbox_kinds.truncate(kinds);
        self.wakes = wakes;
        self.file_lock_writes.truncate(file_locks);
    }
}

#[derive(Default)]
struct Staged {
    undo: Vec<Undo>,
    writes: Vec<RowWrite>,
    events: Vec<(Change, EventScope)>,
    settled_receipts: Vec<(String, String, v1::Receipt)>,
    outbox: Vec<OutboxIntent>,
    wake_outbox: bool,
    internal_backup: Option<InternalState>,
    flushed: Flushed,
    mesh_effects: Vec<crate::mesh::MeshEffect>,
    rollback_hooks: RollbackHooks,
}

impl Staged {
    /// Whether the commit must wake the agent outbox and the process-effects worker.
    fn notifies(&self) -> (bool, bool) {
        let kinds = || {
            self.outbox
                .iter()
                .map(|intent| intent.kind.as_str())
                .chain(self.flushed.outbox_kinds.iter().map(String::as_str))
        };
        (
            kinds().any(crate::mission::is_agent_outbox_kind)
                || self.wake_outbox
                || self.flushed.wakes > 0,
            kinds().any(crate::process::revocation::is_process_effect_kind),
        )
    }

    fn rollback(&mut self, state: &mut DaemonState) {
        for undo in self.undo.drain(..).rev() {
            undo(&mut state.tables);
        }
        if let Some(internal) = self.internal_backup.take() {
            state.internal = internal;
        }
        self.rollback_hooks.run();
    }

    fn disarm_rollback(&mut self) {
        self.rollback_hooks.disarm();
    }
}

pub fn change_identity(change: &Change) -> (String, String) {
    use crate::state::ref_id;
    let (kind, id) = match change {
        Change::Agent(v) => (v1::Agent::KIND, ref_id(&v.r#ref)),
        Change::Mission(v) => (v1::Mission::KIND, ref_id(&v.r#ref)),
        Change::Wave(v) => (v1::Wave::KIND, ref_id(&v.r#ref)),
        Change::QueueItem(v) => (v1::QueueItem::KIND, ref_id(&v.r#ref)),
        Change::TranscriptItem(v) => (v1::TranscriptItem::KIND, ref_id(&v.r#ref)),
        Change::OwnerRequest(v) => (v1::OwnerRequest::KIND, ref_id(&v.r#ref)),
        Change::PlanNode(v) => (v1::PlanNode::KIND, v.id.clone()),
        Change::Finding(v) => (v1::Finding::KIND, ref_id(&v.r#ref)),
        Change::Pin(v) => (v1::Pin::KIND, v.agent_id.clone()),
        Change::Account(v) => (v1::Account::KIND, ref_id(&v.r#ref)),
        Change::RouteEvent(v) => (v1::RouteEvent::KIND, ref_id(&v.r#ref)),
        Change::Environment(v) => (v1::Environment::KIND, ref_id(&v.r#ref)),
        Change::Receipt(v) => ("receipts", v.client_request_id.clone()),
        Change::RecoveryBatch(v) => (v1::RecoveryBatch::KIND, v.recovery_id.clone()),
        Change::RecoveryLead(v) => (v1::RecoveryLeadEntry::KIND, v.key()),
        Change::Edge(v) => (v1::Edge::KIND, ref_id(&v.r#ref)),
        Change::QuotaWindow(v) => (v1::QuotaWindow::KIND, ref_id(&v.r#ref)),
        Change::ConnectionRoute(v) => (v1::ConnectionRoute::KIND, ref_id(&v.r#ref)),
        Change::PullRequest(v) => (v1::PullRequest::KIND, ref_id(&v.r#ref)),
        Change::ScheduledTask(v) => (v1::ScheduledTask::KIND, v.id.clone()),
        Change::Project(v) => (v1::Project::KIND, ref_id(&v.r#ref)),
        Change::Deleted(r) | Change::Invalidated(r) => return (r.kind.clone(), r.id.clone()),
    };
    (kind.to_owned(), id)
}

pub fn upsert_scheduled_task_row(tx: &Tx<'_>, task: &v1::ScheduledTask) -> Result<(), DaemonError> {
    let body = task.encode_to_vec();
    tx.sql
        .prepare_cached(
            "INSERT INTO scheduled_tasks (
            id, project_id, bound_mission_id, title, enabled, next_run_at_ms,
            run_count, last_run_at_ms, last_run_status, updated_at_ms,
            created_at_ms, client_request_id, body
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(id) DO UPDATE SET
            project_id = excluded.project_id,
            bound_mission_id = excluded.bound_mission_id,
            title = excluded.title,
            enabled = excluded.enabled,
            next_run_at_ms = excluded.next_run_at_ms,
            run_count = excluded.run_count,
            last_run_at_ms = excluded.last_run_at_ms,
            last_run_status = excluded.last_run_status,
            updated_at_ms = excluded.updated_at_ms,
            created_at_ms = excluded.created_at_ms,
            client_request_id = excluded.client_request_id,
            body = excluded.body",
        )?
        .execute(params![
            task.id,
            task.project_id,
            task.bound_mission_id,
            task.title,
            i64::from(task.enabled),
            task.next_run_at_ms,
            i64::from(task.run_count),
            task.last_run_at_ms,
            task.last_run_status,
            task.updated_at_ms,
            task.created_at_ms,
            task.client_request_id,
            body,
        ])?;
    Ok(())
}

pub(crate) fn read_commit_dag_outcome(
    conn: &Connection,
    actor: &str,
    env: &str,
    client_request_id: &str,
    device_id: &str,
) -> Result<Option<String>, DaemonError> {
    conn.query_row(
        "SELECT outcome_json FROM commit_dag_outcomes
         WHERE actor = ?1 AND environment_id = ?2 AND client_request_id = ?3 AND device_id = ?4",
        params![actor, env, client_request_id, device_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

pub(crate) fn write_commit_dag_outcome(
    conn: &Connection,
    actor: &str,
    env: &str,
    client_request_id: &str,
    device_id: &str,
    outcome_json: &str,
) -> Result<(), DaemonError> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO commit_dag_outcomes
         (actor, environment_id, client_request_id, device_id, outcome_json)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        actor,
        env,
        client_request_id,
        device_id,
        outcome_json
    ])?;
    Ok(())
}

pub fn delete_scheduled_task_row(tx: &Tx<'_>, id: &str) -> Result<(), DaemonError> {
    tx.sql
        .prepare_cached("DELETE FROM scheduled_tasks WHERE id = ?1")?
        .execute(params![id])?;
    Ok(())
}

pub(crate) struct Writer {
    conn: Connection,
    state: Arc<RwLock<DaemonState>>,
    env: String,
    epoch: String,
    head: u64,
    head_shared: Arc<AtomicU64>,
    events: broadcast::Sender<Arc<CommitBatch>>,
    outbox_notify: Arc<Notify>,
    process_effects_notify: Arc<Notify>,
    clock: Arc<dyn crate::clock::Clock>,
    mesh: crate::mesh::MeshRuntime,
}

type Job = Box<dyn FnOnce(&mut Writer) + Send>;

pub(crate) type PreReplayGuard =
    Box<dyn FnOnce(&Connection, &DaemonState) -> Result<(), tonic::Status> + Send>;

impl Writer {
    #[cfg(test)]
    pub(crate) fn command(
        &mut self,
        envelope: &CommandEnvelope,
        decide: impl FnOnce(&mut Tx) -> Decision,
    ) -> Result<v1::Receipt, DaemonError> {
        match self.command_with_guard(envelope, None, decide)? {
            Ok(receipt) => Ok(receipt),
            Err(status) => Err(DaemonError::Invalid(format!(
                "unexpected pre-replay guard failure without guard: {status}"
            ))),
        }
    }

    #[cfg(test)]
    pub(crate) fn command_with_guard(
        &mut self,
        envelope: &CommandEnvelope,
        guard: Option<PreReplayGuard>,
        decide: impl FnOnce(&mut Tx) -> Decision,
    ) -> Result<Result<v1::Receipt, tonic::Status>, DaemonError> {
        self.command_checked(envelope, guard, |_, _| Ok(()), decide)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn env(&self) -> &str {
        &self.env
    }

    /// `fresh` vets only a request that did not replay; its refusal is returned unrecorded.
    pub(crate) fn command_checked(
        &mut self,
        envelope: &CommandEnvelope,
        guard: Option<PreReplayGuard>,
        fresh: impl FnOnce(&Connection, &DaemonState) -> Result<(), tonic::Status>,
        decide: impl FnOnce(&mut Tx) -> Decision,
    ) -> Result<Result<v1::Receipt, tonic::Status>, DaemonError> {
        self.command_checked_with_post_receipt(envelope, guard, fresh, decide, |_, _| Ok(()))
    }

    /// Runs `post_receipt` inside the same SQLite tx right after `INSERT INTO receipts` for fresh commands only.
    pub(crate) fn command_checked_with_post_receipt(
        &mut self,
        envelope: &CommandEnvelope,
        guard: Option<PreReplayGuard>,
        fresh: impl FnOnce(&Connection, &DaemonState) -> Result<(), tonic::Status>,
        decide: impl FnOnce(&mut Tx) -> Decision,
        post_receipt: impl FnOnce(&Connection, &v1::Receipt) -> Result<(), DaemonError>,
    ) -> Result<Result<v1::Receipt, tonic::Status>, DaemonError> {
        if envelope.device.is_empty() {
            return Err(DaemonError::Invalid("device_id is required".into()));
        }
        let sql = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(check) = guard {
            let state = self.state.read();
            let check_result = check(&sql, &state);
            drop(state);
            if let Err(status) = check_result {
                drop(sql);
                return Ok(Err(status));
            }
        }
        if let Some(receipt) = replay_receipt(&sql, &self.env, envelope)? {
            drop(sql);
            return Ok(Ok(receipt));
        }
        let fresh_result = fresh(&sql, &self.state.read());
        if let Err(status) = fresh_result {
            drop(sql);
            return Ok(Err(status));
        }
        let raw_owner_epoch = request_owner_epoch(envelope.target.as_ref());
        let (owner_epoch, owner_epoch_raw) = encode_owner_epoch_columns(raw_owner_epoch);
        let cmd_digest = command_digest(envelope.method, &envelope.request);
        let now = self.clock.now();
        let mut state_guard = self.state.write();
        sql.execute_batch("SAVEPOINT decide")?;
        let mut tx = Tx {
            state: &mut state_guard,
            sql: &sql,
            now,
            env: &self.env,
            actor: &envelope.actor,
            device: &envelope.device,
            request_id: Some(&envelope.request_id),
            next_cursor: self.head + 1,
            undo: Vec::new(),
            writes: Vec::new(),
            events: Vec::new(),
            settled_receipts: Vec::new(),
            outbox: Vec::new(),
            wake_outbox: false,
            internal_backup: None,
            epoch: &self.epoch,
            flushed: Flushed::default(),
            fatal: None,
            file_lock_before: Default::default(),
            mesh_effects: Vec::new(),
            rollback_hooks: RollbackHooks::default(),
        };
        let decision = decide(&mut tx);
        let (mut staged, decision) = tx.close(decision);
        let decision = match decision {
            Ok(decision) => decision,
            Err(fatal) => {
                staged.rollback(&mut state_guard);
                return Err(fatal);
            }
        };
        let decision = match decision {
            Ok(accepted) => {
                if let Err(error) = sql.execute_batch("RELEASE decide") {
                    staged.rollback(&mut state_guard);
                    return Err(error.into());
                }
                Ok(accepted)
            }
            Err(rejection) => {
                staged.rollback(&mut state_guard);
                sql.execute_batch("ROLLBACK TO decide; RELEASE decide")?;
                staged = Staged::default();
                if let Some(g) = &rejection.guardrail {
                    let key = crate::telemetry::ReceiptKey {
                        actor: &envelope.actor,
                        device_id: &envelope.device,
                        environment_id: &self.env,
                        request_id: &envelope.request_id,
                    };
                    crate::telemetry::record_rejected_guardrail(&sql, g, &key)?;
                }
                Err(rejection)
            }
        };
        let mut receipt = v1::Receipt {
            client_request_id: envelope.request_id.clone(),
            target: envelope.target.clone(),
            ..Default::default()
        };
        match decision {
            Ok(accepted) => {
                receipt.phase = Some(accepted.phase.unwrap_or(v1::ReceiptPhase::Accepted) as i32);
                receipt.revision = accepted.revision;
                receipt.result = accepted.result;
            }
            Err(rejection) => {
                receipt.phase = Some(v1::ReceiptPhase::Rejected as i32);
                receipt.revision = rejection.issue().current_revision.unwrap_or_default();
                receipt.issue = Some(rejection.into_issue());
            }
        }
        let (notify_agent_outbox, notify_process_effects) = staged.notifies();
        let flushed = flush(
            &sql,
            &self.env,
            &self.epoch,
            self.head,
            &mut staged,
            &state_guard.internal,
            Some(&mut receipt),
            Some(&envelope.request_id),
        )
        .and_then(|batch| {
            sql.prepare_cached("INSERT INTO receipts (
                    actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
                    committed_cursor, format_version, owner_epoch, owner_epoch_raw, command_digest, legacy_target_id,
                    is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, 0, 0, 0)")?.execute(params![
                    envelope.actor,
                    self.env,
                    envelope.request_id,
                    envelope.device,
                    envelope.method,
                    digest_hex(&[envelope.method.as_bytes(), &envelope.request]),
                    envelope.redacted_request.as_ref().unwrap_or(&envelope.request),
                    receipt.encode_to_vec(),
                    batch.head as i64,
                    RECEIPT_FORMAT_VERSION,
                    owner_epoch,
                    owner_epoch_raw,
                    cmd_digest,
                ],
            )?;
            post_receipt(&sql, &receipt)?;
            Ok(batch)
        })
        .and_then(|batch| {
            sql.commit()?;
            Ok(batch)
        });
        match flushed {
            Ok(batch) => {
                staged.disarm_rollback();
                self.mesh.apply_all(staged.mesh_effects.drain(..));
                drop(state_guard);
                self.publish(batch);
                if notify_agent_outbox {
                    self.outbox_notify.notify_one();
                }
                if notify_process_effects {
                    self.process_effects_notify.notify_one();
                }
                Ok(Ok(receipt))
            }
            Err(error) => {
                staged.rollback(&mut state_guard);
                Err(error)
            }
        }
    }

    /// Host-internal write (observations, supervisor transitions, seeding) without a client receipt.
    pub(crate) fn internal<R>(
        &mut self,
        decide: impl FnOnce(&mut Tx) -> Result<R, crate::error::Rejection>,
    ) -> Result<Result<R, crate::error::Rejection>, DaemonError> {
        let now = self.clock.now();
        let sql = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut guard = self.state.write();
        let mut tx = Tx {
            state: &mut guard,
            sql: &sql,
            now,
            env: &self.env,
            actor: "host",
            device: "host",
            request_id: None,
            next_cursor: self.head + 1,
            undo: Vec::new(),
            writes: Vec::new(),
            events: Vec::new(),
            settled_receipts: Vec::new(),
            outbox: Vec::new(),
            wake_outbox: false,
            internal_backup: None,
            epoch: &self.epoch,
            flushed: Flushed::default(),
            fatal: None,
            file_lock_before: Default::default(),
            mesh_effects: Vec::new(),
            rollback_hooks: RollbackHooks::default(),
        };
        let decision = decide(&mut tx);
        let (mut staged, decision) = tx.close(decision);
        let decision = match decision {
            Ok(decision) => decision,
            Err(fatal) => {
                staged.rollback(&mut guard);
                return Err(fatal);
            }
        };
        let value = match decision {
            Ok(value) => value,
            Err(rejection) => {
                staged.rollback(&mut guard);
                drop(sql);
                return Ok(Err(rejection));
            }
        };
        let (notify_agent_outbox, notify_process_effects) = staged.notifies();
        let flushed = flush(
            &sql,
            &self.env,
            &self.epoch,
            self.head,
            &mut staged,
            &guard.internal,
            None,
            None,
        )
        .and_then(|batch| {
            sql.commit()?;
            Ok(batch)
        });
        match flushed {
            Ok(batch) => {
                staged.disarm_rollback();
                self.mesh.apply_all(staged.mesh_effects.drain(..));
                drop(guard);
                self.publish(batch);
                if notify_agent_outbox {
                    self.outbox_notify.notify_one();
                }
                if notify_process_effects {
                    self.process_effects_notify.notify_one();
                }
                Ok(Ok(value))
            }
            Err(error) => {
                staged.rollback(&mut guard);
                Err(error)
            }
        }
    }

    pub(crate) fn credential_scrub_pending(&self) -> Result<bool, DaemonError> {
        Ok(read_meta(&self.conn, CREDENTIAL_SCRUB_PENDING_KEY)?.as_deref() == Some("1"))
    }

    pub(crate) fn compact_after_scrub(&mut self) -> Result<(), DaemonError> {
        compact_after_scrub_conn(&self.conn)
    }

    fn publish(&mut self, batch: CommitBatch) {
        if batch.events.is_empty() {
            return;
        }
        self.head = batch.head;
        self.head_shared.store(batch.head, Ordering::Release);
        let _ = self.events.send(Arc::new(batch));
    }
}

#[allow(clippy::too_many_arguments)]
fn flush(
    sql: &Connection,
    env: &str,
    epoch: &str,
    head: u64,
    staged: &mut Staged,
    internal: &InternalState,
    receipt: Option<&mut v1::Receipt>,
    request_id: Option<&str>,
) -> Result<CommitBatch, DaemonError> {
    let (mut events, head) = match staged.flushed.batch.take() {
        Some(flushed) => (flushed.events, flushed.head),
        None => (Vec::new(), head),
    };
    let mut cursor = head;
    let mut changes = std::mem::take(&mut staged.events);
    let mut settled_updates: Vec<(String, String, String, Vec<u8>, u64)> = Vec::new();
    for (actor, device_id, mut settled) in staged.settled_receipts.drain(..) {
        let settled_cursor = head + changes.len() as u64 + 1;
        settled.committed_at = Some(v1::Cursor {
            environment_id: env.to_owned(),
            stream_epoch: epoch.to_owned(),
            cursor: settled_cursor,
        });
        let cid = settled.client_request_id.clone();
        let body = settled.encode_to_vec();
        let scope = receipt_scope(&settled);
        changes.push((Change::Receipt(settled), scope));
        settled_updates.push((actor, device_id, cid, body, settled_cursor));
    }
    if let Some(receipt) = receipt {
        let receipt_cursor = head + changes.len() as u64 + 1;
        receipt.committed_at = Some(v1::Cursor {
            environment_id: env.to_owned(),
            stream_epoch: epoch.to_owned(),
            cursor: receipt_cursor,
        });
        changes.push((Change::Receipt(receipt.clone()), receipt_scope(receipt)));
    }
    for (change, scope) in changes {
        cursor += 1;
        let (kind, id) = change_identity(&change);
        crate::state::admit_change(&change)
            .map_err(|reason| DaemonError::Invalid(format!("{kind} {id}: {reason}")))?;
        let event_request_id = match &change {
            Change::Receipt(r) if !r.client_request_id.is_empty() => {
                Some(r.client_request_id.clone())
            }
            _ => request_id.map(str::to_owned),
        };
        let event = v1::Event {
            event_id: format!("{epoch}:{cursor}"),
            client_request_id: event_request_id,
            change: Some(change),
        };
        sql.prepare_cached("INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, client_request_id, body, scope)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)")?.execute(params![
                env,
                epoch,
                cursor as i64,
                event.event_id,
                kind,
                id,
                event.client_request_id,
                event.encode_to_vec(),
                scope.encode_to_vec()
            ],
        )?;
        events.push((cursor, event, scope));
    }
    for (actor, device_id, cid, body, settled_cursor) in settled_updates {
        sql.prepare_cached("UPDATE receipts SET receipt = ?1, committed_cursor = ?2
             WHERE actor = ?3 AND device_id = ?4 AND environment_id = ?5 AND client_request_id = ?6 AND provenance_unknown = 0")?.execute(params![body, settled_cursor as i64, actor, device_id, env, cid],
        )?;
    }
    for write in staged.writes.drain(..) {
        persist_row(sql, &write, cursor)?;
    }
    if staged.internal_backup.is_some() {
        persist_snapshot(sql, cursor, internal)?;
    }
    for intent in staged.outbox.drain(..) {
        sql.prepare_cached("INSERT OR IGNORE INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6)")?.execute(params![
                intent.key,
                intent.kind,
                intent.target_kind,
                intent.target_id,
                intent.payload,
                cursor as i64
            ],
        )?;
    }
    Ok(CommitBatch {
        events,
        head: cursor,
    })
}

fn persist_snapshot(
    sql: &Connection,
    cursor: u64,
    internal: &InternalState,
) -> Result<(), DaemonError> {
    sql.prepare_cached(
        "INSERT INTO state_snapshots (key, cursor, body) VALUES (?1, ?2, ?3)
         ON CONFLICT (key) DO UPDATE SET cursor = excluded.cursor, body = excluded.body",
    )?
    .execute(params![
        INTERNAL_SNAPSHOT_KEY,
        cursor as i64,
        serde_json::to_string(internal)?
    ])?;
    Ok(())
}

fn persist_row(sql: &Connection, write: &RowWrite, cursor: u64) -> Result<(), DaemonError> {
    match (write.kind, &write.body) {
        ("recovery_batches", Some(body)) => {
            let batch = v1::RecoveryBatch::decode(body.as_slice())?;
            sql.prepare_cached("INSERT INTO recovery_batches (recovery_id, revision, body) VALUES (?1, ?2, ?3)
                 ON CONFLICT (recovery_id) DO UPDATE SET revision = excluded.revision, body = excluded.body")?.execute(params![write.key, batch.revision as i64, body],
            )?;
        }
        ("recovery_leads", Some(body)) => {
            let lead = v1::RecoveryLeadEntry::decode(body.as_slice())?;
            sql.prepare_cached("INSERT INTO recovery_leads (recovery_id, lead_id, unresolved, body) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (recovery_id, lead_id) DO UPDATE SET unresolved = excluded.unresolved, body = excluded.body")?.execute(params![lead.recovery_id, lead.lead_id, lead.unresolved, body],
            )?;
        }
        ("recovery_batches" | "recovery_leads", None) => {
            return Err(DaemonError::Invalid(
                "recovery records are retained, never deleted".into(),
            ));
        }
        (kind, Some(body)) => {
            sql.prepare_cached("INSERT INTO entities (kind, id, body, updated_cursor) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (kind, id) DO UPDATE SET body = excluded.body, updated_cursor = excluded.updated_cursor")?.execute(params![kind, write.key, body, cursor as i64],
            )?;
        }
        (kind, None) => {
            sql.prepare_cached("DELETE FROM entities WHERE kind = ?1 AND id = ?2")?
                .execute(params![kind, write.key])?;
        }
    }
    Ok(())
}

/// An outbox payload column read by its SQLite type: `None` for anything but a BLOB, so one row never aborts a reader.
pub(crate) fn blob_payload(
    row: &rusqlite::Row<'_>,
    idx: usize,
) -> rusqlite::Result<Option<Vec<u8>>> {
    Ok(match row.get_ref(idx)? {
        rusqlite::types::ValueRef::Blob(bytes) => Some(bytes.to_vec()),
        _ => None,
    })
}

pub fn command_digest(method: &str, request: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(method.as_bytes());
    hasher.update([0x00]);
    hasher.update(request);
    hasher.finalize().to_vec()
}

fn request_owner_epoch(target: Option<&v1::Target>) -> u64 {
    target.map(|t| t.owner_epoch).unwrap_or(0)
}

fn encode_owner_epoch_columns(raw: u64) -> (i64, String) {
    (raw.clamp(1, i64::MAX as u64) as i64, raw.to_string())
}

fn stored_owner_epoch(
    owner_epoch: i64,
    owner_epoch_raw: Option<&str>,
    legacy_epoch_unset: i64,
) -> Result<u64, DaemonError> {
    if let Some(raw) = owner_epoch_raw {
        return raw
            .parse::<u64>()
            .map_err(|_| DaemonError::Invalid(format!("invalid owner_epoch_raw: {raw:?}")));
    }
    if legacy_epoch_unset != 0 {
        return Ok(0);
    }
    u64::try_from(owner_epoch)
        .map_err(|_| DaemonError::Invalid(format!("invalid owner_epoch: {owner_epoch}")))
}

pub fn canonical_legacy_target(target: Option<&v1::Target>) -> String {
    match target {
        None => "none".to_owned(),
        Some(target) => {
            let mut normalized = target.clone();
            normalized.owner_epoch = 0;
            format!("proto:{}", hex::encode(normalized.encode_to_vec()))
        }
    }
}

fn rejected_receipt(envelope: &CommandEnvelope, rejection: crate::error::Rejection) -> v1::Receipt {
    let revision = rejection.issue().current_revision.unwrap_or_default();
    v1::Receipt {
        client_request_id: envelope.request_id.clone(),
        target: envelope.target.clone(),
        phase: Some(v1::ReceiptPhase::Rejected as i32),
        revision,
        issue: Some(rejection.into_issue()),
        ..Default::default()
    }
}

fn replay_receipt(
    conn: &Connection,
    env: &str,
    envelope: &CommandEnvelope,
) -> Result<Option<v1::Receipt>, DaemonError> {
    let unknown_prov: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM receipts
             WHERE actor = ?1 AND environment_id = ?2 AND client_request_id = ?3 AND provenance_unknown = 1
             LIMIT 1",
            params![envelope.actor, env, envelope.request_id],
            |row| row.get(0),
        )
        .optional()?;
    if unknown_prov.is_some() {
        return Ok(Some(rejected_receipt(
            envelope,
            issue(v1::IssueCode::OwnershipUncertain),
        )));
    }

    struct ReceiptRow {
        method: String,
        digest: String,
        receipt: Vec<u8>,
        owner_epoch: i64,
        owner_epoch_raw: Option<String>,
        command_digest: Option<Vec<u8>>,
        legacy_target_id: Option<String>,
        is_legacy_pre_0006: i64,
        legacy_epoch_unset: i64,
        provenance_unknown: i64,
    }

    let row = conn
        .query_row(
            "SELECT method, digest, receipt, owner_epoch, owner_epoch_raw, command_digest, legacy_target_id, is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
             FROM receipts
             WHERE actor = ?1 AND device_id = ?2 AND environment_id = ?3 AND client_request_id = ?4",
            params![envelope.actor, envelope.device, env, envelope.request_id],
            |row| {
                Ok(ReceiptRow {
                    method: row.get(0)?,
                    digest: row.get(1)?,
                    receipt: row.get(2)?,
                    owner_epoch: row.get(3)?,
                    owner_epoch_raw: row.get(4)?,
                    command_digest: row.get(5)?,
                    legacy_target_id: row.get(6)?,
                    is_legacy_pre_0006: row.get(7)?,
                    legacy_epoch_unset: row.get(8)?,
                    provenance_unknown: row.get(9)?,
                })
            },
        )
        .optional()?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.provenance_unknown != 0 {
        return Ok(Some(rejected_receipt(
            envelope,
            issue(v1::IssueCode::OwnershipUncertain),
        )));
    }

    let stored_epoch = stored_owner_epoch(
        row.owner_epoch,
        row.owner_epoch_raw.as_deref(),
        row.legacy_epoch_unset,
    )?;
    let raw_req_epoch = request_owner_epoch(envelope.target.as_ref());

    if row.is_legacy_pre_0006 == 0 {
        if raw_req_epoch != stored_epoch {
            return Ok(Some(rejected_receipt(
                envelope,
                crate::error::revision_conflict(stored_epoch),
            )));
        }
        let expected = command_digest(envelope.method, &envelope.request);
        if row.command_digest.as_deref() != Some(expected.as_slice()) {
            return Ok(Some(rejected_receipt(
                envelope,
                issue(v1::IssueCode::IdempotencyConflict),
            )));
        }
        return Ok(Some(v1::Receipt::decode(row.receipt.as_slice())?));
    }

    let epoch_ok = raw_req_epoch == stored_epoch
        || (row.legacy_epoch_unset == 1 && (raw_req_epoch == 0 || raw_req_epoch == 1));
    if !epoch_ok {
        let conflict_epoch = if row.legacy_epoch_unset == 1 {
            1
        } else {
            stored_epoch
        };
        return Ok(Some(rejected_receipt(
            envelope,
            crate::error::revision_conflict(conflict_epoch),
        )));
    }
    let current_target = canonical_legacy_target(envelope.target.as_ref());
    let legacy_digest = crate::clock::digest_hex(&[envelope.method.as_bytes(), &envelope.request]);
    let digest_mismatch =
        !(row.legacy_epoch_unset == 1 && raw_req_epoch == 1) && row.digest != legacy_digest;
    if row.legacy_target_id.as_deref() != Some(current_target.as_str())
        || row.method != envelope.method
        || digest_mismatch
    {
        return Ok(Some(rejected_receipt(
            envelope,
            issue(v1::IssueCode::IdempotencyConflict),
        )));
    }
    Ok(Some(v1::Receipt::decode(row.receipt.as_slice())?))
}

pub const CREDENTIAL_VERIFIER_VERSION: u32 = 1;
pub const RECEIPT_FORMAT_VERSION: i64 = 1;
pub const CREDENTIAL_SCRUB_PENDING_KEY: &str = "credential_scrub_pending";

pub(crate) fn read_meta(conn: &Connection, key: &str) -> Result<Option<String>, DaemonError> {
    conn.query_row(
        "SELECT value FROM meta WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .map_err(DaemonError::from)
}

pub(crate) fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

pub(crate) fn compact_after_scrub_conn(conn: &Connection) -> Result<(), DaemonError> {
    conn.execute_batch("VACUUM;")?;
    checkpoint_truncate(conn)?;
    set_meta(conn, CREDENTIAL_SCRUB_PENDING_KEY, "0")?;
    Ok(())
}

/// Folds the whole WAL into the main file and truncates it, failing unless every frame was checkpointed.
fn checkpoint_truncate(conn: &Connection) -> Result<(), DaemonError> {
    let (busy, log, checkpointed): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
    if !wal_truncated(busy, log, checkpointed) {
        return Err(DaemonError::Invalid(format!(
            "wal_checkpoint(TRUNCATE) incomplete (busy={busy}, log={log}, checkpointed={checkpointed})"
        )));
    }
    Ok(())
}

/// A TRUNCATE checkpoint only succeeded when nothing blocked it and the WAL it reports is empty.
fn wal_truncated(busy: i64, log: i64, checkpointed: i64) -> bool {
    busy == 0 && log == 0 && checkpointed == 0
}

/// SHA-256 hex digest of a file's bytes, streamed.
pub fn sha256_file_hex(path: &Path) -> Result<String, DaemonError> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Fully checkpoints `db_path` (every other connection must be closed) and atomically writes a `VACUUM INTO` copy to `dest_path`, returning its SHA-256.
pub fn checkpoint_and_snapshot_db(db_path: &Path, dest_path: &Path) -> Result<String, DaemonError> {
    let dest_dir = dest_path
        .parent()
        .ok_or_else(|| DaemonError::Invalid("snapshot path has no parent directory".into()))?;
    let dest_name = dest_path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| DaemonError::Invalid("snapshot path has no valid file name".into()))?;
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    checkpoint_truncate(&conn)?;
    let tmp = dest_dir.join(format!(".{dest_name}.tmp.{}", uuid::Uuid::now_v7()));
    let tmp_text = tmp
        .to_str()
        .ok_or_else(|| DaemonError::Invalid("snapshot path is not valid UTF-8".into()))?;
    let written = (|| -> Result<String, DaemonError> {
        conn.execute("VACUUM INTO ?1", params![tmp_text])?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.sync_all()?;
        drop(file);
        let digest = sha256_file_hex(&tmp)?;
        std::fs::rename(&tmp, dest_path)?;
        Ok(digest)
    })();
    drop(conn);
    match written {
        Ok(digest) => {
            crate::updater::stage::fsync_dir(dest_dir)?;
            Ok(digest)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(error)
        }
    }
}

/// The highest applied migration in the database at `db_path`, or 0 when it has no `schema_migrations` table.
pub fn schema_version(db_path: &Path) -> Result<u32, DaemonError> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    schema_version_conn(&conn)
}

pub(crate) fn schema_version_conn(conn: &Connection) -> Result<u32, DaemonError> {
    let has_table: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(0);
    }
    let version: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;
    u32::try_from(version)
        .map_err(|_| DaemonError::Invalid(format!("schema version {version} is out of range")))
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn redacted_verifier_hex(public_key: &str) -> Option<&str> {
    public_key
        .strip_prefix("sha256:")
        .filter(|hex| is_sha256_hex(hex))
}

fn legacy_sha256_hex(raw_key: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(raw_key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Idempotently scrubs unredacted pairing receipts and upgrades or invalidates legacy verifiers.
pub(crate) fn scrub_legacy_pairing_credentials(
    tx: &mut Tx,
) -> Result<bool, crate::error::Rejection> {
    use std::collections::{BTreeMap, BTreeSet};

    struct PairingReceiptRow {
        actor: String,
        row_device_id: String,
        env: String,
        request_id: String,
        method: String,
        request_bytes: Vec<u8>,
        receipt_bytes: Vec<u8>,
        format_version: i64,
        is_legacy_pre_0006: i64,
    }

    let rows: Vec<PairingReceiptRow> = {
        let mut stmt = tx
            .sql
            .prepare(
                "SELECT actor, device_id, environment_id, client_request_id, method, request, receipt, format_version, is_legacy_pre_0006
                 FROM receipts
                 WHERE method IN ('PairDeviceRequest', 'BeginPairingRequest')
                 ORDER BY committed_cursor ASC",
            )
            .map_err(|_| issue(v1::IssueCode::Unsupported))?;
        let mapped = stmt
            .query_map([], |row| {
                Ok(PairingReceiptRow {
                    actor: row.get(0)?,
                    row_device_id: row.get(1)?,
                    env: row.get(2)?,
                    request_id: row.get(3)?,
                    method: row.get(4)?,
                    request_bytes: row.get(5)?,
                    receipt_bytes: row.get(6)?,
                    format_version: row.get(7)?,
                    is_legacy_pre_0006: row.get(8)?,
                })
            })
            .map_err(|_| issue(v1::IssueCode::Unsupported))?;
        mapped
            .collect::<Result<_, _>>()
            .map_err(|_| issue(v1::IssueCode::Unsupported))?
    };

    let mut scrubbed = false;
    let mut recovered: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut confirmed_canonical: BTreeMap<String, String> = BTreeMap::new();

    for PairingReceiptRow {
        actor,
        row_device_id,
        env,
        request_id,
        method,
        request_bytes,
        receipt_bytes,
        format_version,
        is_legacy_pre_0006,
    } in rows
    {
        let accepted = v1::Receipt::decode(receipt_bytes.as_slice())
            .map(|r| r.phase != Some(v1::ReceiptPhase::Rejected as i32))
            .unwrap_or(false);
        if format_version >= RECEIPT_FORMAT_VERSION {
            if method == "PairDeviceRequest"
                && accepted
                && let Ok(req) = v1::PairDeviceRequest::decode(request_bytes.as_slice())
                && let Some(identity) = req.identity.as_ref()
                && let Some(hex) = redacted_verifier_hex(&identity.public_key)
            {
                confirmed_canonical.insert(identity.device_id.clone(), hex.to_owned());
            }
            continue;
        }
        match method.as_str() {
            "PairDeviceRequest" => {
                let mut req = v1::PairDeviceRequest::decode(request_bytes.as_slice())
                    .map_err(|_| crate::error::invalid())?;
                let Some(identity) = req.identity.as_mut().filter(|i| !i.public_key.is_empty())
                else {
                    tx.sql
                        .execute(
                            "UPDATE receipts SET format_version = ?1
                             WHERE actor = ?2 AND device_id = ?3 AND environment_id = ?4 AND client_request_id = ?5",
                            params![
                                RECEIPT_FORMAT_VERSION,
                                actor,
                                row_device_id,
                                env,
                                request_id
                            ],
                        )
                        .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                    continue;
                };
                let raw_key = identity.public_key.clone();
                let device_id = identity.device_id.clone();
                let stored_verifier = tx
                    .internal_ref()
                    .device_credentials
                    .get(&device_id)
                    .cloned();
                if let Some(hex) = redacted_verifier_hex(&raw_key)
                    && stored_verifier.as_deref() == Some(hex)
                {
                    tx.sql
                        .execute(
                            "UPDATE receipts SET format_version = ?1
                             WHERE actor = ?2 AND device_id = ?3 AND environment_id = ?4 AND client_request_id = ?5",
                            params![
                                RECEIPT_FORMAT_VERSION,
                                actor,
                                row_device_id,
                                env,
                                request_id
                            ],
                        )
                        .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                    if accepted {
                        confirmed_canonical.insert(device_id, hex.to_owned());
                    }
                    continue;
                }
                let canonical = crate::daemon::credential_digest(&device_id, &raw_key);
                identity.public_key = format!("sha256:{canonical}");
                let redacted_bytes = req.encode_to_vec();
                let digest = digest_hex(&[method.as_bytes(), &redacted_bytes]);
                let updated_cmd_digest =
                    (is_legacy_pre_0006 == 0).then(|| command_digest(&method, &redacted_bytes));
                tx.sql
                    .execute(
                        "UPDATE receipts SET request = ?1, digest = ?2, format_version = ?3, command_digest = ?4
                         WHERE actor = ?5 AND device_id = ?6 AND environment_id = ?7 AND client_request_id = ?8",
                        params![
                            redacted_bytes,
                            digest,
                            RECEIPT_FORMAT_VERSION,
                            updated_cmd_digest,
                            actor,
                            row_device_id,
                            env,
                            request_id
                        ],
                    )
                    .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                scrubbed = true;
                if accepted {
                    recovered.insert(device_id, (raw_key, canonical));
                }
            }
            "BeginPairingRequest" => {
                let mut req = v1::BeginPairingRequest::decode(request_bytes.as_slice())
                    .map_err(|_| crate::error::invalid())?;
                let Some(identity) = req.identity.as_mut().filter(|i| !i.public_key.is_empty())
                else {
                    tx.sql
                        .execute(
                            "UPDATE receipts SET format_version = ?1
                             WHERE actor = ?2 AND device_id = ?3 AND environment_id = ?4 AND client_request_id = ?5",
                            params![
                                RECEIPT_FORMAT_VERSION,
                                actor,
                                row_device_id,
                                env,
                                request_id
                            ],
                        )
                        .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                    continue;
                };
                let stored_verifier = tx
                    .internal_ref()
                    .device_credentials
                    .get(&identity.device_id)
                    .cloned();
                if let Some(hex) = redacted_verifier_hex(&identity.public_key)
                    && stored_verifier.as_deref() == Some(hex)
                {
                    tx.sql
                        .execute(
                            "UPDATE receipts SET format_version = ?1
                             WHERE actor = ?2 AND device_id = ?3 AND environment_id = ?4 AND client_request_id = ?5",
                            params![
                                RECEIPT_FORMAT_VERSION,
                                actor,
                                row_device_id,
                                env,
                                request_id
                            ],
                        )
                        .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                    continue;
                }
                let canonical =
                    crate::daemon::credential_digest(&identity.device_id, &identity.public_key);
                identity.public_key = format!("sha256:{canonical}");
                let redacted_bytes = req.encode_to_vec();
                let digest = digest_hex(&[method.as_bytes(), &redacted_bytes]);
                let updated_cmd_digest =
                    (is_legacy_pre_0006 == 0).then(|| command_digest(&method, &redacted_bytes));
                tx.sql
                    .execute(
                        "UPDATE receipts SET request = ?1, digest = ?2, format_version = ?3, command_digest = ?4
                         WHERE actor = ?5 AND device_id = ?6 AND environment_id = ?7 AND client_request_id = ?8",
                        params![
                            redacted_bytes,
                            digest,
                            RECEIPT_FORMAT_VERSION,
                            updated_cmd_digest,
                            actor,
                            row_device_id,
                            env,
                            request_id
                        ],
                    )
                    .map_err(|_| issue(v1::IssueCode::Unsupported))?;
                scrubbed = true;
            }
            _ => {}
        }
    }

    let mut upgraded: BTreeSet<String> = BTreeSet::new();
    for (device_id, (raw_key, canonical)) in &recovered {
        let stored = tx.internal_ref().device_credentials.get(device_id).cloned();
        let legacy = legacy_sha256_hex(raw_key);
        let upgrade_needed = match stored.as_deref() {
            Some(existing) if existing == canonical => {
                upgraded.insert(device_id.clone());
                if tx
                    .internal_ref()
                    .devices_requiring_repair
                    .contains(device_id)
                {
                    tx.internal().devices_requiring_repair.remove(device_id);
                }
                false
            }
            Some(existing) if existing == legacy || existing == raw_key => true,
            None => tx.get::<v1::Device>(device_id).is_some(),
            Some(_) => false,
        };
        if upgrade_needed {
            let internal = tx.internal();
            internal
                .device_credentials
                .insert(device_id.clone(), canonical.clone());
            internal.devices_requiring_repair.remove(device_id);
            upgraded.insert(device_id.clone());
            scrubbed = true;
        }
    }

    let legacy_schema = tx.internal_ref().credential_verifier_version < CREDENTIAL_VERIFIER_VERSION;
    let seeded_atlas = tx.internal_ref().seeded_atlas;
    let unrecoverable: Vec<String> = tx
        .internal_ref()
        .device_credentials
        .iter()
        .filter_map(|(device_id, stored)| {
            if upgraded.contains(device_id) {
                return None;
            }
            if !is_sha256_hex(stored) {
                return Some(device_id.clone());
            }
            if !legacy_schema {
                return None;
            }
            let confirmed_by_receipt = confirmed_canonical
                .get(device_id)
                .is_some_and(|hex| hex == stored);
            let confirmed_atlas = seeded_atlas
                && stored
                    == &crate::daemon::credential_digest(
                        device_id,
                        &format!("atlas-credential-{device_id}"),
                    );
            (!confirmed_by_receipt && !confirmed_atlas).then(|| device_id.clone())
        })
        .collect();

    for device_id in unrecoverable {
        let active_device = tx
            .get::<v1::Device>(&device_id)
            .is_some_and(|device| !device.revoked);
        let internal = tx.internal();
        internal.device_credentials.remove(&device_id);
        if active_device {
            internal.devices_requiring_repair.insert(device_id);
        }
        scrubbed = true;
    }

    if legacy_schema {
        let missing_creds: Vec<String> = tx
            .rows::<v1::Device>()
            .iter()
            .filter(|(id, device)| {
                !device.revoked && !tx.internal_ref().device_credentials.contains_key(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let internal = tx.internal();
        for device_id in missing_creds {
            internal.devices_requiring_repair.insert(device_id);
        }
        internal.credential_verifier_version = CREDENTIAL_VERIFIER_VERSION;
    }

    if scrubbed {
        set_meta(tx.sql, CREDENTIAL_SCRUB_PENDING_KEY, "1")
            .map_err(|_| issue(v1::IssueCode::Unsupported))?;
    }

    Ok(scrubbed)
}

fn configure(conn: &Connection) -> Result<(), DaemonError> {
    let mode: String =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(DaemonError::Invalid(format!(
            "SQLite refused WAL journal mode ({mode})"
        )));
    }
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(())
}

fn migrate_receipts_v6(tx: &rusqlite::Transaction<'_>) -> Result<(), DaemonError> {
    {
        let mut select = tx.prepare(
            "SELECT actor, environment_id, client_request_id, device_id, method, digest, request, receipt, committed_cursor, format_version
             FROM receipts
             ORDER BY rowid ASC",
        )?;
        let mut insert = tx.prepare(
            "INSERT INTO receipts_v6 (
                actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
                committed_cursor, format_version, owner_epoch, owner_epoch_raw, command_digest, legacy_target_id,
                is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, ?13, 1, ?14, ?15)",
        )?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let actor: String = row.get(0)?;
            let environment_id: String = row.get(1)?;
            let client_request_id: String = row.get(2)?;
            let raw_device_id: String = row.get(3)?;
            let method: String = row.get(4)?;
            let digest: String = row.get(5)?;
            let request: Vec<u8> = row.get(6)?;
            let receipt: Vec<u8> = row.get(7)?;
            let committed_cursor: i64 = row.get(8)?;
            let format_version: i64 = row.get(9)?;

            let decoded = v1::Receipt::decode(receipt.as_slice())?;
            let (device_id, provenance_unknown): (String, i64) = if raw_device_id.is_empty() {
                (String::new(), 1)
            } else {
                (raw_device_id, 0)
            };
            let stored_epoch = request_owner_epoch(decoded.target.as_ref());
            let (owner_epoch, owner_epoch_raw) = encode_owner_epoch_columns(stored_epoch);
            let legacy_epoch_unset = i64::from(stored_epoch == 0);
            let legacy_target_id = canonical_legacy_target(decoded.target.as_ref());
            insert.execute(params![
                actor,
                environment_id,
                client_request_id,
                device_id,
                method,
                digest,
                request,
                receipt,
                committed_cursor,
                format_version,
                owner_epoch,
                owner_epoch_raw,
                legacy_target_id,
                legacy_epoch_unset,
                provenance_unknown,
            ])?;
        }
    }

    tx.execute_batch(
        "DROP TABLE receipts;
         ALTER TABLE receipts_v6 RENAME TO receipts;
         CREATE INDEX receipts_unknown_prov_idx ON receipts (actor, environment_id, client_request_id) WHERE provenance_unknown = 1;",
    )?;
    Ok(())
}

/// F423: a sentinel-guarded table whose highest rowid is below -1 would allocate -1 next, so its top row moves to 0.
fn lift_legacy_negative_rowids(tx: &rusqlite::Transaction<'_>) -> Result<(), DaemonError> {
    let tables: Vec<String> = tx
        .prepare("SELECT tbl_name FROM sqlite_master WHERE type = 'trigger' AND name = tbl_name || '_rowid_not_sentinel' ORDER BY tbl_name")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    for table in tables {
        let top: Option<i64> = tx.query_row(
            &format!("SELECT max(_rowid_) FROM \"{table}\""),
            [],
            |row| row.get(0),
        )?;
        if !top.is_some_and(|top| top < -1) {
            continue;
        }
        let triggers: Vec<(String, String)> = tx
            .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 ORDER BY rowid")?
            .query_map(params![table], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        for (name, _) in &triggers {
            tx.execute_batch(&format!("DROP TRIGGER \"{name}\""))?;
        }
        tx.execute(
            &format!("UPDATE \"{table}\" SET _rowid_ = 0 WHERE _rowid_ = ?1"),
            params![top],
        )?;
        for (_, sql) in &triggers {
            tx.execute_batch(sql)?;
        }
    }
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<(), DaemonError> {
    migrate_through(conn, i64::MAX)
}

/// Applies the shipped migrations up to `last_version`, so upgrade tests can build a real older database.
#[doc(hidden)]
pub fn migrate_through(conn: &mut Connection, last_version: i64) -> Result<(), DaemonError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (version INTEGER PRIMARY KEY, checksum TEXT NOT NULL, applied_at TEXT NOT NULL)",
    )?;
    let newest_recorded: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |row| row.get(0),
    )?;
    if newest_recorded > LATEST_SCHEMA_VERSION {
        return Err(DaemonError::Invalid(format!(
            "database schema version {newest_recorded} is newer than this akortd supports ({LATEST_SCHEMA_VERSION}); refusing to open a forward-migrated database"
        )));
    }
    for (version, sql) in MIGRATIONS.iter().filter(|(v, _)| *v <= last_version) {
        let shipped = digest_hex(&[sql.as_bytes()]);
        let recorded: Option<String> = conn
            .query_row(
                "SELECT checksum FROM schema_migrations WHERE version = ?1",
                params![version],
                |row| row.get(0),
            )
            .optional()?;
        match recorded {
            Some(recorded) if recorded != shipped => {
                return Err(DaemonError::MigrationChecksum {
                    version: *version,
                    recorded,
                    shipped,
                });
            }
            Some(_) => {}
            None => {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute_batch(sql)?;
                if *version == 6 {
                    migrate_receipts_v6(&tx)?;
                }
                if *version == 14 {
                    lift_legacy_negative_rowids(&tx)?;
                }
                tx.execute(
                    "INSERT INTO schema_migrations (version, checksum, applied_at) VALUES (?1, ?2, ?3)",
                    params![version, shipped, Utc::now().to_rfc3339()],
                )?;
                tx.commit()?;
            }
        }
    }
    Ok(())
}

/// An owner-issued, read-only grant letting one principal or agent read a thread in another mission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadReadGrant {
    pub grant_id: String,
    pub grantor_principal: String,
    pub grantee_kind: String,
    pub grantee_id: String,
    pub target_thread_id: String,
    pub target_mission_id: String,
    pub created_at_ms: i64,
}

pub fn insert_thread_read_grant(
    conn: &Connection,
    grant: &ThreadReadGrant,
) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
           target_thread_id, target_mission_id, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            grant.grant_id,
            grant.grantor_principal,
            grant.grantee_kind,
            grant.grantee_id,
            grant.target_thread_id,
            grant.target_mission_id,
            grant.created_at_ms,
        ],
    )?;
    Ok(())
}

pub fn active_thread_read_grant(
    conn: &Connection,
    grantee_kind: &str,
    grantee_id: &str,
    target_thread_id: &str,
) -> Result<Option<ThreadReadGrant>, DaemonError> {
    Ok(conn
        .query_row(
            "SELECT grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id,
                    target_mission_id, created_at_ms
             FROM thread_read_grants
             WHERE grantee_kind = ?1 AND grantee_id = ?2 AND target_thread_id = ?3
               AND revoked_at_ms IS NULL",
            params![grantee_kind, grantee_id, target_thread_id],
            |row| {
                Ok(ThreadReadGrant {
                    grant_id: row.get(0)?,
                    grantor_principal: row.get(1)?,
                    grantee_kind: row.get(2)?,
                    grantee_id: row.get(3)?,
                    target_thread_id: row.get(4)?,
                    target_mission_id: row.get(5)?,
                    created_at_ms: row.get(6)?,
                })
            },
        )
        .optional()?)
}

/// Returns false when the grant is unknown or already revoked.
pub fn revoke_thread_read_grant(
    conn: &Connection,
    grant_id: &str,
    revoked_by: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let changed = conn.execute(
        "UPDATE thread_read_grants SET revoked_at_ms = ?2, revoked_by = ?3
         WHERE grant_id = ?1 AND revoked_at_ms IS NULL",
        params![grant_id, now_ms, revoked_by],
    )?;
    Ok(changed == 1)
}

/// The F165 red-before-green record; the proto `RedBeforeGreen` message mirrors these fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneCompletionWitness {
    pub plan_id: String,
    pub node_id: String,
    pub attempt: i64,
    pub test_command: String,
    pub test_ids: Vec<String>,
    pub red_at_sha: String,
    pub red_exit_code: i64,
    pub red_output_digest: String,
    pub red_excerpt: String,
    pub green_at_sha: String,
    pub green_exit_code: i64,
    pub green_output_digest: String,
    pub green_excerpt: String,
    pub head_sha: String,
    pub diffstat: String,
    pub tests_passed: i64,
    pub tests_failed: i64,
    pub recorded_at: i64,
}

pub fn record_lane_completion_witness(
    conn: &Connection,
    witness: &LaneCompletionWitness,
) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
           red_at_sha, red_exit_code, red_output_digest, red_excerpt,
           green_at_sha, green_exit_code, green_output_digest, green_excerpt,
           head_sha, diffstat, tests_passed, tests_failed, recorded_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
        params![
            witness.plan_id,
            witness.node_id,
            witness.attempt,
            witness.test_command,
            serde_json::to_string(&witness.test_ids)?,
            witness.red_at_sha,
            witness.red_exit_code,
            witness.red_output_digest,
            witness.red_excerpt,
            witness.green_at_sha,
            witness.green_exit_code,
            witness.green_output_digest,
            witness.green_excerpt,
            witness.head_sha,
            witness.diffstat,
            witness.tests_passed,
            witness.tests_failed,
            witness.recorded_at,
        ],
    )?;
    Ok(())
}

pub fn read_lane_completion_witness(
    conn: &Connection,
    plan_id: &str,
    node_id: &str,
    attempt: i64,
) -> Result<Option<LaneCompletionWitness>, DaemonError> {
    let row = conn
        .query_row(
            "SELECT test_command, test_ids, red_at_sha, red_exit_code, red_output_digest, red_excerpt,
                    green_at_sha, green_exit_code, green_output_digest, green_excerpt,
                    head_sha, diffstat, tests_passed, tests_failed, recorded_at
             FROM lane_completion_witnesses WHERE plan_id = ?1 AND node_id = ?2 AND attempt = ?3",
            params![plan_id, node_id, attempt],
            |row| {
                let test_ids: String = row.get(1)?;
                Ok((
                    test_ids,
                    LaneCompletionWitness {
                        plan_id: plan_id.to_owned(),
                        node_id: node_id.to_owned(),
                        attempt,
                        test_command: row.get(0)?,
                        test_ids: Vec::new(),
                        red_at_sha: row.get(2)?,
                        red_exit_code: row.get(3)?,
                        red_output_digest: row.get(4)?,
                        red_excerpt: row.get(5)?,
                        green_at_sha: row.get(6)?,
                        green_exit_code: row.get(7)?,
                        green_output_digest: row.get(8)?,
                        green_excerpt: row.get(9)?,
                        head_sha: row.get(10)?,
                        diffstat: row.get(11)?,
                        tests_passed: row.get(12)?,
                        tests_failed: row.get(13)?,
                        recorded_at: row.get(14)?,
                    },
                ))
            },
        )
        .optional()?;
    row.map(|(test_ids, witness)| {
        Ok(LaneCompletionWitness {
            test_ids: serde_json::from_str(&test_ids)?,
            ..witness
        })
    })
    .transpose()
}

/// The agents a daemon update must resume, and whether the candidate's activation committed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateResumeList {
    pub update_id: String,
    pub activation_committed_at_ms: Option<i64>,
    /// `(agent_id, resumed_at_ms)` in agent id order.
    pub agents: Vec<(String, Option<i64>)>,
}

/// One agent a daemon update must resume, as carried by the resume outbox payload and the schema-independent handoff file.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct UpdateResumeEntry {
    pub agent_id: String,
    #[serde(default)]
    pub mission_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub runtime_kind: Option<String>,
    #[serde(default)]
    pub control_channel_uri: Option<String>,
    #[serde(default)]
    pub session_bind_token: Option<String>,
    #[serde(default)]
    pub hibernated: bool,
    #[serde(default)]
    pub resumed_at_ms: Option<i64>,
}

impl UpdateResumeEntry {
    pub fn for_agent(agent_id: impl Into<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            ..Self::default()
        }
    }
}

/// The outbox payload of one `update.resume_agent` intent.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct UpdateResumeIntent {
    pub update_id: String,
    pub entry: UpdateResumeEntry,
}

pub fn update_resume_intent_key(update_id: &str, agent_id: &str) -> String {
    format!("update-resume:{update_id}:{agent_id}")
}

/// Keeps the first entry per agent in order and refuses an empty update or agent id.
pub fn dedup_update_resume_entries(
    update_id: &str,
    entries: impl IntoIterator<Item = UpdateResumeEntry>,
) -> Result<Vec<UpdateResumeEntry>, DaemonError> {
    if update_id.is_empty() {
        return Err(DaemonError::Invalid(
            "update resume list needs an update_id".into(),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::new();
    for entry in entries {
        if entry.agent_id.is_empty() {
            return Err(DaemonError::Invalid(format!(
                "update {update_id} resume list names an empty agent_id"
            )));
        }
        if seen.insert(entry.agent_id.clone()) {
            unique.push(entry);
        }
    }
    Ok(unique)
}

/// Writes the activation row, every missing resume row, and one resume intent per still-unresumed agent.
fn stage_update_resume_rows(
    tx: &mut Tx<'_>,
    update_id: &str,
    entries: &[UpdateResumeEntry],
    listed_at_ms: i64,
) -> Result<(), DaemonError> {
    // 0012/0013 refuse a replacing INSERT with RAISE(ABORT), which INSERT OR IGNORE does not suppress.
    tx.sql.execute(
        "INSERT INTO update_activations (update_id, listed_at_ms)
         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM update_activations WHERE update_id = ?1)",
        params![update_id, listed_at_ms],
    )?;
    for entry in entries {
        tx.sql.execute(
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms)
             SELECT ?1, ?2, ?3 WHERE NOT EXISTS
               (SELECT 1 FROM update_resume_list WHERE update_id = ?1 AND agent_id = ?2)",
            params![update_id, entry.agent_id, listed_at_ms],
        )?;
    }
    Ok(())
}

fn enqueue_update_resume(
    tx: &mut Tx<'_>,
    update_id: &str,
    entry: &UpdateResumeEntry,
) -> Result<(), DaemonError> {
    let payload = serde_json::to_vec(&UpdateResumeIntent {
        update_id: update_id.to_owned(),
        entry: UpdateResumeEntry {
            resumed_at_ms: None,
            ..entry.clone()
        },
    })?;
    tx.enqueue(
        update_resume_intent_key(update_id, &entry.agent_id),
        UPDATE_RESUME_OUTBOX_KIND,
        (v1::Agent::KIND, &entry.agent_id),
        payload,
    );
    Ok(())
}

/// Records the resume list and its resume intents in one savepoint before the predecessor fences its writes; replays are no-ops.
pub fn put_update_resume_list(
    tx: &mut Tx<'_>,
    update_id: &str,
    agent_ids: &[String],
    now_ms: i64,
) -> Result<(), DaemonError> {
    let entries = agent_ids
        .iter()
        .map(|agent_id| UpdateResumeEntry::for_agent(agent_id.clone()));
    put_update_resume_entries(tx, update_id, entries, now_ms)
}

/// [`put_update_resume_list`] carrying each agent's runtime resume details in its intent.
pub fn put_update_resume_entries(
    tx: &mut Tx<'_>,
    update_id: &str,
    entries: impl IntoIterator<Item = UpdateResumeEntry>,
    now_ms: i64,
) -> Result<(), DaemonError> {
    let entries = dedup_update_resume_entries(update_id, entries)?;
    tx.savepoint(|tx| -> Result<(), DaemonError> {
        stage_update_resume_rows(tx, update_id, &entries, now_ms)?;
        for entry in &entries {
            enqueue_update_resume(tx, update_id, entry)?;
        }
        Ok(())
    })?
}

/// Idempotently imports a handoff into the 0012+ tables honoring its recorded commit and resume times; returns the agents still pending.
pub fn import_update_resume_handoff(
    tx: &mut Tx<'_>,
    update_id: &str,
    entries: &[UpdateResumeEntry],
    activation_committed_at_ms: Option<i64>,
    now_ms: i64,
) -> Result<usize, DaemonError> {
    let entries = dedup_update_resume_entries(update_id, entries.iter().cloned())?;
    if activation_committed_at_ms.is_none()
        && let Some(entry) = entries.iter().find(|entry| entry.resumed_at_ms.is_some())
    {
        return Err(DaemonError::Invalid(format!(
            "handoff for update {update_id} records agent {} resumed before the activation committed",
            entry.agent_id
        )));
    }
    tx.savepoint(|tx| -> Result<usize, DaemonError> {
        stage_update_resume_rows(tx, update_id, &entries, now_ms)?;
        if let Some(committed_at_ms) = activation_committed_at_ms {
            commit_update_activation(tx.sql, update_id, committed_at_ms)?;
        }
        let mut pending = 0;
        for entry in &entries {
            if let Some(resumed_at_ms) = entry.resumed_at_ms {
                mark_update_agent_resumed(tx.sql, update_id, &entry.agent_id, resumed_at_ms)?;
            }
            let resumed: Option<i64> = tx.sql.query_row(
                "SELECT resumed_at_ms FROM update_resume_list WHERE update_id = ?1 AND agent_id = ?2",
                params![update_id, entry.agent_id],
                |row| row.get(0),
            )?;
            if resumed.is_none() {
                enqueue_update_resume(tx, update_id, entry)?;
                pending += 1;
            } else {
                settle_update_resume_intent(tx.sql, update_id, &entry.agent_id)?;
            }
        }
        Ok(pending)
    })?
}

/// The resume intents of `update_id` whose agent has not resumed, in listing order.
pub fn list_pending_update_resume_agents(
    conn: &Connection,
    update_id: &str,
) -> Result<Vec<UpdateResumeEntry>, DaemonError> {
    let prefix = update_resume_intent_key(update_id, "");
    let payloads: Vec<Vec<u8>> = conn
        .prepare(
            "SELECT o.payload FROM outbox o
             JOIN update_resume_list r ON r.update_id = ?2 AND r.agent_id = o.target_id
             WHERE o.kind = ?1 AND o.target_kind = ?4 AND o.state != 'done'
               AND substr(o.intent_key, 1, length(?3)) = ?3
               AND r.resumed_at_ms IS NULL
             ORDER BY r.listed_at_ms, r.rowid",
        )?
        .query_map(
            params![
                UPDATE_RESUME_OUTBOX_KIND,
                update_id,
                prefix,
                v1::Agent::KIND
            ],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?;
    payloads
        .iter()
        .map(|payload| {
            let intent: UpdateResumeIntent = serde_json::from_slice(payload)?;
            if intent.update_id != update_id {
                return Err(DaemonError::Invalid(format!(
                    "resume intent for {} filed under update {update_id}",
                    intent.update_id
                )));
            }
            Ok(intent.entry)
        })
        .collect()
}

/// Marks one agent's resume intent done; a missing or already-done intent is a no-op.
pub fn settle_update_resume_intent(
    conn: &Connection,
    update_id: &str,
    agent_id: &str,
) -> Result<(), DaemonError> {
    conn.execute(
        "UPDATE outbox SET state = 'done' WHERE intent_key = ?1 AND kind = ?2 AND state != 'done'",
        params![
            update_resume_intent_key(update_id, agent_id),
            UPDATE_RESUME_OUTBOX_KIND
        ],
    )?;
    Ok(())
}

/// Retires every open resume intent of an update that rolled back, so no later daemon replays it.
pub fn abandon_update_resume_intents(
    conn: &Connection,
    update_id: &str,
) -> Result<usize, DaemonError> {
    let prefix = update_resume_intent_key(update_id, "");
    Ok(conn.execute(
        "UPDATE outbox SET state = 'done'
         WHERE kind = ?1 AND state != 'done' AND substr(intent_key, 1, length(?2)) = ?2",
        params![UPDATE_RESUME_OUTBOX_KIND, prefix],
    )?)
}

/// Commits `update_id`'s activation, first listing it when a pre-0012 predecessor never could; a replay is a no-op.
pub fn ensure_update_activation_committed(
    conn: &Connection,
    update_id: &str,
    now_ms: i64,
) -> Result<(), DaemonError> {
    conn.execute(
        "INSERT INTO update_activations (update_id, listed_at_ms)
         SELECT ?1, ?2 WHERE NOT EXISTS (SELECT 1 FROM update_activations WHERE update_id = ?1)",
        params![update_id, now_ms],
    )?;
    commit_update_activation(conn, update_id, now_ms)?;
    Ok(())
}

/// Records one agent's post-commit resume and retires its intent; true only for the first resume.
pub fn complete_update_agent_resume(
    conn: &Connection,
    update_id: &str,
    agent_id: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let first = mark_update_agent_resumed(conn, update_id, agent_id, now_ms)?;
    let already_resumed = first
        || conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM update_resume_list r
                JOIN update_activations a ON a.update_id = r.update_id
                WHERE r.update_id = ?1 AND r.agent_id = ?2
                  AND a.activation_committed = 1 AND r.resumed_at_ms IS NOT NULL
            )",
            params![update_id, agent_id],
            |row| row.get::<_, bool>(0),
        )?;
    if already_resumed {
        settle_update_resume_intent(conn, update_id, agent_id)?;
    }
    Ok(first)
}

/// The agents of `update_id` the 0012+ resume list records as resumed.
pub fn resumed_update_agents(
    conn: &Connection,
    update_id: &str,
) -> Result<std::collections::HashSet<String>, DaemonError> {
    conn.prepare(
        "SELECT agent_id FROM update_resume_list WHERE update_id = ?1 AND resumed_at_ms IS NOT NULL",
    )?
    .query_map(params![update_id], |row| row.get(0))?
    .collect::<Result<_, _>>()
    .map_err(DaemonError::from)
}

/// The environment identity a state database belongs to; `None` before its first open.
pub fn environment_id_of(conn: &Connection) -> Result<Option<String>, DaemonError> {
    conn.query_row(
        "SELECT environment_id FROM environment WHERE singleton = 1",
        [],
        |row| row.get(0),
    )
    .optional()
    .map_err(DaemonError::from)
}

/// Whether the database has the 0012 update activation tables.
pub fn has_update_activation_tables(conn: &Connection) -> Result<bool, DaemonError> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'update_activations')",
        [],
        |row| row.get(0),
    )?)
}

/// The durable activation record of one update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateActivation {
    pub update_id: String,
    pub listed_at_ms: i64,
    pub activation_committed_at_ms: Option<i64>,
}

pub fn get_update_activation(
    conn: &Connection,
    update_id: &str,
) -> Result<Option<UpdateActivation>, DaemonError> {
    conn.query_row(
        "SELECT listed_at_ms, activation_committed_at_ms FROM update_activations WHERE update_id = ?1",
        params![update_id],
        |row| {
            Ok(UpdateActivation {
                update_id: update_id.to_owned(),
                listed_at_ms: row.get(0)?,
                activation_committed_at_ms: row.get(1)?,
            })
        },
    )
    .optional()
    .map_err(DaemonError::from)
}

pub fn get_update_resume_list(
    conn: &Connection,
    update_id: &str,
) -> Result<Option<UpdateResumeList>, DaemonError> {
    let Some(activation_committed_at_ms) = conn
        .query_row(
            "SELECT activation_committed_at_ms FROM update_activations WHERE update_id = ?1",
            params![update_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let agents = conn
        .prepare(
            "SELECT agent_id, resumed_at_ms FROM update_resume_list
             WHERE update_id = ?1 ORDER BY agent_id",
        )?
        .query_map(params![update_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(Some(UpdateResumeList {
        update_id: update_id.to_owned(),
        activation_committed_at_ms,
        agents,
    }))
}

/// Returns true only for the call that commits the activation; a replay is a no-op.
pub fn commit_update_activation(
    conn: &Connection,
    update_id: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let changed = conn.execute(
        "UPDATE update_activations SET activation_committed = 1, activation_committed_at_ms = ?2
         WHERE update_id = ?1 AND activation_committed = 0",
        params![update_id, now_ms],
    )?;
    Ok(changed == 1)
}

/// The revision of the built-in default policy; explicit rows start above it so they stale default approvals.
pub const IMPLICIT_MODEL_POLICY_REVISION: i64 = 1;

/// The spawn a caller resolved server-side; an approval is consumable only for exactly this tuple and requester.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSpawn<'a> {
    pub role: &'a str,
    pub route_spec: &'a str,
    pub selected_model: &'a str,
    pub reasoning_effort: &'a str,
    pub account_id: &'a str,
    pub account_generation: i64,
    pub policy_revision: i64,
    pub requester_mission_id: &'a str,
    pub requester_agent_id: &'a str,
}

/// Moves a `once` approval to `used` only when it binds exactly `spawn`, the requester and both epochs are current.
pub fn consume_model_approval(
    conn: &Connection,
    approval_id: &str,
    spawn: &ResolvedSpawn<'_>,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    if spawn.requester_mission_id.is_empty()
        || spawn.requester_agent_id.is_empty()
        || spawn.policy_revision < IMPLICIT_MODEL_POLICY_REVISION
        || spawn.account_generation < 1
    {
        return Ok(false);
    }
    let changed = conn.execute(
        "UPDATE model_approval_bindings AS b SET state = 'used', used_at_ms = ?11
         WHERE b.approval_id = ?1 AND b.state = 'approved' AND b.scope = 'once'
           AND b.requester_mission_id = ?9 AND b.requester_agent_id = ?10
           AND b.requester_mission_id <> '' AND b.requester_agent_id <> ''
           AND b.role = ?2 AND b.route_spec = ?3 AND b.selected_model = ?4
           AND b.reasoning_effort = ?5 AND b.account_id = ?6
           AND b.account_generation = ?7 AND b.policy_revision = ?8
           AND ?7 = (SELECT a.generation FROM account_sources a
                     WHERE a.account_id = ?6 AND a.enabled = 1)
           AND (
             (?8 = ?12 AND NOT EXISTS (SELECT 1 FROM model_approval_policies p
                                       WHERE p.role = ?2 AND p.model = ?4))
             OR (?8 > ?12 AND ?8 = (SELECT p.policy_revision FROM model_approval_policies p
                                    WHERE p.role = ?2 AND p.model = ?4))
           )",
        params![
            approval_id,
            spawn.role,
            spawn.route_spec,
            spawn.selected_model,
            spawn.reasoning_effort,
            spawn.account_id,
            spawn.account_generation,
            spawn.policy_revision,
            spawn.requester_mission_id,
            spawn.requester_agent_id,
            now_ms,
            IMPLICIT_MODEL_POLICY_REVISION,
        ],
    )?;
    Ok(changed == 1)
}

/// Verifies an active model approval grant (`mission` or `role` scope) against the exact spawn and live epochs.
pub fn verify_model_approval_grant(
    conn: &Connection,
    grant_id: &str,
    scope: &str,
    mission_id: Option<&str>,
    spawn: &ResolvedSpawn<'_>,
) -> Result<bool, DaemonError> {
    if spawn.requester_mission_id.is_empty()
        || spawn.requester_agent_id.is_empty()
        || spawn.policy_revision < IMPLICIT_MODEL_POLICY_REVISION
        || spawn.account_generation < 1
    {
        return Ok(false);
    }
    let matches_scope = match scope {
        "mission" => mission_id == Some(spawn.requester_mission_id),
        "role" => mission_id.is_none(),
        _ => false,
    };
    if !matches_scope {
        return Ok(false);
    }
    let matched = conn
        .prepare_cached(
            "SELECT EXISTS (
               SELECT 1 FROM model_approval_grants AS g
               WHERE g.grant_id = ?1 AND g.scope = ?2 AND g.revoked_at_ms IS NULL
                 AND ((?2 = 'mission' AND g.mission_id = ?3)
                      OR (?2 = 'role' AND g.mission_id IS NULL))
                 AND g.role = ?4 AND g.route_spec = ?5 AND g.selected_model = ?6
                 AND g.reasoning_effort = ?7 AND g.account_id = ?8
                 AND g.account_generation = ?9 AND g.policy_revision = ?10
                 AND ?9 = (SELECT a.generation FROM account_sources a
                           WHERE a.account_id = ?8 AND a.enabled = 1)
                 AND (
                   (?10 = ?11 AND NOT EXISTS (SELECT 1 FROM model_approval_policies p
                                              WHERE p.role = ?4 AND p.model = ?6))
                   OR (?10 > ?11 AND ?10 = (SELECT p.policy_revision FROM model_approval_policies p
                                            WHERE p.role = ?4 AND p.model = ?6))
                 )
             )",
        )?
        .query_row(
            params![
                grant_id,
                scope,
                mission_id,
                spawn.role,
                spawn.route_spec,
                spawn.selected_model,
                spawn.reasoning_effort,
                spawn.account_id,
                spawn.account_generation,
                spawn.policy_revision,
                IMPLICIT_MODEL_POLICY_REVISION,
            ],
            |row| row.get::<_, bool>(0),
        )?;
    Ok(matched)
}

/// SQL bounds `home_path` portably; absoluteness is platform-specific (drive letters, UNC), so it is checked here.
pub fn validate_account_home(home_path: &str) -> Result<(), DaemonError> {
    akort_proto::validate_account_home_path(home_path)
        .map_err(|error| DaemonError::Invalid(format!("account home {home_path:?}: {error}")))
}

/// Returns true only for the first resume after a committed activation, so a resume never runs twice.
pub fn mark_update_agent_resumed(
    conn: &Connection,
    update_id: &str,
    agent_id: &str,
    now_ms: i64,
) -> Result<bool, DaemonError> {
    let changed = conn.execute(
        "UPDATE update_resume_list SET resumed_at_ms = ?3
         WHERE update_id = ?1 AND agent_id = ?2 AND resumed_at_ms IS NULL
           AND EXISTS (SELECT 1 FROM update_activations a
                       WHERE a.update_id = ?1 AND a.activation_committed = 1)",
        params![update_id, agent_id, now_ms],
    )?;
    Ok(changed == 1)
}

fn load_state(conn: &Connection) -> Result<DaemonState, DaemonError> {
    let mut state = DaemonState::default();
    {
        let mut stmt = conn.prepare("SELECT kind, body FROM entities ORDER BY kind, id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let kind: String = row.get(0)?;
            let body: Vec<u8> = row.get(1)?;
            state.tables.load_row(&kind, &body)?;
        }
    }
    {
        let mut stmt = conn.prepare("SELECT body FROM recovery_batches ORDER BY recovery_id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let body: Vec<u8> = row.get(0)?;
            state.tables.load_row("recovery_batches", &body)?;
        }
    }
    {
        let mut stmt =
            conn.prepare("SELECT body FROM recovery_leads ORDER BY recovery_id, lead_id")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let body: Vec<u8> = row.get(0)?;
            state.tables.load_row("recovery_leads", &body)?;
        }
    }
    let internal: Option<String> = conn
        .query_row(
            "SELECT body FROM state_snapshots WHERE key = ?1",
            params![INTERNAL_SNAPSHOT_KEY],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(body) = internal {
        state.internal = serde_json::from_str(&body)?;
    }
    state.internal.pipelining =
        std::sync::Arc::new(crate::plan_engine::pipelining::store::load(conn)?);
    Ok(state)
}

struct WriterMailbox {
    /// Holds admitted jobs alongside their bounded semaphore permits plus the shutdown flag.
    queue: StdMutex<(VecDeque<(Job, OwnedSemaphorePermit)>, bool)>,
    wake: Condvar,
}

pub(crate) struct Store {
    pub env: String,
    pub epoch: String,
    pub path: PathBuf,
    pub state: Arc<RwLock<DaemonState>>,
    pub events: broadcast::Sender<Arc<CommitBatch>>,
    pub process_effects_notify: Arc<Notify>,
    head: Arc<AtomicU64>,
    permits: Arc<Semaphore>,
    mailbox: Arc<WriterMailbox>,
    reader: Arc<Mutex<Connection>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

pub(crate) struct OpenOptions<'a> {
    pub state_dir: &'a Path,
    pub environment_id: Option<&'a str>,
    pub clock: Arc<dyn crate::clock::Clock>,
    pub outbox_notify: Arc<Notify>,
    pub mesh: crate::mesh::MeshRuntime,
}

/// What a read-only preflight of a state database found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightReport {
    pub schema_version: u32,
    pub environment_id: Option<String>,
    pub head: u64,
}

/// A migrated, projection-loaded state database that has run no boot writer transaction yet.
pub(crate) struct PreflightStore {
    conn: Connection,
    path: PathBuf,
    environment_id: Option<String>,
    existing: Option<(String, String)>,
    head: u64,
    state: DaemonState,
}

impl PreflightStore {
    /// `PRAGMA quick_check` plus schema and identity sanity; writes nothing.
    pub(crate) fn validate_health(&self) -> Result<PreflightReport, DaemonError> {
        let verdicts: Vec<String> = self
            .conn
            .prepare("PRAGMA quick_check")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        if verdicts.as_slice() != ["ok"] {
            return Err(DaemonError::Invalid(format!(
                "state database failed quick_check: {}",
                verdicts.join("; ")
            )));
        }
        let schema_version = schema_version_conn(&self.conn)?;
        if i64::from(schema_version) != LATEST_SCHEMA_VERSION {
            return Err(DaemonError::Invalid(format!(
                "state database is at schema {schema_version}, expected {LATEST_SCHEMA_VERSION}"
            )));
        }
        Ok(PreflightReport {
            schema_version,
            environment_id: self.existing.as_ref().map(|(env, _)| env.clone()),
            head: self.head,
        })
    }

    /// Resolves the environment identity, runs `prepare` and starts the writer: the boot half of [`Store::open`].
    pub(crate) fn finalize_open(
        self,
        runtime: StoreRuntime,
        prepare: impl FnOnce(&mut Writer) -> Result<(), DaemonError>,
    ) -> Result<Store, DaemonError> {
        let identity = match self.existing.clone() {
            Some(found) => found,
            None => {
                let env = self
                    .environment_id
                    .clone()
                    .unwrap_or_else(|| format!("env-{}", uuid::Uuid::now_v7()));
                let epoch = uuid::Uuid::now_v7().to_string();
                self.conn.execute(
                    "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, ?2, ?3)",
                    params![env, epoch, Utc::now().to_rfc3339()],
                )?;
                (env, epoch)
            }
        };
        Store::start(self, identity, runtime, prepare)
    }
}

/// The runtime handles a finalized [`Store`] wires into its writer.
pub(crate) struct StoreRuntime {
    pub clock: Arc<dyn crate::clock::Clock>,
    pub outbox_notify: Arc<Notify>,
    pub mesh: crate::mesh::MeshRuntime,
}

/// Migrates, loads and health-checks the existing database in `state_dir` without any boot write, then closes it.
pub fn preflight_state_dir(
    state_dir: &Path,
    environment_id: Option<&str>,
) -> Result<PreflightReport, DaemonError> {
    let db_path = state_dir.join(DATABASE_FILE);
    if !db_path.is_file() {
        return Err(DaemonError::Invalid(format!(
            "no state database at {}",
            db_path.display()
        )));
    }
    let preflight = Store::open_preflight(state_dir, environment_id)?;
    let report = preflight.validate_health()?;
    if report.environment_id.is_none() {
        return Err(DaemonError::Invalid(
            "state database has no environment identity".into(),
        ));
    }
    Ok(report)
}

impl Store {
    /// Opens (or creates) the state database, checks migrations and machine identity, loads the
    /// projection and lets `prepare` run synchronous host writes (recovery, seeding) before serving.
    pub(crate) fn open(
        options: OpenOptions<'_>,
        prepare: impl FnOnce(&mut Writer) -> Result<(), DaemonError>,
    ) -> Result<Self, DaemonError> {
        Self::open_preflight(options.state_dir, options.environment_id)?.finalize_open(
            StoreRuntime {
                clock: options.clock,
                outbox_notify: options.outbox_notify,
                mesh: options.mesh,
            },
            prepare,
        )
    }

    /// Runs the append-only migrations, checks identity and loads the projection, writing no boot rows.
    pub(crate) fn open_preflight(
        state_dir: &Path,
        environment_id: Option<&str>,
    ) -> Result<PreflightStore, DaemonError> {
        std::fs::create_dir_all(state_dir)?;
        let path = state_dir.join(DATABASE_FILE);
        let mut conn = Connection::open(&path)?;
        configure(&conn)?;
        migrate(&mut conn)?;
        let existing: Option<(String, String)> = conn
            .query_row(
                "SELECT environment_id, stream_epoch FROM environment WHERE singleton = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((found, _)) = &existing
            && let Some(expected) = environment_id
            && expected != found
        {
            return Err(DaemonError::IdentityMismatch {
                expected: expected.to_owned(),
                found: found.clone(),
            });
        }
        let head = match &existing {
            Some((env, epoch)) => conn.query_row(
                "SELECT COALESCE(MAX(cursor), 0) FROM event_log WHERE environment_id = ?1 AND stream_epoch = ?2",
                params![env, epoch],
                |row| row.get::<_, i64>(0),
            )? as u64,
            None => 0,
        };
        let state = load_state(&conn)?;
        Ok(PreflightStore {
            conn,
            path,
            environment_id: environment_id.map(str::to_owned),
            existing,
            head,
            state,
        })
    }

    fn start(
        opened: PreflightStore,
        (env, epoch): (String, String),
        options: StoreRuntime,
        prepare: impl FnOnce(&mut Writer) -> Result<(), DaemonError>,
    ) -> Result<Self, DaemonError> {
        let PreflightStore {
            conn,
            path,
            head,
            state,
            ..
        } = opened;
        let state = Arc::new(RwLock::new(state));
        let head_shared = Arc::new(AtomicU64::new(head));
        let (events, _) = broadcast::channel(EVENT_FANOUT_DEPTH);
        let process_effects_notify = Arc::new(Notify::new());
        let mut writer = Writer {
            conn,
            state: state.clone(),
            env: env.clone(),
            epoch: epoch.clone(),
            head,
            head_shared: head_shared.clone(),
            events: events.clone(),
            outbox_notify: options.outbox_notify,
            process_effects_notify: process_effects_notify.clone(),
            clock: options.clock,
            mesh: options.mesh,
        };
        prepare(&mut writer)?;

        let reader = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        reader.busy_timeout(std::time::Duration::from_secs(5))?;

        let permits = Arc::new(Semaphore::new(MAILBOX_DEPTH));
        let mailbox = Arc::new(WriterMailbox {
            queue: StdMutex::new((VecDeque::with_capacity(MAILBOX_DEPTH), false)),
            wake: Condvar::new(),
        });
        let worker_mailbox = mailbox.clone();
        let thread = std::thread::Builder::new()
            .name(format!("akortd-writer-{env}"))
            .spawn(move || {
                loop {
                    let next = {
                        let mut state = worker_mailbox
                            .queue
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        while state.0.is_empty() && !state.1 {
                            state = worker_mailbox
                                .wake
                                .wait(state)
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                        }
                        match state.0.pop_front() {
                            Some(entry) => entry,
                            None => break,
                        }
                    };
                    let (job, _permit) = next;
                    job(&mut writer);
                }
            })?;
        Ok(Self {
            env,
            epoch,
            path,
            state,
            events,
            process_effects_notify,
            head: head_shared,
            permits,
            mailbox,
            reader: Arc::new(Mutex::new(reader)),
            thread: Mutex::new(Some(thread)),
        })
    }

    pub fn head(&self) -> u64 {
        self.head.load(Ordering::Acquire)
    }

    pub async fn run<R: Send + 'static>(
        &self,
        job: impl FnOnce(&mut Writer) -> R + Send + 'static,
    ) -> Result<R, DaemonError> {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| DaemonError::WriterStopped)?;
        let (reply, response) = oneshot::channel();
        {
            let mut state = self
                .mailbox
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.1 {
                return Err(DaemonError::WriterStopped);
            }
            state.0.push_back((
                Box::new(move |writer: &mut Writer| {
                    let _ = reply.send(job(writer));
                }),
                permit,
            ));
            self.mailbox.wake.notify_one();
        }
        response.await.map_err(|_| DaemonError::WriterStopped)
    }

    pub async fn read_sql<R: Send + 'static>(
        &self,
        read: impl FnOnce(&Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, DaemonError> {
        let reader = self.reader.clone();
        tokio::task::spawn_blocking(move || {
            let conn = reader.lock();
            read(&conn)
        })
        .await
        .map_err(|error| DaemonError::Invalid(format!("reader task failed: {error}")))?
    }

    /// Stops accepting new jobs and drains every already-admitted job before exiting; idempotent.
    pub fn shutdown(&self) {
        self.permits.close();
        {
            let mut state = self
                .mailbox
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.1 = true;
            self.mailbox.wake.notify_all();
        }
        if let Some(thread) = self.thread.lock().take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Runs a decision against a detached projection backed by a throwaway in-memory ledger.
pub(crate) fn run_detached<R>(
    state: &mut DaemonState,
    env: &str,
    now: DateTime<Utc>,
    decide: impl FnOnce(&mut Tx) -> Result<R, crate::error::Rejection>,
) -> Result<Result<R, crate::error::Rejection>, DaemonError> {
    let mut conn = Connection::open_in_memory()?;
    migrate(&mut conn)?;
    let mut tx = Tx {
        state,
        sql: &conn,
        now,
        env,
        actor: "host",
        device: "host",
        request_id: None,
        next_cursor: 1,
        undo: Vec::new(),
        writes: Vec::new(),
        events: Vec::new(),
        settled_receipts: Vec::new(),
        outbox: Vec::new(),
        wake_outbox: false,
        internal_backup: None,
        epoch: "",
        flushed: Flushed::default(),
        fatal: None,
        file_lock_before: Default::default(),
        mesh_effects: Vec::new(),
        rollback_hooks: RollbackHooks::default(),
    };
    let result = decide(&mut tx);
    let fatal = tx.fatal.take();
    let mut staged = tx.into_staged();
    if let Some(reason) = fatal {
        staged.rollback(state);
        return Err(DaemonError::Invalid(reason));
    }
    if result.is_err() {
        staged.rollback(state);
    } else {
        staged.disarm_rollback();
    }
    Ok(result)
}

pub fn lookup_receipt(
    conn: &Connection,
    actor: &str,
    device_id: &str,
    env: &str,
    request_id: &str,
) -> Result<Option<v1::Receipt>, DaemonError> {
    let body: Option<Vec<u8>> = conn
        .query_row(
            "SELECT receipt FROM receipts WHERE actor = ?1 AND device_id = ?2 AND environment_id = ?3 AND client_request_id = ?4 AND provenance_unknown = 0",
            params![actor, device_id, env, request_id],
            |row| row.get(0),
        )
        .optional()?;
    body.map(|body| v1::Receipt::decode(body.as_slice()).map_err(DaemonError::from))
        .transpose()
}

pub fn read_events(
    conn: &Connection,
    env: &str,
    epoch: &str,
    after: u64,
    through: u64,
    limit: usize,
) -> Result<Vec<(u64, v1::Event, Option<EventScope>)>, DaemonError> {
    let mut stmt = conn.prepare(
        "SELECT cursor, body, scope FROM event_log WHERE environment_id = ?1 AND stream_epoch = ?2 AND cursor > ?3 AND cursor <= ?4 ORDER BY cursor LIMIT ?5",
    )?;
    let mut rows = stmt.query(params![
        env,
        epoch,
        after as i64,
        through as i64,
        limit as i64
    ])?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        let cursor: i64 = row.get(0)?;
        let body: Vec<u8> = row.get(1)?;
        let scope: Option<Vec<u8>> = row.get(2)?;
        let scope = scope
            .map(|bytes| EventScope::decode(bytes.as_slice()))
            .transpose()?;
        events.push((cursor as u64, v1::Event::decode(body.as_slice())?, scope));
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_empty_unblocked_wal_counts_as_truncated() {
        assert!(wal_truncated(0, 0, 0));
        assert!(!wal_truncated(0, 7, 7), "remaining frames fail closed");
        assert!(!wal_truncated(0, 7, 3));
        assert!(!wal_truncated(1, 0, 0));
        assert!(!wal_truncated(0, -1, -1), "a non-WAL database fails closed");
    }

    #[test]
    fn a_truncate_checkpoint_of_a_written_wal_leaves_it_empty() {
        let dir = std::env::temp_dir().join(format!("akort-wal-empty-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join(DATABASE_FILE);
        let mut conn = Connection::open(&path).expect("open");
        configure(&conn).expect("configure");
        migrate(&mut conn).expect("migrate");
        set_meta(&conn, "wal.probe", "1").expect("write a frame");
        checkpoint_truncate(&conn).expect("an unblocked truncate empties the WAL");
        let wal = std::fs::metadata(dir.join(format!("{DATABASE_FILE}-wal"))).map(|m| m.len());
        assert!(matches!(wal, Ok(0) | Err(_)), "WAL left {wal:?} bytes");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocked_wal_checkpoint_keeps_credential_scrub_pending() {
        let dir = std::env::temp_dir().join(format!("akort-scrub-busy-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join(DATABASE_FILE);

        let mut writer = Connection::open(&path).expect("open writer");
        configure(&writer).expect("configure");
        writer
            .busy_timeout(std::time::Duration::from_millis(50))
            .expect("short busy timeout");
        migrate(&mut writer).expect("migrate");
        set_meta(&writer, CREDENTIAL_SCRUB_PENDING_KEY, "1").expect("mark scrub pending");

        let reader = Connection::open(&path).expect("open reader");
        reader
            .execute_batch("BEGIN; SELECT value FROM meta;")
            .expect("hold wal read snapshot");

        let err = compact_after_scrub_conn(&writer)
            .expect_err("blocked wal_checkpoint(TRUNCATE) must fail");
        assert!(
            err.to_string().contains("busy=1"),
            "expected busy=1 from wal_checkpoint(TRUNCATE), got: {err}"
        );
        assert_eq!(
            read_meta(&writer, CREDENTIAL_SCRUB_PENDING_KEY).expect("read meta"),
            Some("1".to_owned()),
            "blocked checkpoint must keep credential_scrub_pending='1'"
        );

        reader.execute_batch("COMMIT;").expect("release snapshot");
        drop(reader);

        compact_after_scrub_conn(&writer).expect("retry succeeds once reader closes");
        assert_eq!(
            read_meta(&writer, CREDENTIAL_SCRUB_PENDING_KEY).expect("read meta"),
            Some("0".to_owned()),
            "verified checkpoint clears credential_scrub_pending='0'"
        );

        drop(writer);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn writer_mailbox_is_bounded_and_drains_admitted_jobs_on_shutdown() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir =
            std::env::temp_dir().join(format!("akort-mailbox-drain-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Arc::new(
            Store::open(
                OpenOptions {
                    state_dir: &dir,
                    environment_id: Some("env-test"),
                    clock: Arc::new(crate::clock::SystemClock),
                    outbox_notify: Arc::new(Notify::new()),
                    mesh: Default::default(),
                },
                |_| Ok(()),
            )
            .expect("open store"),
        );
        assert_eq!(store.permits.available_permits(), MAILBOX_DEPTH);

        let completed = Arc::new(AtomicUsize::new(0));
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let (started_tx, started_rx) = oneshot::channel::<()>();

        // Submit the blocking job through Store::run so subsequent Store::run calls queue behind it.
        let gate_done = completed.clone();
        let store_first = store.clone();
        let first_task = tokio::spawn(async move {
            store_first
                .run(move |_writer| {
                    let _ = started_tx.send(());
                    let _ = gate_rx.recv();
                    gate_done.fetch_add(1, Ordering::AcqRel);
                    Ok::<_, DaemonError>(())
                })
                .await
        });
        started_rx.await.expect("writer picked up first job");

        let mut queued_tasks = Vec::new();
        for _ in 0..8 {
            let store_q = store.clone();
            let done = completed.clone();
            queued_tasks.push(tokio::spawn(async move {
                store_q
                    .run(move |_writer| {
                        done.fetch_add(1, Ordering::AcqRel);
                        Ok::<_, DaemonError>(())
                    })
                    .await
            }));
        }
        // Wait until all 8 queued Store::run calls have acquired bounded mailbox permits.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while store.permits.available_permits() != MAILBOX_DEPTH - 9 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("all 8 queued jobs admitted into bounded mailbox");

        let store_for_shutdown = store.clone();
        let shutdown_thread = std::thread::spawn(move || {
            store_for_shutdown.shutdown();
        });
        // Confirm shutdown has closed admission BEFORE unblocking the writer thread.
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while !store.permits.is_closed() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("shutdown closes mailbox admission");

        let rejected_mid_drain = store.run(|_| Ok::<_, DaemonError>(())).await;
        assert!(matches!(
            rejected_mid_drain,
            Err(DaemonError::WriterStopped)
        ));

        // Unblock the writer: shutdown must drain all 8 already-admitted jobs before joining.
        gate_tx.send(()).expect("unblock writer");
        shutdown_thread.join().expect("shutdown finishes");

        assert_eq!(completed.load(Ordering::Acquire), 9);
        assert!(first_task.await.expect("join first").is_ok());
        for task in queued_tasks {
            assert!(task.await.expect("join queued").is_ok());
        }
        let rejected = store.run(|_| Ok::<_, DaemonError>(())).await;
        assert!(matches!(rejected, Err(DaemonError::WriterStopped)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_digest_matches_sha256_method_nul_request() {
        use sha2::Digest;

        let got = command_digest("QueueRequest", b"payload-bytes");
        let mut hasher = sha2::Sha256::new();
        hasher.update(b"QueueRequest\x00payload-bytes");
        assert_eq!(got, hasher.finalize().to_vec());
        assert_ne!(got, command_digest("QueueReques", b"tpayload-bytes"));
    }

    #[test]
    fn receipts_v6_constraints_and_unknown_prov_index_plan() {
        let mut conn = Connection::open_in_memory().expect("open memory db");
        migrate(&mut conn).expect("apply migrations 1..=7");

        let plan: Vec<String> = {
            let mut stmt = conn
                .prepare(
                    "EXPLAIN QUERY PLAN
                     SELECT 1 FROM receipts
                     WHERE actor = 'principal-a' AND environment_id = 'env-1' AND client_request_id = 'req-1' AND provenance_unknown = 1
                     LIMIT 1",
                )
                .expect("prepare explain");
            stmt.query_map([], |row| row.get::<_, String>(3))
                .expect("query explain")
                .collect::<Result<_, _>>()
                .expect("collect explain")
        };
        assert!(
            plan.iter()
                .any(|detail| detail.contains("receipts_unknown_prov_idx")),
            "expected query plan to use receipts_unknown_prov_idx, got: {plan:?}"
        );

        let zero_epoch = conn.execute(
            "INSERT INTO receipts (
                actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
                committed_cursor, format_version, owner_epoch, command_digest, legacy_target_id,
                is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
             ) VALUES ('a', 'e', 'r1', 'd1', 'M', '0', X'', X'', 1, 1, 0, X'01', NULL, 0, 0, 0)",
            [],
        );
        assert!(zero_epoch.is_err(), "owner_epoch = 0 must violate CHECK");

        let null_digest_new = conn.execute(
            "INSERT INTO receipts (
                actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
                committed_cursor, format_version, owner_epoch, command_digest, legacy_target_id,
                is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
             ) VALUES ('a', 'e', 'r2', 'd1', 'M', '0', X'', X'', 1, 1, 1, NULL, NULL, 0, 0, 0)",
            [],
        );
        assert!(
            null_digest_new.is_err(),
            "is_legacy_pre_0006 = 0 with NULL command_digest must violate CHECK"
        );

        let bad_raw_epoch = conn.execute(
            "INSERT INTO receipts (
                actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
                committed_cursor, format_version, owner_epoch, owner_epoch_raw, command_digest, legacy_target_id,
                is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
             ) VALUES ('a', 'e', 'r3', 'd1', 'M', '0', X'', X'', 1, 1, 1, 'not-a-u64', X'01', NULL, 0, 0, 0)",
            [],
        );
        assert!(
            bad_raw_epoch.is_err(),
            "non-decimal owner_epoch_raw must violate CHECK"
        );
    }

    #[test]
    fn canonical_legacy_target_distinguishes_target_key_collisions() {
        let injected = v1::Target {
            environment_id: "env-1".into(),
            mission_id: Some("m1;entity=a1".into()),
            entity_id: None,
            owner_epoch: 1,
            ..Default::default()
        };
        let separate = v1::Target {
            environment_id: "env-1".into(),
            mission_id: Some("m1".into()),
            entity_id: Some("a1".into()),
            owner_epoch: 1,
            ..Default::default()
        };
        assert_eq!(
            crate::staging::target_key(&injected),
            crate::staging::target_key(&separate),
            "target_key collides delimiter-injected mission_id with separate fields"
        );
        assert_ne!(
            canonical_legacy_target(Some(&injected)),
            canonical_legacy_target(Some(&separate))
        );

        let empty_mission = v1::Target {
            environment_id: "env-1".into(),
            mission_id: Some(String::new()),
            entity_id: Some("a1".into()),
            owner_epoch: 0,
            ..Default::default()
        };
        let unset_mission = v1::Target {
            environment_id: "env-1".into(),
            mission_id: None,
            entity_id: Some("a1".into()),
            owner_epoch: 0,
            ..Default::default()
        };
        assert_eq!(
            crate::staging::target_key(&empty_mission),
            crate::staging::target_key(&unset_mission)
        );
        assert_ne!(
            canonical_legacy_target(Some(&empty_mission)),
            canonical_legacy_target(Some(&unset_mission))
        );

        let other_env = v1::Target {
            environment_id: "env-2".into(),
            entity_id: Some("a1".into()),
            owner_epoch: 0,
            ..Default::default()
        };
        assert_eq!(
            crate::staging::target_key(&unset_mission),
            crate::staging::target_key(&other_env)
        );
        assert_ne!(
            canonical_legacy_target(Some(&unset_mission)),
            canonical_legacy_target(Some(&other_env))
        );

        assert_ne!(
            canonical_legacy_target(None),
            canonical_legacy_target(Some(&v1::Target::default()))
        );

        let epoch_max = v1::Target {
            owner_epoch: u64::MAX,
            ..separate.clone()
        };
        assert_eq!(
            canonical_legacy_target(Some(&separate)),
            canonical_legacy_target(Some(&epoch_max)),
            "canonical_legacy_target zeroes owner_epoch before encoding"
        );
    }

    #[tokio::test]
    async fn post_0006_replay_enforces_exact_raw_epoch_without_zero_to_one_normalization() {
        let dir = std::env::temp_dir().join(format!("akort-epoch-exact-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some("env-epoch"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store");

        let rid_one = akort_proto::new_request_id();
        let target_one = v1::Target {
            environment_id: "env-epoch".into(),
            entity_id: Some("agent-1".into()),
            owner_epoch: 1,
            ..Default::default()
        };
        let env_one = CommandEnvelope {
            method: "QueueRequest",
            actor: "principal-a".into(),
            device: "device-a".into(),
            request_id: rid_one.clone(),
            target: Some(target_one.clone()),
            request: b"payload-epoch-1".to_vec(),
            redacted_request: None,
        };
        let committed_one = store
            .run({
                let env = env_one.clone();
                move |w| w.command(&env, |_| Ok(Accepted::completed(1, None)))
            })
            .await
            .expect("run")
            .expect("commit epoch 1");
        let replay_one = store
            .run({
                let env = env_one.clone();
                move |w| w.command(&env, |_| panic!("must replay"))
            })
            .await
            .expect("run")
            .expect("replay epoch 1");
        assert_eq!(replay_one, committed_one);

        let retry_zero_on_one = CommandEnvelope {
            target: Some(v1::Target {
                owner_epoch: 0,
                ..target_one.clone()
            }),
            request: b"different-request-bytes-because-target-changed".to_vec(),
            ..env_one.clone()
        };
        let rejected_zero = store
            .run(move |w| w.command(&retry_zero_on_one, |_| panic!("must reject")))
            .await
            .expect("run")
            .expect("reject epoch 0 on epoch 1 row");
        assert_eq!(rejected_zero.phase, Some(v1::ReceiptPhase::Rejected as i32));
        assert_eq!(
            rejected_zero.issue.as_ref().and_then(|i| i.code),
            Some(v1::IssueCode::RevisionConflict as i32)
        );
        assert_eq!(
            rejected_zero
                .issue
                .as_ref()
                .and_then(|i| i.current_revision),
            Some(1)
        );

        let rid_zero = akort_proto::new_request_id();
        let target_zero = v1::Target {
            environment_id: "env-epoch".into(),
            entity_id: Some("agent-1".into()),
            owner_epoch: 0,
            ..Default::default()
        };
        let env_zero = CommandEnvelope {
            method: "QueueRequest",
            actor: "principal-a".into(),
            device: "device-a".into(),
            request_id: rid_zero.clone(),
            target: Some(target_zero.clone()),
            request: b"payload-epoch-0".to_vec(),
            redacted_request: None,
        };
        let committed_zero = store
            .run({
                let env = env_zero.clone();
                move |w| w.command(&env, |_| Ok(Accepted::completed(1, None)))
            })
            .await
            .expect("run")
            .expect("commit epoch 0");
        let replay_zero = store
            .run({
                let env = env_zero.clone();
                move |w| w.command(&env, |_| panic!("must replay"))
            })
            .await
            .expect("run")
            .expect("replay epoch 0");
        assert_eq!(replay_zero, committed_zero);

        let retry_one_on_zero = CommandEnvelope {
            target: Some(v1::Target {
                owner_epoch: 1,
                ..target_zero.clone()
            }),
            ..env_zero.clone()
        };
        let rejected_one = store
            .run(move |w| w.command(&retry_one_on_zero, |_| panic!("must reject")))
            .await
            .expect("run")
            .expect("reject epoch 1 on epoch 0 row");
        assert_eq!(rejected_one.phase, Some(v1::ReceiptPhase::Rejected as i32));
        assert_eq!(
            rejected_one.issue.as_ref().and_then(|i| i.code),
            Some(v1::IssueCode::RevisionConflict as i32)
        );
        assert_eq!(
            rejected_one.issue.as_ref().and_then(|i| i.current_revision),
            Some(0)
        );

        let rid_max = akort_proto::new_request_id();
        let target_max = v1::Target {
            environment_id: "env-epoch".into(),
            entity_id: Some("agent-1".into()),
            owner_epoch: u64::MAX,
            ..Default::default()
        };
        let env_max = CommandEnvelope {
            method: "QueueRequest",
            actor: "principal-a".into(),
            device: "device-a".into(),
            request_id: rid_max,
            target: Some(target_max.clone()),
            request: b"payload-epoch-max".to_vec(),
            redacted_request: None,
        };
        let committed_max = store
            .run({
                let env = env_max.clone();
                move |w| w.command(&env, |_| Ok(Accepted::completed(1, None)))
            })
            .await
            .expect("run")
            .expect("commit u64::MAX");
        let replay_max = store
            .run({
                let env = env_max.clone();
                move |w| w.command(&env, |_| panic!("must replay"))
            })
            .await
            .expect("run")
            .expect("replay u64::MAX");
        assert_eq!(replay_max, committed_max);

        let retry_clamped = CommandEnvelope {
            target: Some(v1::Target {
                owner_epoch: i64::MAX as u64,
                ..target_max
            }),
            ..env_max
        };
        let rejected_clamped = store
            .run(move |w| w.command(&retry_clamped, |_| panic!("must reject")))
            .await
            .expect("run")
            .expect("reject i64::MAX on u64::MAX row");
        assert_eq!(
            rejected_clamped.phase,
            Some(v1::ReceiptPhase::Rejected as i32)
        );
        assert_eq!(
            rejected_clamped.issue.as_ref().and_then(|i| i.code),
            Some(v1::IssueCode::RevisionConflict as i32)
        );
        assert_eq!(
            rejected_clamped
                .issue
                .as_ref()
                .and_then(|i| i.current_revision),
            Some(u64::MAX)
        );

        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn settle_receipt_scopes_updates_to_device_pk() {
        let dir =
            std::env::temp_dir().join(format!("akort-settle-device-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some("env-settle"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store");

        let req_id = akort_proto::new_request_id();
        let target = v1::Target {
            environment_id: "env-settle".into(),
            owner_epoch: 1,
            ..Default::default()
        };
        for dev in ["device-a", "device-b"] {
            let env = CommandEnvelope {
                method: "QueueRequest",
                actor: "principal-shared".into(),
                device: dev.into(),
                request_id: req_id.clone(),
                target: Some(target.clone()),
                request: format!("payload-{dev}").into_bytes(),
                redacted_request: None,
            };
            let receipt = store
                .run(move |w| w.command(&env, |_| Ok(Accepted::intent(1, None))))
                .await
                .expect("run")
                .expect("command");
            assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Accepted as i32));
        }

        let settle_rid = req_id.clone();
        let settle_target = target.clone();
        store
            .run(move |w| {
                w.internal(move |tx| {
                    tx.settle_receipt(
                        "principal-shared",
                        "",
                        v1::Receipt {
                            client_request_id: settle_rid.clone(),
                            target: Some(settle_target.clone()),
                            phase: Some(v1::ReceiptPhase::Failed as i32),
                            ..Default::default()
                        },
                    );
                    tx.settle_receipt(
                        "",
                        "device-b",
                        v1::Receipt {
                            client_request_id: settle_rid.clone(),
                            target: Some(settle_target.clone()),
                            phase: Some(v1::ReceiptPhase::Failed as i32),
                            ..Default::default()
                        },
                    );
                    tx.settle_receipt(
                        "principal-shared",
                        "device-a",
                        v1::Receipt {
                            client_request_id: settle_rid,
                            target: Some(settle_target),
                            phase: Some(v1::ReceiptPhase::Completed as i32),
                            revision: 2,
                            ..Default::default()
                        },
                    );
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("internal")
            .expect("ok");

        let rid_a = req_id.clone();
        let rec_a = store
            .read_sql(move |c| {
                lookup_receipt(c, "principal-shared", "device-a", "env-settle", &rid_a)
            })
            .await
            .expect("lookup a")
            .expect("present a");
        let rid_b = req_id.clone();
        let rec_b = store
            .read_sql(move |c| {
                lookup_receipt(c, "principal-shared", "device-b", "env-settle", &rid_b)
            })
            .await
            .expect("lookup b")
            .expect("present b");
        assert_eq!(rec_a.phase, Some(v1::ReceiptPhase::Completed as i32));
        assert_eq!(rec_b.phase, Some(v1::ReceiptPhase::Accepted as i32));

        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolve_legacy_receipt_device_enforces_unique_known_legacy_row() {
        let dir =
            std::env::temp_dir().join(format!("akort-resolve-legacy-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some("env-legacy"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store");

        let insert_row = |tx: &Tx,
                          actor: &str,
                          device_id: &str,
                          req_id: &str,
                          is_legacy: i64,
                          prov_unknown: i64| {
            let cmd_digest = (is_legacy == 0).then(|| vec![1u8; 32]);
            tx.sql
                .execute(
                    "INSERT INTO receipts (
                        actor, environment_id, client_request_id, device_id, method, digest, request, receipt,
                        committed_cursor, format_version, owner_epoch, owner_epoch_raw, command_digest,
                        legacy_target_id, is_legacy_pre_0006, legacy_epoch_unset, provenance_unknown
                     ) VALUES (?1, 'env-legacy', ?2, ?3, 'SteerRequest', 'd', X'', X'', 1, 1, 1, '1', ?4, 'none', ?5, 0, ?6)",
                    params![actor, req_id, device_id, cmd_digest, is_legacy, prov_unknown],
                )
                .expect("insert receipt row");
        };

        store
            .run(move |w| {
                w.internal(move |tx| {
                    insert_row(tx, "principal-a", "device-legacy", "rid-unique", 1, 0);
                    insert_row(tx, "principal-a", "device-post", "rid-unique", 0, 0);
                    insert_row(tx, "principal-a", "device-post-only", "rid-post-only", 0, 0);
                    insert_row(tx, "principal-a", "", "rid-unknown", 1, 1);
                    insert_row(
                        tx,
                        "principal-a",
                        "device-marked-unknown",
                        "rid-unknown-nonempty",
                        1,
                        1,
                    );
                    insert_row(tx, "principal-a", "device-1", "rid-ambiguous", 1, 0);
                    insert_row(tx, "principal-a", "device-2", "rid-ambiguous", 1, 0);

                    assert_eq!(
                        tx.resolve_legacy_receipt_device("principal-a", "rid-unique")
                            .expect("resolve unique"),
                        Some("device-legacy".to_owned())
                    );
                    assert_eq!(
                        tx.resolve_legacy_receipt_device("principal-a", "rid-post-only")
                            .expect("post-0006 must not match"),
                        None
                    );
                    assert_eq!(
                        tx.resolve_legacy_receipt_device("principal-a", "rid-unknown")
                            .expect("unknown provenance empty must not match"),
                        None
                    );
                    assert_eq!(
                        tx.resolve_legacy_receipt_device("principal-a", "rid-unknown-nonempty")
                            .expect("unknown provenance non-empty must not match"),
                        None
                    );
                    assert_eq!(
                        tx.resolve_legacy_receipt_device("principal-a", "rid-ambiguous")
                            .expect("ambiguous multi-row must not match"),
                        None
                    );
                    assert_eq!(
                        tx.resolve_legacy_receipt_device("", "rid-unique")
                            .expect("empty actor"),
                        None
                    );
                    assert_eq!(
                        tx.resolve_legacy_receipt_device("principal-a", "")
                            .expect("empty request id"),
                        None
                    );
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("internal")
            .expect("ok");

        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn command_with_guard_runs_before_replay_and_rolls_back_on_error() {
        let dir = std::env::temp_dir().join(format!("akort-pre-replay-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some("env-guard"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store");

        let req_id = akort_proto::new_request_id();
        let env = CommandEnvelope {
            method: "QueueRequest",
            actor: "agent-1".into(),
            device: "agent:agent-1".into(),
            request_id: req_id.clone(),
            target: Some(v1::Target {
                environment_id: "env-guard".into(),
                owner_epoch: 1,
                ..Default::default()
            }),
            request: b"guarded-payload".to_vec(),
            redacted_request: None,
        };
        let committed = store
            .run({
                let env = env.clone();
                move |w| w.command(&env, |_| Ok(Accepted::completed(1, None)))
            })
            .await
            .expect("run")
            .expect("commit");
        let head_after_commit = store.head();

        let denied_replay = store
            .run({
                let env = env.clone();
                move |w| {
                    w.command_with_guard(
                        &env,
                        Some(Box::new(|_conn, _state| {
                            Err(tonic::Status::permission_denied("token revoked"))
                        })),
                        |_| panic!("decide must not run when guard fails"),
                    )
                }
            })
            .await
            .expect("run")
            .expect("storage ok");
        assert_eq!(
            denied_replay
                .expect_err("guard must block replay of existing receipt")
                .code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(store.head(), head_after_commit);

        let allowed_replay = store
            .run({
                let env = env.clone();
                let rid_check = req_id.clone();
                move |w| {
                    w.command_with_guard(
                        &env,
                        Some(Box::new(move |conn, state| {
                            let seen: i64 = conn
                                .query_row(
                                    "SELECT COUNT(*) FROM receipts WHERE client_request_id = ?1",
                                    params![rid_check],
                                    |row| row.get(0),
                                )
                                .expect("query inside immediate tx");
                            assert_eq!(seen, 1);
                            assert_eq!(state.tables.agents.len(), 0);
                            Ok(())
                        })),
                        |_| panic!("decide must not run on replay"),
                    )
                }
            })
            .await
            .expect("run")
            .expect("storage ok")
            .expect("guard ok");
        assert_eq!(allowed_replay, committed);
        assert_eq!(store.head(), head_after_commit);

        let fresh_rid = akort_proto::new_request_id();
        let fresh_env = CommandEnvelope {
            request_id: fresh_rid.clone(),
            ..env
        };
        let denied_fresh = store
            .run(move |w| {
                w.command_with_guard(
                    &fresh_env,
                    Some(Box::new(|_conn, _state| {
                        Err(tonic::Status::permission_denied("fence stale"))
                    })),
                    |_| panic!("decide must not run on fresh denied command"),
                )
            })
            .await
            .expect("run")
            .expect("storage ok");
        assert_eq!(
            denied_fresh.expect_err("fresh command denied").code(),
            tonic::Code::PermissionDenied
        );
        assert_eq!(store.head(), head_after_commit);
        let absent = store
            .read_sql(move |c| {
                lookup_receipt(c, "agent-1", "agent:agent-1", "env-guard", &fresh_rid)
            })
            .await
            .expect("lookup");
        assert_eq!(absent, None);

        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn savepoint_store(name: &str) -> (std::path::PathBuf, Store) {
        savepoint_store_with(name, "env-savepoint", Default::default())
    }

    fn savepoint_store_with(
        name: &str,
        env: &str,
        mesh: crate::mesh::MeshRuntime,
    ) -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some(env),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh,
            },
            |writer| {
                writer.conn.execute_batch(
                    "CREATE TRIGGER refuse_bad BEFORE INSERT ON entities WHEN NEW.id LIKE 'bad%' BEGIN SELECT RAISE(ABORT, 'bad'); END;
                     CREATE TRIGGER refuse_bad_event BEFORE INSERT ON event_log WHEN NEW.aggregate_id = 'bad-event' BEGIN SELECT RAISE(ABORT, 'bad'); END;
                     CREATE TRIGGER refuse_snapshot_insert BEFORE INSERT ON state_snapshots WHEN NEW.body LIKE '%snapfail%' BEGIN SELECT RAISE(ABORT, 'snap'); END;
                     CREATE TRIGGER refuse_snapshot_update BEFORE UPDATE ON state_snapshots WHEN NEW.body LIKE '%snapfail%' BEGIN SELECT RAISE(ABORT, 'snap'); END;
                     CREATE TRIGGER rollback_all BEFORE INSERT ON entities WHEN NEW.id = 'rollback-all' BEGIN SELECT RAISE(ROLLBACK, 'gone'); END;",
                )?;
                Ok(())
            },
        )
        .expect("open store");
        (dir, store)
    }

    fn agent(id: &str) -> v1::Agent {
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: "agents".into(),
                id: id.into(),
                revision: 1,
                environment_id: "env-savepoint".into(),
            }),
            ..Default::default()
        }
    }

    /// Committed agent ids, logged events and the internal sequence, as stored.
    async fn savepoint_outcome(store: &Store) -> (Vec<String>, i64, u64) {
        let sequence = store.state.read().internal.sequence;
        let (ids, events) = store
            .read_sql(|conn| {
                let mut stmt =
                    conn.prepare("SELECT id FROM entities WHERE kind = 'agents' ORDER BY id")?;
                let ids = stmt
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                let events: i64 =
                    conn.query_row("SELECT COUNT(*) FROM event_log", [], |row| row.get(0))?;
                Ok((ids, events))
            })
            .await
            .expect("read");
        (ids, events, sequence)
    }

    async fn receipt_row(store: &Store, id: &str) -> (i64, Vec<u8>) {
        let id = id.to_owned();
        store
            .read_sql(move |conn| {
                Ok(conn.query_row(
                    "SELECT committed_cursor, receipt FROM receipts WHERE client_request_id = ?1",
                    params![id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .await
            .expect("receipt row")
    }

    async fn woke(notify: &Notify) -> bool {
        tokio::time::timeout(std::time::Duration::ZERO, notify.notified())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn wake_outbox_notifies_only_after_a_commit() {
        let notify = Arc::new(Notify::new());
        let dir = std::env::temp_dir().join(format!("akort-wake-outbox-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some("env-wake"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: notify.clone(),
                mesh: Default::default(),
            },
            |_| Ok(()),
        )
        .expect("open store");
        let envelope = |label: &str| CommandEnvelope {
            method: "QueueRequest",
            actor: "owner".into(),
            device: "desktop-local".into(),
            request_id: akort_proto::new_request_id(),
            target: None,
            request: label.as_bytes().to_vec(),
            redacted_request: None,
        };
        let rejected = envelope("rejected");
        store
            .run(move |w| {
                w.command(&rejected, |tx| {
                    tx.wake_outbox();
                    Err(crate::error::invalid())
                })
            })
            .await
            .expect("run")
            .expect("receipt");
        assert!(!woke(&notify).await, "a rejected decision wakes nothing");

        store
            .run(|w| {
                w.internal(|tx| {
                    let refused = tx
                        .savepoint(|tx| {
                            tx.wake_outbox();
                            Err::<(), _>(DaemonError::Invalid("refused".into()))
                        })
                        .expect("savepoint usable");
                    assert!(refused.is_err());
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("commit")
            .expect("decided");
        assert!(
            !woke(&notify).await,
            "a rolled-back savepoint wakes nothing"
        );

        store
            .run(|w| {
                w.internal(|tx| {
                    tx.savepoint(|tx| {
                        tx.wake_outbox();
                        Ok::<_, DaemonError>(())
                    })
                    .expect("savepoint usable")
                    .expect("kept");
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("commit")
            .expect("decided");
        assert!(
            woke(&notify).await,
            "a committed savepoint wakes the worker"
        );

        store
            .run(|w| {
                w.internal(|tx| {
                    tx.wake_outbox();
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("commit")
            .expect("decided");
        assert!(woke(&notify).await, "a committed tx wakes the worker");

        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_savepoint_undoes_only_its_own_sql_memory_and_events() {
        let (dir, store) = savepoint_store("savepoint-fail");
        let envelope = CommandEnvelope {
            method: "QueueRequest",
            actor: "agent-1".into(),
            device: "agent:agent-1".into(),
            request_id: akort_proto::new_request_id(),
            target: None,
            request: b"settled-later".to_vec(),
            redacted_request: None,
        };
        let receipt_id = envelope.request_id.clone();
        store
            .run(move |w| w.command(&envelope, |_| Ok(Accepted::completed(1, None))))
            .await
            .expect("run")
            .expect("receipt");
        let receipt_before = receipt_row(&store, &receipt_id).await;
        let settled_id = receipt_id.clone();
        let mut live = store.events.subscribe();
        let head_before = store.head();
        let (_, events_before, sequence_before) = savepoint_outcome(&store).await;
        let failures = store
            .run(move |w| {
                w.internal(|tx| {
                    tx.put(agent("early"));
                    let kept = tx
                        .savepoint(|tx| {
                            tx.put(agent("kept"));
                            tx.next_id("kept");
                            Ok::<_, DaemonError>(())
                        })
                        .expect("savepoint usable");
                    let flushed = tx
                        .savepoint(|tx| {
                            tx.next_id("bad");
                            tx.emit(Change::Invalidated(v1::Ref::default()));
                            tx.settle_receipt(
                                "agent-1",
                                "agent:agent-1",
                                v1::Receipt {
                                    client_request_id: settled_id,
                                    revision: 99,
                                    ..Default::default()
                                },
                            );
                            tx.put(agent("bad-row"));
                            Ok::<_, DaemonError>(())
                        })
                        .expect("savepoint usable");
                    let event_refused = tx
                        .savepoint(|tx| {
                            tx.put(agent("event-row"));
                            tx.emit(Change::Invalidated(v1::Ref {
                                kind: "agents".into(),
                                id: "bad-event".into(),
                                ..Default::default()
                            }));
                            Ok::<_, DaemonError>(())
                        })
                        .expect("savepoint usable");
                    let refused = tx
                        .savepoint(|tx| {
                            tx.put(agent("refused"));
                            tx.next_id("refused");
                            tx.enqueue("refused", "send", ("agents", "refused"), Vec::new());
                            Err::<(), _>(DaemonError::Invalid("refused".into()))
                        })
                        .expect("savepoint usable");
                    assert!(tx.get::<v1::Agent>("bad-row").is_none());
                    assert!(tx.get::<v1::Agent>("refused").is_none());
                    assert!(tx.get::<v1::Agent>("event-row").is_none());
                    tx.put(agent("late"));
                    Ok([
                        kept.is_err(),
                        flushed.is_err(),
                        event_refused.is_err(),
                        refused.is_err(),
                    ])
                })
            })
            .await
            .expect("run")
            .expect("commit")
            .expect("decided");
        assert_eq!(
            failures,
            [false, true, true, true],
            "a row or event refused at flush fails its own savepoint"
        );
        assert_eq!(
            receipt_row(&store, &receipt_id).await,
            receipt_before,
            "the failed savepoint's receipt settle rolled back"
        );
        let batch = live.try_recv().expect("one published batch");
        let cursors: Vec<u64> = batch.events.iter().map(|(cursor, ..)| *cursor).collect();
        assert_eq!(
            cursors,
            (head_before + 1..=head_before + 3).collect::<Vec<_>>(),
            "published cursors are contiguous across savepoints"
        );
        assert_eq!(
            (batch.head, store.head()),
            (head_before + 3, head_before + 3)
        );
        assert!(live.try_recv().is_err(), "published once, after the commit");

        let (ids, events, sequence) = savepoint_outcome(&store).await;
        assert_eq!(ids, ["early", "kept", "late"]);
        let logged: Vec<i64> = store
            .read_sql(move |conn| {
                let mut stmt =
                    conn.prepare("SELECT cursor FROM event_log WHERE cursor > ?1 ORDER BY cursor")?;
                let rows = stmt
                    .query_map(params![head_before as i64], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .expect("cursors");
        assert_eq!(
            logged,
            cursors.iter().map(|c| *c as i64).collect::<Vec<_>>()
        );
        assert_eq!(
            events - events_before,
            3,
            "the failed savepoints' events never log"
        );
        assert_eq!(
            sequence,
            sequence_before + 1,
            "only the kept savepoint's internal change survives"
        );
        assert!(store.state.read().tables.agents.contains_key("kept"));
        let outbox: i64 = store
            .read_sql(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM outbox", [], |r| r.get(0))?))
            .await
            .expect("outbox");
        assert_eq!(outbox, 0);
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nested_savepoints_roll_back_innermost_first_and_with_their_parent() {
        let (dir, store) = savepoint_store("savepoint-nested");
        let (_, events_before, sequence_before) = savepoint_outcome(&store).await;
        store
            .run(|w| {
                w.internal(|tx| {
                    let parent = tx
                        .savepoint(|tx| {
                            tx.put(agent("parent"));
                            let child = tx
                                .savepoint(|tx| {
                                    tx.next_id("child");
                                    tx.put(agent("bad-child"));
                                    Ok::<_, DaemonError>(())
                                })
                                .expect("usable");
                            assert!(child.is_err());
                            tx.next_id("parent");
                            Ok::<_, DaemonError>(())
                        })
                        .expect("usable");
                    assert!(parent.is_ok());
                    let doomed = tx
                        .savepoint(|tx| {
                            tx.savepoint(|tx| {
                                tx.put(agent("child-of-doomed"));
                                tx.next_id("child");
                                Ok::<_, DaemonError>(())
                            })?
                            .expect("inner commits");
                            Err::<(), _>(DaemonError::Invalid("doomed".into()))
                        })
                        .expect("usable");
                    assert!(doomed.is_err());
                    assert!(tx.get::<v1::Agent>("child-of-doomed").is_none());
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("commit")
            .expect("decided");

        let (ids, events, sequence) = savepoint_outcome(&store).await;
        assert_eq!(ids, ["parent"]);
        assert_eq!(events - events_before, 1);
        assert_eq!(sequence, sequence_before + 1);
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn transcript_with_attachments(id: &str, count: usize) -> v1::TranscriptItem {
        let attachments = (0..count)
            .map(|i| v1::Attachment {
                id: format!("{id}-a{i}"),
                media_type: "image/png".into(),
                byte_size: 1,
                sha256: "0".repeat(64),
                name: "shot.png".into(),
                artifact: Some(v1::Ref {
                    kind: "artifact".into(),
                    id: format!("art-{i}"),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect();
        v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                kind: "transcript".into(),
                id: id.into(),
                revision: 1,
                environment_id: "env-savepoint".into(),
            }),
            thread_id: "thread".into(),
            ordinal: 1,
            attachments,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn transcript_items_over_the_attachment_caps_never_commit_or_stream() {
        let (dir, store) = savepoint_store("attachment-caps");
        let mut live = store.events.subscribe();
        let head_before = store.head();
        let within = store
            .run(|w| {
                w.internal(|tx| {
                    tx.put(transcript_with_attachments(
                        "ok",
                        akort_proto::MAX_ATTACHMENTS_PER_ITEM,
                    ));
                    Ok(())
                })
            })
            .await
            .expect("run");
        assert!(within.is_ok(), "{within:?}");
        assert!(live.try_recv().is_ok(), "an admitted item streams");
        let head_after_ok = store.head();
        assert!(head_after_ok > head_before);

        let mut oversized = transcript_with_attachments("big", 1);
        oversized.attachments[0].name = "n".repeat(akort_proto::MAX_ATTACHMENT_METADATA_BYTES);
        for item in [
            transcript_with_attachments("many", akort_proto::MAX_ATTACHMENTS_PER_ITEM + 1),
            oversized,
        ] {
            let id = crate::state::ref_id(&item.r#ref);
            let refused = store
                .run(move |w| {
                    w.internal(move |tx| {
                        tx.put(agent("alongside"));
                        tx.put(item);
                        Ok(())
                    })
                })
                .await
                .expect("run");
            assert!(refused.is_err(), "{id} must abort the tx");
            assert_eq!(store.head(), head_after_ok, "{id} commits nothing");
            assert!(live.try_recv().is_err(), "{id} never reaches SyncEvents");
            let state = store.state.read();
            assert!(!state.tables.transcript.contains_key(&id));
            assert!(!state.tables.agents.contains_key("alongside"));
        }
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_fatal_savepoint_error_aborts_the_tx_even_if_ignored() {
        let (dir, store) = savepoint_store("savepoint-fatal");
        let head_before = store.head();
        let aborted = store
            .run(|w| {
                w.internal(|tx| {
                    tx.put(agent("before-fatal"));
                    let broken = tx.savepoint(|tx| {
                        tx.sql.execute_batch("RELEASE tx_segment")?;
                        Err::<(), _>(DaemonError::Invalid("then fails".into()))
                    });
                    assert!(broken.is_err(), "ROLLBACK TO a released savepoint fails");
                    tx.put(agent("after-fatal"));
                    Ok(())
                })
            })
            .await
            .expect("run");
        assert!(aborted.is_err(), "the writer refuses to commit");
        let (ids, ..) = savepoint_outcome(&store).await;
        assert!(ids.is_empty());
        assert_eq!(store.head(), head_before);
        assert!(store.state.read().tables.agents.is_empty(), "memory undone");
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rolled_back_savepoints_never_publish_their_flushed_events() {
        let (dir, store) = savepoint_store("savepoint-publish");
        let mut live = store.events.subscribe();
        let head_before = store.head();
        let outcomes = store
            .run(|w| {
                w.internal(|tx| {
                    tx.put(agent("early"));
                    let snapshot = tx
                        .savepoint(|tx| {
                            tx.put(agent("snapshot-row"));
                            tx.internal()
                                .agents
                                .insert("snapfail".into(), Default::default());
                            Ok::<_, DaemonError>(())
                        })
                        .expect("usable");
                    let parent = tx
                        .savepoint(|tx| {
                            tx.savepoint(|tx| {
                                tx.put(agent("released-child"));
                                tx.enqueue("child", "send", ("agents", "child"), Vec::new());
                                Ok::<_, DaemonError>(())
                            })?
                            .expect("child released");
                            Err::<(), _>(DaemonError::Invalid("parent fails".into()))
                        })
                        .expect("usable");
                    tx.put(agent("late"));
                    Ok((snapshot.is_err(), parent.is_err()))
                })
            })
            .await
            .expect("run")
            .expect("commit")
            .expect("decided");
        assert_eq!(outcomes, (true, true));

        let batch = live.try_recv().expect("one published batch");
        let published: Vec<i64> = batch.events.iter().map(|(c, ..)| *c as i64).collect();
        let logged: Vec<i64> = store
            .read_sql(move |conn| {
                let mut stmt =
                    conn.prepare("SELECT cursor FROM event_log WHERE cursor > ?1 ORDER BY cursor")?;
                let rows = stmt
                    .query_map(params![head_before as i64], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .expect("cursors");
        let contiguous: Vec<i64> = (head_before as i64 + 1..=head_before as i64 + 2).collect();
        assert_eq!(published, contiguous, "only early and late publish");
        assert_eq!(logged, contiguous);
        assert_eq!(store.head(), head_before + 2);
        let (ids, ..) = savepoint_outcome(&store).await;
        assert_eq!(ids, ["early", "late"]);
        assert!(!store.state.read().internal.agents.contains_key("snapfail"));
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_savepoint_writes_after_a_fatal_one_even_if_ignored() {
        let (dir, store) = savepoint_store("savepoint-fatal-next");
        let head_before = store.head();
        let aborted = store
            .run(|w| {
                w.internal(|tx| {
                    let fatal = tx.savepoint(|tx| {
                        tx.put(agent("rollback-all"));
                        Ok::<_, DaemonError>(())
                    });
                    assert!(fatal.is_err(), "RAISE(ROLLBACK) ended the whole SQL tx");
                    let next = tx.savepoint(|tx| {
                        tx.put(agent("after-fatal"));
                        Ok::<_, DaemonError>(())
                    });
                    assert!(next.is_err(), "refused before writing anything");
                    Ok(())
                })
            })
            .await
            .expect("run");
        assert!(aborted.is_err(), "the writer refuses to commit");
        let (ids, ..) = savepoint_outcome(&store).await;
        assert!(ids.is_empty(), "nothing autocommitted: {ids:?}");
        assert_eq!(store.head(), head_before);
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_parent_never_flushes_after_an_ignored_fatal_child() {
        let (dir, store) = savepoint_store("savepoint-fatal-nested");
        let head_before = store.head();
        let aborted = store
            .run(|w| {
                w.internal(|tx| {
                    let parent = tx.savepoint(|tx| {
                        let child = tx.savepoint(|tx| {
                            tx.put(agent("rollback-all"));
                            Ok::<_, DaemonError>(())
                        });
                        assert!(child.is_err(), "RAISE(ROLLBACK) ended the whole SQL tx");
                        tx.put(agent("parent-after-fatal"));
                        Ok::<_, DaemonError>(())
                    });
                    assert!(parent.is_err(), "the parent's post-body flush is refused");
                    Ok(())
                })
            })
            .await
            .expect("run");
        assert!(aborted.is_err(), "the writer refuses to commit");
        let (ids, ..) = savepoint_outcome(&store).await;
        assert!(ids.is_empty(), "nothing autocommitted: {ids:?}");
        assert_eq!(store.head(), head_before);
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    const LOCK_LANE: &str = "lane-a";

    fn held_lock() -> v1::FileLock {
        v1::FileLock {
            r#ref: Some(v1::Ref {
                kind: "file_locks".into(),
                id: "repo:src/a.rs".into(),
                revision: 1,
                environment_id: "env-savepoint".into(),
            }),
            repo_id: "repo".into(),
            canonical_path: "src/a.rs".into(),
            holder_lane_id: LOCK_LANE.into(),
            ownership_version: 1,
            ..Default::default()
        }
    }

    fn insert_active_dispatch(tx: &Tx) {
        tx.sql
            .execute(
                "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id,
                   owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state,
                   promotion_state, updated_cursor)
                 VALUES ('d1', 'mission-1', ?1, 'agent', 'peer', 1, 1, 'b', 'd', 0, ?2, ?3, 0)",
                params![
                    LOCK_LANE,
                    crate::mesh::DispatchState::ACTIVE[0].as_str(),
                    crate::mesh::PromotionState::None.as_str()
                ],
            )
            .expect("insert dispatch");
    }

    fn device_grant(device_id: &str) -> crate::mesh::DeviceGrant {
        crate::mesh::DeviceGrant {
            device_id: device_id.into(),
            principal_id: "owner".into(),
            ed25519_pub: [1; 32],
            x25519_pub: [2; 32],
            scopes: crate::mesh::ScopeSet::default(),
            revoked: false,
        }
    }

    #[test]
    fn a_poisoned_tx_refuses_file_lock_writes_and_never_meets_the_interlock() {
        let mut state = DaemonState::default();
        let outcome = run_detached(&mut state, "env-savepoint", Utc::now(), |tx| {
            insert_active_dispatch(tx);
            let fatal = tx.savepoint(|tx| {
                tx.sql.execute_batch("RELEASE tx_segment")?;
                Err::<(), _>(DaemonError::Invalid("then fails".into()))
            });
            assert!(fatal.is_err(), "ROLLBACK TO a released savepoint fails");
            tx.put(held_lock());
            assert_eq!(
                tx.file_lock_puts().count(),
                0,
                "no lock staged after poison"
            );
            assert!(tx.rows::<v1::FileLock>().is_empty(), "memory untouched");
            assert!(tx.remove::<v1::FileLock>("repo:src/a.rs").is_none());
            assert!(crate::mesh::interlock::check_writes(tx).is_ok());
            Ok(())
        });
        assert!(outcome.is_err(), "the poisoned tx still aborts");
        assert!(state.tables.file_locks.is_empty());
    }

    #[tokio::test]
    async fn the_writer_aborts_a_poisoned_tx_without_consulting_the_interlock() {
        const ENV: &str = "env-poison-probe";
        let consulted = || {
            INTERLOCK_CONSULTED
                .lock()
                .iter()
                .filter(|env| *env == ENV)
                .count()
        };
        let (dir, store) = savepoint_store_with("savepoint-poison-lock", ENV, Default::default());
        store
            .run(|w| {
                w.internal(|tx| {
                    tx.put(agent("healthy"));
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("commit")
            .expect("decided");
        assert_eq!(consulted(), 1, "a healthy tx reaches the interlock");

        let head_before = store.head();
        let aborted = store
            .run(|w| {
                w.internal(|tx| {
                    insert_active_dispatch(tx);
                    let fatal = tx.savepoint(|tx| {
                        tx.put(agent("rollback-all"));
                        Ok::<_, DaemonError>(())
                    });
                    assert!(fatal.is_err());
                    tx.put(held_lock());
                    Ok(())
                })
            })
            .await
            .expect("run");
        assert!(
            matches!(aborted, Err(DaemonError::Invalid(_))),
            "{aborted:?}"
        );
        assert_eq!(consulted(), 1, "a poisoned tx never reaches the interlock");
        assert_eq!(store.head(), head_before);
        assert!(store.state.read().tables.file_locks.is_empty());
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rolled_back_savepoints_never_apply_their_mesh_effects() {
        let mesh = crate::mesh::MeshRuntime::default();
        let (dir, store) = savepoint_store_with("savepoint-mesh", "env-savepoint", mesh.clone());
        store
            .run(|w| {
                w.internal(|tx| {
                    tx.after_commit(crate::mesh::MeshEffect::Grant(device_grant("outer")));
                    let failed = tx
                        .savepoint(|tx| {
                            tx.after_commit(crate::mesh::MeshEffect::Grant(device_grant("rolled")));
                            tx.savepoint(|tx| {
                                tx.after_commit(crate::mesh::MeshEffect::Grant(device_grant(
                                    "released-child",
                                )));
                                Ok::<_, DaemonError>(())
                            })?
                            .expect("child released");
                            Err::<(), _>(DaemonError::Invalid("parent fails".into()))
                        })
                        .expect("savepoint usable");
                    assert!(failed.is_err());
                    tx.savepoint(|tx| {
                        tx.after_commit(crate::mesh::MeshEffect::Grant(device_grant("kept")));
                        Ok::<_, DaemonError>(())
                    })
                    .expect("savepoint usable")
                    .expect("kept");
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("commit")
            .expect("decided");
        assert!(mesh.device_grant("outer").is_some());
        assert!(mesh.device_grant("kept").is_some());
        assert!(mesh.device_grant("rolled").is_none());
        assert!(mesh.device_grant("released-child").is_none());
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_file_lock_flushed_by_a_savepoint_still_meets_the_interlock() {
        let (dir, store) = savepoint_store("savepoint-interlock");
        let head_before = store.head();
        let decided = store
            .run(|w| {
                w.internal(|tx| {
                    insert_active_dispatch(tx);
                    tx.savepoint(|tx| {
                        tx.put(held_lock());
                        Ok::<_, DaemonError>(())
                    })
                    .expect("savepoint usable")
                    .expect("kept");
                    Ok(())
                })
            })
            .await
            .expect("run")
            .expect("commit");
        let rejection = decided.expect_err("the active dispatch refuses the acquisition");
        assert_eq!(
            rejection.code(),
            Some(akort_proto::v1::IssueCode::OwnershipUncertain)
        );
        assert_eq!(store.head(), head_before);
        assert!(store.state.read().tables.file_locks.is_empty());
        let committed: i64 = store
            .read_sql(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM entities WHERE kind = 'file_locks'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .expect("count");
        assert_eq!(committed, 0, "the flushed lock rolled back with the tx");
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wave4_db() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open memory db");
        migrate(&mut conn).expect("migrate");
        conn
    }

    fn grant(id: &str, grantee: &str, thread: &str) -> ThreadReadGrant {
        ThreadReadGrant {
            grant_id: id.into(),
            grantor_principal: "owner".into(),
            grantee_kind: "agent".into(),
            grantee_id: grantee.into(),
            target_thread_id: thread.into(),
            target_mission_id: "mission-b".into(),
            created_at_ms: 1,
        }
    }

    #[test]
    fn thread_read_grant_is_active_until_revoked_and_then_regrantable() {
        let conn = wave4_db();
        let first = grant("g1", "agent-a", "thread-b");
        insert_thread_read_grant(&conn, &first).expect("grant");
        assert_eq!(
            active_thread_read_grant(&conn, "agent", "agent-a", "thread-b").expect("lookup"),
            Some(first.clone())
        );
        assert_eq!(
            active_thread_read_grant(&conn, "agent", "agent-a", "thread-c").expect("lookup"),
            None,
            "a grant covers exactly its target thread"
        );
        assert!(
            insert_thread_read_grant(&conn, &grant("g2", "agent-a", "thread-b")).is_err(),
            "one active grant per grantee and thread"
        );
        assert!(revoke_thread_read_grant(&conn, "g1", "owner", 2).expect("revoke"));
        assert!(!revoke_thread_read_grant(&conn, "g1", "owner", 3).expect("re-revoke"));
        assert_eq!(
            active_thread_read_grant(&conn, "agent", "agent-a", "thread-b").expect("lookup"),
            None
        );
        insert_thread_read_grant(&conn, &grant("g2", "agent-a", "thread-b")).expect("regrant");
        assert!(
            conn.execute(
                "UPDATE thread_read_grants SET revoked_at_ms = NULL, revoked_by = NULL WHERE grant_id = 'g1'",
                []
            )
            .is_err(),
            "a revoked grant never comes back"
        );
    }

    fn witness() -> LaneCompletionWitness {
        LaneCompletionWitness {
            plan_id: "plan-1".into(),
            node_id: "node-1".into(),
            attempt: 1,
            test_command: "cargo test -p akort-daemon".into(),
            test_ids: vec!["storage::tests::red".into()],
            red_at_sha: "a".repeat(40),
            red_exit_code: 101,
            red_output_digest: "d-red".into(),
            red_excerpt: "assertion failed".into(),
            green_at_sha: "b".repeat(40),
            green_exit_code: 0,
            green_output_digest: "d-green".into(),
            green_excerpt: "test result: ok".into(),
            head_sha: "c".repeat(40),
            diffstat: " 1 file changed, 2 insertions(+)".into(),
            tests_passed: 1,
            tests_failed: 0,
            recorded_at: 7,
        }
    }

    #[test]
    fn lane_completion_witness_round_trips_and_is_written_once() {
        let conn = wave4_db();
        let w = witness();
        record_lane_completion_witness(&conn, &w).expect("record");
        assert_eq!(
            read_lane_completion_witness(&conn, "plan-1", "node-1", 1).expect("read"),
            Some(w.clone())
        );
        assert_eq!(
            read_lane_completion_witness(&conn, "plan-1", "node-1", 2).expect("read"),
            None
        );
        assert!(
            record_lane_completion_witness(&conn, &w).is_err(),
            "one witness per attempt"
        );
        assert!(
            conn.execute(
                "UPDATE lane_completion_witnesses SET green_exit_code = 0",
                []
            )
            .is_err(),
            "a witness is immutable"
        );
        let refused = |w: LaneCompletionWitness| record_lane_completion_witness(&conn, &w).is_err();
        assert!(
            refused(LaneCompletionWitness {
                attempt: 2,
                red_excerpt: "x".repeat(4097),
                ..witness()
            }),
            "red excerpt is bounded to 4096 bytes"
        );
        assert!(
            refused(LaneCompletionWitness {
                attempt: 2,
                green_excerpt: "é".repeat(2049),
                ..witness()
            }),
            "the excerpt bound counts bytes, not characters"
        );
        assert!(
            refused(LaneCompletionWitness {
                attempt: 2,
                red_exit_code: 0,
                ..witness()
            }),
            "a red run that passed is not red"
        );
        assert!(
            refused(LaneCompletionWitness {
                attempt: 2,
                green_exit_code: 1,
                ..witness()
            }),
            "a green run that failed is not green"
        );
        let edge = LaneCompletionWitness {
            attempt: 2,
            red_excerpt: "x".repeat(4096),
            ..witness()
        };
        record_lane_completion_witness(&conn, &edge).expect("4096 bytes fits");
    }

    fn resume_store(name: &str) -> (std::path::PathBuf, Store) {
        let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let store = Store::open(
            OpenOptions {
                state_dir: &dir,
                environment_id: Some("env-resume"),
                clock: Arc::new(crate::clock::SystemClock),
                outbox_notify: Arc::new(Notify::new()),
                mesh: Default::default(),
            },
            |writer| {
                writer.conn.execute_batch(
                    "CREATE TRIGGER refuse_poison_intent BEFORE INSERT ON outbox WHEN NEW.target_id = 'agent-poison'
                     BEGIN SELECT RAISE(ABORT, 'poison'); END;",
                )?;
                Ok(())
            },
        )
        .expect("open store");
        (dir, store)
    }

    /// Puts a resume list in one host tx; `reject_after` rejects that tx after a successful put.
    async fn put_resume(
        store: &Store,
        update_id: &str,
        agents: &[&str],
        reject_after: bool,
    ) -> Result<(), DaemonError> {
        let update_id = update_id.to_owned();
        let agents: Vec<String> = agents.iter().map(|agent| (*agent).to_owned()).collect();
        let outcome = store
            .run(move |writer| {
                writer.internal(move |tx| {
                    let put = put_update_resume_list(tx, &update_id, &agents, 10);
                    if reject_after && put.is_ok() {
                        return Err(crate::error::invalid());
                    }
                    Ok(put)
                })
            })
            .await??;
        match outcome {
            Ok(put) => put,
            Err(rejection) => Err(DaemonError::Rejected(rejection)),
        }
    }

    /// `(update_activations, update_resume_list, resume intents)` row counts.
    async fn resume_counts(store: &Store) -> (i64, i64, i64) {
        store
            .read_sql(|conn| {
                let count = |sql: &str| conn.query_row(sql, [], |row| row.get::<_, i64>(0));
                Ok((
                    count("SELECT COUNT(*) FROM update_activations")?,
                    count("SELECT COUNT(*) FROM update_resume_list")?,
                    conn.query_row(
                        "SELECT COUNT(*) FROM outbox WHERE kind = ?1",
                        params![UPDATE_RESUME_OUTBOX_KIND],
                        |row| row.get(0),
                    )?,
                ))
            })
            .await
            .expect("counts")
    }

    #[tokio::test]
    async fn duplicate_resume_agents_list_once_with_one_intent_each() {
        let (dir, store) = resume_store("resume-dup");
        put_resume(&store, "upd-1", &["agent-2", "agent-1", "agent-2"], false)
            .await
            .expect("duplicates collapse");
        assert_eq!(resume_counts(&store).await, (1, 2, 2));
        put_resume(&store, "upd-1", &["agent-2", "agent-1"], false)
            .await
            .expect("a replayed put is a no-op");
        assert_eq!(resume_counts(&store).await, (1, 2, 2));
        assert!(
            put_resume(&store, "upd-1", &["agent-1", ""], false)
                .await
                .is_err(),
            "an empty agent id is refused"
        );
        let (agents, kinds_claimable) = store
            .read_sql(|conn| {
                let agents: Vec<String> = list_pending_update_resume_agents(conn, "upd-1")?
                    .into_iter()
                    .map(|entry| entry.agent_id)
                    .collect();
                let kinds: Vec<String> = conn
                    .prepare("SELECT DISTINCT kind FROM outbox")?
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok((
                    agents,
                    kinds
                        .iter()
                        .any(|k| crate::mission::is_agent_outbox_kind(k)),
                ))
            })
            .await
            .expect("pending");
        assert_eq!(agents, ["agent-2", "agent-1"], "listing order is kept");
        assert!(
            !kinds_claimable,
            "the predecessor's agent worker never claims a resume intent"
        );
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resume_list_and_intents_commit_or_roll_back_together() {
        let (dir, store) = resume_store("resume-atomic");
        put_resume(&store, "upd-1", &["agent-1"], true)
            .await
            .expect_err("the enclosing tx rejected");
        assert_eq!(
            resume_counts(&store).await,
            (0, 0, 0),
            "a rejected tx takes the list and its intents with it"
        );
        put_resume(&store, "upd-1", &["agent-1", "agent-poison"], false)
            .await
            .expect_err("an intent write fails");
        assert_eq!(
            resume_counts(&store).await,
            (0, 0, 0),
            "a failed intent leaves no list rows and no intents"
        );
        put_resume(&store, "upd-1", &["agent-1"], false)
            .await
            .expect("retry");
        assert_eq!(resume_counts(&store).await, (1, 1, 1));
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handoff_import_is_idempotent_and_honors_recorded_resumes() {
        let (dir, store) = resume_store("resume-import");
        let entries = vec![
            UpdateResumeEntry {
                resumed_at_ms: Some(30),
                ..UpdateResumeEntry::for_agent("agent-1")
            },
            UpdateResumeEntry {
                control_channel_uri: Some("unix:///run/host.sock".into()),
                session_bind_token: Some("bind".into()),
                ..UpdateResumeEntry::for_agent("agent-2")
            },
        ];
        for _ in 0..2 {
            let entries = entries.clone();
            let pending = store
                .run(move |writer| {
                    writer.internal(move |tx| {
                        Ok(import_update_resume_handoff(
                            tx,
                            "upd-1",
                            &entries,
                            Some(20),
                            25,
                        ))
                    })
                })
                .await
                .expect("run")
                .expect("writer")
                .expect("accepted")
                .expect("import");
            assert_eq!(pending, 1);
        }
        let (list, pending) = store
            .read_sql(|conn| {
                Ok((
                    get_update_resume_list(conn, "upd-1")?,
                    list_pending_update_resume_agents(conn, "upd-1")?,
                ))
            })
            .await
            .expect("read");
        assert_eq!(
            list,
            Some(UpdateResumeList {
                update_id: "upd-1".into(),
                activation_committed_at_ms: Some(20),
                agents: vec![("agent-1".into(), Some(30)), ("agent-2".into(), None)],
            })
        );
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].agent_id, "agent-2");
        assert_eq!(pending[0].session_bind_token.as_deref(), Some("bind"));
        assert_eq!(resume_counts(&store).await, (1, 2, 1));

        let uncommitted = vec![UpdateResumeEntry {
            resumed_at_ms: Some(5),
            ..UpdateResumeEntry::for_agent("agent-3")
        }];
        let refused = store
            .run(move |writer| {
                writer.internal(move |tx| {
                    Ok(import_update_resume_handoff(
                        tx,
                        "upd-2",
                        &uncommitted,
                        None,
                        5,
                    ))
                })
            })
            .await
            .expect("run")
            .expect("writer")
            .expect("accepted");
        assert!(refused.is_err(), "a resume before commit is refused");
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_forward_migrated_database_fails_closed() {
        let mut conn = wave4_db();
        conn.execute(
            "INSERT INTO schema_migrations (version, checksum, applied_at) VALUES (?1, 'x', 'now')",
            params![LATEST_SCHEMA_VERSION + 1],
        )
        .expect("record a future migration");
        let error = migrate(&mut conn).expect_err("newer schema");
        assert!(
            error
                .to_string()
                .contains("newer than this akortd supports"),
            "{error}"
        );
        let mut older = Connection::open_in_memory().expect("open");
        migrate_through(&mut older, 11).expect("an older target on a fresh db");
        migrate(&mut older).expect("then upgrade");
    }

    #[tokio::test]
    async fn snapshot_and_preflight_write_no_boot_rows() {
        let (dir, store) = resume_store("snapshot");
        put_resume(&store, "upd-1", &["agent-1"], false)
            .await
            .expect("put");
        store.shutdown();
        drop(store);
        let db = dir.join(DATABASE_FILE);
        let dest = dir.join("akortd.sqlite3.pre-update");
        let digest = checkpoint_and_snapshot_db(&db, &dest).expect("snapshot");
        assert_eq!(digest, sha256_file_hex(&dest).expect("hash"));
        assert_eq!(
            schema_version(&dest).expect("schema"),
            LATEST_SCHEMA_VERSION as u32
        );
        let copy = Connection::open(&dest).expect("open copy");
        assert_eq!(
            get_update_resume_list(&copy, "upd-1")
                .expect("get")
                .map(|l| l.agents.len()),
            Some(1)
        );

        let report = preflight_state_dir(&dir, Some("env-resume")).expect("preflight");
        assert_eq!(report.environment_id.as_deref(), Some("env-resume"));
        assert!(preflight_state_dir(&dir, Some("env-other")).is_err());

        let fresh = dir.join("fresh");
        let preflight = Store::open_preflight(&fresh, Some("env-new")).expect("preflight fresh");
        drop(preflight);
        let conn = Connection::open(fresh.join(DATABASE_FILE)).expect("open fresh");
        let environments: i64 = conn
            .query_row("SELECT COUNT(*) FROM environment", [], |row| row.get(0))
            .expect("count");
        assert_eq!(environments, 0, "preflight writes no environment row");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn update_resume_list_resumes_each_agent_once_after_activation() {
        let (dir, store) = resume_store("resume-once");
        put_resume(&store, "upd-1", &["agent-2", "agent-1"], false)
            .await
            .expect("put");
        store.shutdown();
        drop(store);
        let conn = Connection::open(dir.join(DATABASE_FILE)).expect("open");
        assert!(
            !mark_update_agent_resumed(&conn, "upd-1", "agent-1", 12).expect("early resume"),
            "nothing resumes before the activation commits"
        );
        assert!(commit_update_activation(&conn, "upd-1", 13).expect("commit"));
        assert!(!commit_update_activation(&conn, "upd-1", 14).expect("replay"));
        assert!(mark_update_agent_resumed(&conn, "upd-1", "agent-1", 15).expect("resume"));
        assert!(!mark_update_agent_resumed(&conn, "upd-1", "agent-1", 16).expect("replay"));
        assert_eq!(
            get_update_resume_list(&conn, "upd-1").expect("get"),
            Some(UpdateResumeList {
                update_id: "upd-1".into(),
                activation_committed_at_ms: Some(13),
                agents: vec![("agent-1".into(), Some(15)), ("agent-2".into(), None)],
            })
        );
        assert_eq!(get_update_resume_list(&conn, "upd-x").expect("get"), None);
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn approved_binding(conn: &Connection, id: &str) {
        approved_binding_at(conn, id, 2);
    }

    fn approved_binding_at(conn: &Connection, id: &str, policy_revision: i64) {
        conn.execute(
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state,
               requested_at_ms, requester_mission_id, requester_agent_id)
             VALUES (?1, 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, ?2,
                     'pending', 1, 'mission-1', 'agent-1')",
            params![id, policy_revision],
        )
        .expect("pending binding");
        conn.execute(
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
               decided_by = 'owner' WHERE approval_id = ?1",
            params![id],
        )
        .expect("approve");
    }

    const SPAWN: ResolvedSpawn<'static> = ResolvedSpawn {
        role: "implementer",
        route_spec: "implementer/primary",
        selected_model: "m",
        reasoning_effort: "high",
        account_id: "acct",
        account_generation: 1,
        policy_revision: 2,
        requester_mission_id: "mission-1",
        requester_agent_id: "agent-1",
    };

    fn policy_less_fixture() -> Connection {
        let conn = wave4_db();
        conn.execute_batch(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('acct', 'claude', 'org-1', 'cliproxy', 0, 'cliproxy', 'https://proxy.test',
                     'keychain:p', 1, 1);",
        )
        .expect("account");
        conn
    }

    fn approval_fixture() -> Connection {
        let conn = policy_less_fixture();
        conn.execute_batch(
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('implementer', 'm', 1, 20, 2, 1);",
        )
        .expect("policy");
        conn
    }

    #[test]
    fn an_approval_is_consumed_once_while_its_bindings_are_current() {
        let conn = approval_fixture();
        approved_binding(&conn, "ap1");
        assert!(consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("consume"));
        assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 4).expect("replay"));
        assert!(!consume_model_approval(&conn, "ap-none", &SPAWN, 4).expect("unknown"));
    }

    #[test]
    fn the_implicit_default_policy_is_consumable_at_revision_one() {
        let conn = policy_less_fixture();
        approved_binding_at(&conn, "ap1", 1);
        let spawn = ResolvedSpawn {
            policy_revision: 1,
            ..SPAWN
        };
        assert!(consume_model_approval(&conn, "ap1", &spawn, 3).expect("default policy consumes"));
        assert!(!consume_model_approval(&conn, "ap1", &spawn, 4).expect("replay"));
    }

    #[test]
    fn an_explicit_policy_row_stales_a_revision_one_default_approval() {
        let conn = policy_less_fixture();
        approved_binding_at(&conn, "ap1", 1);
        conn.execute_batch(
            "INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('implementer', 'm', 1, 20, 2, 1);",
        )
        .expect("explicit policy");
        let default = ResolvedSpawn {
            policy_revision: 1,
            ..SPAWN
        };
        assert!(
            !consume_model_approval(&conn, "ap1", &default, 3).expect("staled by explicit row")
        );
        let explicit = ResolvedSpawn {
            policy_revision: 2,
            ..SPAWN
        };
        assert!(
            !consume_model_approval(&conn, "ap1", &explicit, 3).expect("binding still holds rev 1")
        );
    }

    #[test]
    fn a_requester_mismatch_cannot_consume_another_requesters_approval() {
        let conn = approval_fixture();
        approved_binding(&conn, "ap1");
        for spawn in [
            ResolvedSpawn {
                requester_mission_id: "mission-2",
                ..SPAWN
            },
            ResolvedSpawn {
                requester_agent_id: "agent-2",
                ..SPAWN
            },
        ] {
            assert!(
                !consume_model_approval(&conn, "ap1", &spawn, 3).expect("requester mismatch"),
                "{spawn:?}"
            );
        }
        assert!(consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("matching requester"));
    }

    #[test]
    fn a_requesterless_legacy_binding_cannot_be_consumed() {
        let conn = approval_fixture();
        conn.execute_batch(
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state,
               requested_at_ms)
             VALUES ('legacy', 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, 2,
                     'pending', 1);
             UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
               decided_by = 'owner' WHERE approval_id = 'legacy';",
        )
        .expect("legacy approved binding");
        assert!(!consume_model_approval(&conn, "legacy", &SPAWN, 3).expect("requester mismatch"));
        let empty = ResolvedSpawn {
            requester_mission_id: "",
            requester_agent_id: "",
            ..SPAWN
        };
        assert!(!consume_model_approval(&conn, "legacy", &empty, 3).expect("requester-less"));
        let empty_agent = ResolvedSpawn {
            requester_agent_id: "",
            ..SPAWN
        };
        assert!(!consume_model_approval(&conn, "legacy", &empty_agent, 3).expect("empty agent"));
    }

    #[test]
    fn a_grant_is_verified_only_for_its_scope_requester_and_live_epochs() {
        let conn = approval_fixture();
        conn.execute_batch(
            "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
               selected_model, reasoning_effort, account_id, account_generation, policy_revision,
               granted_by, granted_at_ms)
             VALUES ('g-mission', 'mission', 'mission-1', 'implementer', 'implementer/primary',
                     'm', 'high', 'acct', 1, 2, 'owner', 1),
                    ('g-role', 'role', NULL, 'implementer', 'implementer/primary',
                     'm', 'high', 'acct', 1, 2, 'owner', 1);",
        )
        .expect("grants");
        assert!(
            verify_model_approval_grant(&conn, "g-mission", "mission", Some("mission-1"), &SPAWN)
                .expect("mission grant")
        );
        assert!(
            !verify_model_approval_grant(&conn, "g-mission", "mission", Some("mission-2"), &SPAWN)
                .expect("other mission")
        );
        assert!(
            !verify_model_approval_grant(&conn, "g-mission", "mission", None, &SPAWN)
                .expect("scope mismatch")
        );
        assert!(
            verify_model_approval_grant(&conn, "g-role", "role", None, &SPAWN).expect("role grant")
        );
        assert!(
            !verify_model_approval_grant(&conn, "g-role", "role", Some("mission-1"), &SPAWN)
                .expect("mission id on role grant is invalid")
        );
        conn.execute(
            "UPDATE account_sources SET secret_ref = 'keychain:p2', generation = 2
             WHERE account_id = 'acct'",
            [],
        )
        .expect("bump generation");
        assert!(
            !verify_model_approval_grant(&conn, "g-role", "role", None, &SPAWN)
                .expect("stale generation")
        );
    }

    #[test]
    fn an_approval_is_consumed_only_for_its_exact_tuple() {
        let conn = approval_fixture();
        approved_binding(&conn, "ap1");
        let mismatches = [
            ResolvedSpawn {
                role: "lead",
                ..SPAWN
            },
            ResolvedSpawn {
                route_spec: "implementer/fallback-1",
                ..SPAWN
            },
            ResolvedSpawn {
                selected_model: "m2",
                ..SPAWN
            },
            ResolvedSpawn {
                reasoning_effort: "xhigh",
                ..SPAWN
            },
            ResolvedSpawn {
                account_id: "acct-2",
                ..SPAWN
            },
            ResolvedSpawn {
                account_generation: 2,
                ..SPAWN
            },
            ResolvedSpawn {
                policy_revision: 3,
                ..SPAWN
            },
        ];
        for spawn in &mismatches {
            assert!(
                !consume_model_approval(&conn, "ap1", spawn, 3).expect("consume"),
                "{spawn:?} must not consume an approval for {SPAWN:?}"
            );
        }
        assert!(consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("exact tuple"));
    }

    #[test]
    fn an_account_endpoint_change_stales_its_approvals() {
        let conn = approval_fixture();
        approved_binding(&conn, "ap1");
        assert!(
            conn.execute(
                "UPDATE account_sources SET base_url = 'https://other.test' WHERE account_id = 'acct'",
                []
            )
            .is_err(),
            "an endpoint change without a generation bump is refused"
        );
        conn.execute(
            "UPDATE account_sources SET base_url = 'https://other.test', generation = 2
             WHERE account_id = 'acct'",
            [],
        )
        .expect("bumped change");
        assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("stale generation"));
        let current = ResolvedSpawn {
            account_generation: 2,
            ..SPAWN
        };
        assert!(
            !consume_model_approval(&conn, "ap1", &current, 3).expect("row still binds 1"),
            "a caller on the new generation cannot consume an approval for the old one"
        );
    }

    #[test]
    fn a_policy_change_stales_its_approvals() {
        let conn = approval_fixture();
        approved_binding(&conn, "ap1");
        assert!(
            conn.execute(
                "UPDATE model_approval_policies SET min_remaining_quota_pct = 5",
                []
            )
            .is_err(),
            "a policy change without a revision bump is refused"
        );
        conn.execute(
            "UPDATE model_approval_policies SET min_remaining_quota_pct = 5, policy_revision = 3",
            [],
        )
        .expect("bumped change");
        assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("stale revision"));
    }

    #[test]
    fn a_disabled_account_stales_its_approvals() {
        let conn = approval_fixture();
        approved_binding(&conn, "ap1");
        conn.execute("UPDATE account_sources SET enabled = 0", [])
            .expect("disable");
        assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("disabled account"));
    }

    #[test]
    fn recreating_a_policy_or_account_cannot_revive_an_old_epoch() {
        let conn = approval_fixture();
        approved_binding(&conn, "ap1");
        assert!(
            conn.execute("DELETE FROM model_approval_policies", [])
                .is_err(),
            "a policy cannot be deleted and recreated at revision 1"
        );
        assert!(
            conn.execute("DELETE FROM account_sources", []).is_err(),
            "an account cannot be deleted and recreated at generation 1"
        );
        conn.execute(
            "UPDATE model_approval_policies SET require_owner_approval = 0, policy_revision = 3",
            [],
        )
        .expect("relax by bump");
        assert!(
            conn.execute(
                "UPDATE model_approval_policies SET require_owner_approval = 1, policy_revision = 1",
                []
            )
            .is_err(),
            "a revision never returns to a value an old approval holds"
        );
        assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("stale"));
    }

    #[test]
    fn account_homes_must_be_absolute_for_this_platform() {
        assert!(validate_account_home("").is_err());
        assert!(validate_account_home("accounts/claude/a1").is_err());
        assert!(validate_account_home("/s/accounts/claude/a\0x").is_err());
        #[cfg(unix)]
        {
            assert!(validate_account_home("/s/accounts/claude/a1").is_ok());
            assert!(validate_account_home(r"C:\accounts\a1").is_err());
        }
        #[cfg(windows)]
        {
            assert!(validate_account_home(r"C:\Users\me\akort\accounts\a1").is_ok());
            assert!(validate_account_home(r"\\server\share\akort\a1").is_ok());
            assert!(validate_account_home(r"\accounts\a1").is_err());
        }
    }

    #[test]
    fn sql_accepts_windows_account_homes() {
        let conn = wave4_db();
        for (id, home) in [
            ("w1", r"C:\Users\me\akort\a1"),
            ("w2", r"\\server\share\a2"),
        ] {
            conn.execute(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
                 VALUES (?1, 'codex', ?1, 'local', 0, 'local_harness', ?2, 1, 1)",
                params![id, home],
            )
            .expect("platform-neutral home bounds");
        }
        assert!(
            conn.execute(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
                 VALUES ('w3', 'codex', 'w3', 'local', 0, 'local_harness', ?1, 1, 1)",
                params!["/a\0b"],
            )
            .is_err(),
            "a NUL byte in the home path is refused"
        );
    }

    /// A file database opened with the daemon's own pragmas, where `recursive_triggers` stays off.
    fn daemon_configured_db(name: &str) -> (PathBuf, Connection) {
        let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let mut conn = Connection::open(dir.join(DATABASE_FILE)).expect("open");
        configure(&conn).expect("configure");
        migrate(&mut conn).expect("migrate");
        let recursive: i64 = conn
            .query_row("PRAGMA recursive_triggers", [], |row| row.get(0))
            .expect("pragma");
        assert_eq!(
            recursive, 0,
            "the hazard under test needs recursive_triggers off"
        );
        (dir, conn)
    }

    fn refused_with(conn: &Connection, sql: &str, message: &str) {
        match conn.execute_batch(sql) {
            Err(rusqlite::Error::SqliteFailure(_, Some(got))) if got.contains(message) => {}
            other => panic!("{sql}\nexpected {message:?}, got {other:?}"),
        }
    }

    #[test]
    fn replace_cannot_restart_an_epoch_or_revive_a_used_approval() {
        let (dir, conn) = daemon_configured_db("replace-epochs");
        conn.execute_batch(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('acct', 'claude', 'org-1', 'cliproxy', 0, 'cliproxy', 'https://proxy.test',
                     'keychain:p', 1, 1);
             INSERT INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('implementer', 'm', 1, 20, 2, 1);",
        )
        .expect("account and policy");
        approved_binding(&conn, "ap1");
        conn.execute_batch(
            "UPDATE account_sources SET secret_ref = 'keychain:p2', generation = 2;
             UPDATE model_approval_policies SET min_remaining_quota_pct = 5, policy_revision = 3;",
        )
        .expect("bump both epochs");
        refused_with(
            &conn,
            "INSERT OR REPLACE INTO account_sources (account_id, provider, provider_account_id,
               source_kind, priority, refresh_owner, base_url, secret_ref, generation,
               created_at_ms, updated_at_ms)
             VALUES ('acct', 'claude', 'org-1', 'cliproxy', 0, 'cliproxy', 'https://proxy.test',
                     'keychain:p', 1, 1, 1)",
            "account_sources rows are never replaced",
        );
        refused_with(
            &conn,
            "INSERT OR REPLACE INTO account_sources (account_id, provider, provider_account_id,
               source_kind, priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('acct-alias', 'claude', 'org-1', 'cliproxy', 0, 'cliproxy', 'https://proxy.test',
                     'keychain:p', 1, 1)",
            "account_sources rows are never replaced",
        );
        refused_with(
            &conn,
            "REPLACE INTO model_approval_policies (role, model, require_owner_approval,
               min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('implementer', 'm', 1, 20, 2, 1)",
            "model_approval_policies rows are never replaced",
        );
        assert!(!consume_model_approval(&conn, "ap1", &SPAWN, 3).expect("stale"));
        let stale = SPAWN;
        assert!(
            !consume_model_approval(&conn, "ap1", &stale, 4).expect("still stale"),
            "the epochs stayed at 2, so the approval for 1 never comes back"
        );
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_or_replace_cannot_enable_a_second_refresh_owner() {
        let (dir, conn) = daemon_configured_db("replace-owner");
        conn.execute_batch(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('a1', 'claude', 'org-1', 'cliproxy', 0, 1, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1),
                    ('a2', 'claude', 'org-1', 'custom', 1, 0, 'none', 'https://g.test', 'vault:g', 1, 1);",
        )
        .expect("two sources");
        refused_with(
            &conn,
            "UPDATE OR REPLACE account_sources SET enabled = 1 WHERE account_id = 'a2'",
            "account_sources rows are never replaced",
        );
        let accounts: i64 = conn
            .query_row("SELECT COUNT(*) FROM account_sources", [], |row| row.get(0))
            .expect("count");
        assert_eq!(accounts, 2, "no account was deleted by the conflict");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_cannot_reset_any_wave4_terminal_row() {
        let (dir, conn) = daemon_configured_db("replace-terminal");
        conn.execute_batch(&format!(
            "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
               target_thread_id, target_mission_id, created_at_ms) VALUES ('g1', 'o', 'agent', 'a', 't', 'm', 1);
             UPDATE thread_read_grants SET revoked_at_ms = 2, revoked_by = 'o';
             INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
               VALUES ('ap1', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1);
             UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = 2, decided_by = 'o';
             INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u1', 1);
             INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', 'a', 1);
             UPDATE update_activations SET activation_committed = 1, activation_committed_at_ms = 2;
             UPDATE update_resume_list SET resumed_at_ms = 3;
             INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms)
               VALUES ('r1', 'a', 'claude', 'x', 'pending', 1);
             UPDATE rotation_attempts SET outcome = 'failed', finished_at_ms = 2;
             INSERT INTO import_sessions (import_id, actor, source_kind, source_path, state,
               created_at_ms, updated_at_ms) VALUES ('i1', 'o', 'repo', '/r', 'previewed', 1, 1);
             UPDATE import_sessions SET state = 'cancelled';
             INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
               VALUES ('p', 'n', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);
             UPDATE design_approvals SET gate_state = 'revise', approver = 'o', decided_at_ms = 2;
             INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
               frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
               VALUES ('b1', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1);
             UPDATE browser_tab_policies SET revoked_at_ms = 2;
             INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
               red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code,
               green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at)
               VALUES ('p', 'n', 1, 'c', '[]', '{sha}', 1, 'd', '', '{sha}', 0, 'd', '', '{sha}', '', 1, 0, 1);",
            sha = "a".repeat(40)
        ))
        .expect("terminal rows");
        let sha = "a".repeat(40);
        let replays = [
            ("thread_read_grants", "INSERT OR REPLACE INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id, target_mission_id, created_at_ms) VALUES ('g1', 'o', 'agent', 'a', 't', 'm', 1)".to_owned()),
            ("model_approval_bindings", "REPLACE INTO model_approval_bindings (approval_id, role, route_spec, selected_model, reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms) VALUES ('ap1', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1)".to_owned()),
            ("update_activations", "REPLACE INTO update_activations (update_id, listed_at_ms) VALUES ('u1', 1)".to_owned()),
            ("update_resume_list", "REPLACE INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', 'a', 1)".to_owned()),
            ("rotation_attempts", "REPLACE INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms) VALUES ('r1', 'a', 'claude', 'x', 'pending', 1)".to_owned()),
            ("import_sessions", "REPLACE INTO import_sessions (import_id, actor, source_kind, source_path, state, created_at_ms, updated_at_ms) VALUES ('i1', 'o', 'repo', '/r', 'previewed', 1, 1)".to_owned()),
            ("design_approvals", "REPLACE INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref, content_digest, gate_state, created_at_ms) VALUES ('p', 'n', 1, 'external_fig', 'figma://g', 'd2', 'pending', 1)".to_owned()),
            ("browser_tab_policies", "REPLACE INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms) VALUES ('b1', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1)".to_owned()),
            ("lane_completion_witnesses", format!("REPLACE INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids, red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code, green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at) VALUES ('p', 'n', 1, 'c2', '[]', '{sha}', 1, 'd', '', '{sha}', 0, 'd', '', '{sha}', '', 9, 0, 1)")),
        ];
        for (table, sql) in &replays {
            refused_with(&conn, sql, &format!("{table} rows are never replaced"));
        }
        refused_with(
            &conn,
            "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
               target_thread_id, target_mission_id, created_at_ms) VALUES ('g2', 'o', 'agent', 'a', 't', 'm', 1);
             INSERT OR REPLACE INTO thread_read_grants (grant_id, grantor_principal, grantee_kind,
               grantee_id, target_thread_id, target_mission_id, created_at_ms)
               VALUES ('g3', 'o', 'agent', 'a', 't', 'm', 2)",
            "thread_read_grants rows are never replaced",
        );
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn emitted_transcript_items_over_the_attachment_caps_never_commit_or_stream() {
        let (dir, store) = savepoint_store("emit-attachment-caps");
        let mut live = store.events.subscribe();
        let within = store
            .run(|w| {
                w.internal(|tx| {
                    tx.emit(Change::TranscriptItem(transcript_with_attachments(
                        "ok",
                        akort_proto::MAX_ATTACHMENTS_PER_ITEM,
                    )));
                    Ok(())
                })
            })
            .await
            .expect("run");
        assert!(within.is_ok(), "{within:?}");
        assert!(live.try_recv().is_ok(), "an admitted emit streams");
        let head_after_ok = store.head();
        let events_after_ok = savepoint_outcome(&store).await.1;

        let mut oversized = transcript_with_attachments("big", 1);
        oversized.attachments[0].name = "n".repeat(akort_proto::MAX_ATTACHMENT_METADATA_BYTES);
        for item in [
            transcript_with_attachments("many", akort_proto::MAX_ATTACHMENTS_PER_ITEM + 1),
            oversized,
        ] {
            let id = crate::state::ref_id(&item.r#ref);
            let refused = store
                .run(move |w| {
                    w.internal(move |tx| {
                        tx.put(agent("alongside"));
                        tx.emit(Change::TranscriptItem(item));
                        tx.put(agent("after"));
                        Ok(())
                    })
                })
                .await
                .expect("run");
            assert!(refused.is_err(), "{id} must abort the tx");
            assert_eq!(store.head(), head_after_ok, "{id} commits nothing");
            assert!(live.try_recv().is_err(), "{id} never reaches SyncEvents");
            let (ids, events, _) = savepoint_outcome(&store).await;
            assert!(
                ids.is_empty(),
                "{id} rolls back its sibling writes: {ids:?}"
            );
            assert_eq!(events, events_after_ok, "{id} adds nothing to event_log");
            let state = store.state.read();
            assert!(!state.tables.agents.contains_key("alongside"));
            assert!(!state.tables.agents.contains_key("after"));
        }
        store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn refused_any(conn: &Connection, sql: &str) {
        match conn.execute_batch(sql) {
            Err(rusqlite::Error::SqliteFailure(error, _))
                if error.code == rusqlite::ErrorCode::ConstraintViolation => {}
            other => panic!("{sql}\nexpected a constraint refusal, got {other:?}"),
        }
    }

    #[test]
    fn guardrail_events_admit_executed_model_mismatch_and_refuse_untyped_ids() {
        let conn = wave4_db();
        conn.execute(
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES ('e1', 'm', ?1, 't')",
            params![crate::error::GuardrailKind::ExecutedModelMismatch.as_str()],
        )
        .expect("executed_model_mismatch is a guardrail kind");
        refused_with(
            &conn,
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES (NULL, 'm', 'stale_sha_blocked', 't')",
            "NOT NULL constraint failed: guardrail_events.event_id",
        );
        refused_with(
            &conn,
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES ('e2', 'm', 'lead_direct_work', 't')",
            "guardrail_events_kind",
        );
        refused_any(
            &conn,
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES ('', 'm', 'stale_sha_blocked', 't')",
        );
        refused_any(
            &conn,
            "INSERT INTO guardrail_events (event_id, mission_id, kind, occurred_at)
             VALUES (X'6533', 'm', 'stale_sha_blocked', 't')",
        );
        let index: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
                   AND name = 'guardrail_events_mission_idx' AND tbl_name = 'guardrail_events'",
                [],
                |row| row.get(0),
            )
            .expect("index");
        assert_eq!(index, 1, "the mission index survives the rebuild");
    }

    #[test]
    fn guardrail_events_rebuild_keeps_every_row() {
        let mut conn = Connection::open_in_memory().expect("open");
        migrate_through(&mut conn, 12).expect("0012");
        conn.execute_batch(
            "INSERT INTO guardrail_events (event_id, mission_id, kind, plan_node_id, detail, occurred_at)
               VALUES ('e1', 'm', 'stale_sha_blocked', 'n', 'd', 't1'),
                      (NULL, 'm', 'file_lock_conflict_prevented', NULL, NULL, 't2');",
        )
        .expect("legacy rows");
        migrate(&mut conn).expect("0013");
        let rows: Vec<String> = conn
            .prepare(
                "SELECT event_id || '|' || kind || '|' || COALESCE(plan_node_id, '-') || '|'
                   || COALESCE(detail, '-') || '|' || occurred_at
                 FROM guardrail_events ORDER BY occurred_at",
            )
            .expect("prepare")
            .query_map([], |row| row.get(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], "e1|stale_sha_blocked|n|d|t1");
        assert!(
            rows[1].starts_with("legacy-")
                && rows[1].ends_with("|file_lock_conflict_prevented|-|-|t2"),
            "a legacy NULL id gets a durable one: {}",
            rows[1]
        );
    }

    #[test]
    fn guardrail_events_fallback_ids_never_collide_with_existing_ids() {
        let mut conn = Connection::open_in_memory().expect("open");
        migrate_through(&mut conn, 12).expect("0012");
        conn.execute_batch(
            "INSERT INTO guardrail_events (rowid, event_id, mission_id, kind, occurred_at)
               VALUES (1, NULL, 'm', 'stale_sha_blocked', 't1'),
                      (2, 'legacy-1', 'm', 'stale_sha_blocked', 't2'),
                      (3, X'6533', 'm', 'stale_sha_blocked', 't3');",
        )
        .expect("legacy rows");
        migrate(&mut conn).expect("0013");
        let rows: Vec<(String, String)> = conn
            .prepare("SELECT event_id, occurred_at FROM guardrail_events ORDER BY occurred_at")
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(rows.len(), 3, "every row survives: {rows:?}");
        assert_eq!(rows[1], ("legacy-1".to_owned(), "t2".to_owned()));
        let ids: std::collections::BTreeSet<&str> =
            rows.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids.len(), 3, "the ids are distinct: {rows:?}");
        assert!(rows.iter().all(|(id, _)| !id.is_empty()));
    }

    #[test]
    fn guardrail_events_fallback_ids_never_collide_for_negative_rowids() {
        let mut conn = Connection::open_in_memory().expect("open");
        migrate_through(&mut conn, 12).expect("0012");
        conn.execute_batch(
            "INSERT INTO guardrail_events (rowid, event_id, mission_id, kind, occurred_at)
               VALUES (-1, NULL, 'm', 'stale_sha_blocked', 't1'),
                      (2, 'legacy--1', 'm', 'stale_sha_blocked', 't2');",
        )
        .expect("legacy rows");
        migrate(&mut conn).expect("0013");
        let rows: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT event_id, typeof(event_id), occurred_at FROM guardrail_events ORDER BY occurred_at",
            )
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("rows");
        assert_eq!(rows.len(), 2, "every row survives: {rows:?}");
        assert_eq!(rows[1].0, "legacy--1");
        assert_ne!(rows[0].0, rows[1].0, "the ids are distinct: {rows:?}");
        assert!(
            rows.iter()
                .all(|(id, ty, _)| !id.is_empty() && ty == "text")
        );
    }

    #[test]
    fn a_predecessor_sentinel_rowid_never_blocks_inserts_or_gets_replaced() {
        let mut conn = Connection::open_in_memory().expect("open");
        migrate_through(&mut conn, 12).expect("0012");
        conn.execute_batch(
            "INSERT INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
               artifact_ref, content_digest, gate_state, created_at_ms)
               VALUES (-1, 'p', 'n', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);",
        )
        .expect("predecessor row at rowid -1");
        migrate(&mut conn).expect("0013");
        conn.execute_batch(
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
               VALUES ('p', 'n2', 1, 'external_fig', 'figma://g', 'd', 'pending', 2);",
        )
        .expect("an ordinary insert after a predecessor row at rowid -1");
        let fresh: i64 = conn
            .query_row(
                "SELECT rowid FROM design_approvals WHERE node_id = 'n2'",
                [],
                |row| row.get(0),
            )
            .expect("fresh row");
        assert_eq!(fresh, 0, "SQLite allocates max(rowid) + 1");
        refused_with(
            &conn,
            "INSERT OR REPLACE INTO design_approvals (rowid, plan_id, node_id, revision, artifact_kind,
               artifact_ref, content_digest, gate_state, created_at_ms)
               VALUES (-1, 'p', 'n3', 1, 'external_fig', 'figma://h', 'e', 'pending', 3)",
            "design_approvals rowid -1 is reserved",
        );
        let kept: (String, String, i64) = conn
            .query_row(
                "SELECT node_id, artifact_ref, created_at_ms FROM design_approvals WHERE rowid = -1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("the predecessor row survives");
        assert_eq!(kept, ("n".into(), "figma://f".into(), 1));
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM design_approvals", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(count, 2);
    }

    /// Each sentinel-guarded table with an insert whose `{k}` makes the row's keys unique.
    fn sentinel_guarded_rows() -> Vec<(&'static str, &'static str, String)> {
        let sha = "a".repeat(40);
        vec![
            ("thread_read_grants", "grant_id, grantor_principal, grantee_kind, grantee_id, target_thread_id, target_mission_id, created_at_ms", "'g{k}', 'o', 'agent', 'a{k}', 't', 'm', 1".into()),
            ("account_sources", "account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms", "'acct{k}', 'claude', 'org-{k}', 'custom', 0, 0, 'none', 'https://q.test', 'vault:q', 1, 1".into()),
            ("model_approval_policies", "role, model, require_owner_approval, min_remaining_quota_pct, policy_revision, updated_at_ms", "'r{k}', 'm', 1, 20, 1, 1".into()),
            ("model_approval_bindings", "approval_id, role, route_spec, selected_model, reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms", "'ap{k}', 'r{k}', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1".into()),
            ("update_activations", "update_id, listed_at_ms", "'u{k}', 1".into()),
            ("update_resume_list", "update_id, agent_id, listed_at_ms", "'uold', 'a{k}', 1".into()),
            ("rotation_attempts", "attempt_id, agent_id, provider, reason, outcome, started_at_ms", "'r{k}', 'a', 'claude', 'x', 'pending', 1".into()),
            ("import_sessions", "import_id, actor, source_kind, source_path, state, created_at_ms, updated_at_ms", "'i{k}', 'o', 'repo', '/r', 'previewed', 1, 1".into()),
            ("design_approvals", "plan_id, node_id, revision, artifact_kind, artifact_ref, content_digest, gate_state, created_at_ms", "'p', 'n{k}', 1, 'external_fig', 'figma://f', 'd', 'pending', 1".into()),
            ("browser_tab_policies", "binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms", "'b{k}', 'a', 'm', 'p', '{k}', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1".into()),
            ("lane_completion_witnesses", "plan_id, node_id, attempt, test_command, test_ids, red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code, green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at", format!("'p', 'n{{k}}', 1, 'c', '[]', '{sha}', 1, 'd', '', '{sha}', 0, 'd', '', '{sha}', '', 1, 0, 1")),
        ]
    }

    #[test]
    fn a_legacy_rowid_below_the_sentinel_never_blocks_omitted_rowid_inserts() {
        let tables = sentinel_guarded_rows();
        let guarded: i64 = {
            let mut conn = Connection::open_in_memory().expect("open");
            migrate(&mut conn).expect("migrate");
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' AND name LIKE '%\\_rowid\\_not\\_sentinel' ESCAPE '\\'",
                [],
                |row| row.get(0),
            )
            .expect("sentinel triggers")
        };
        assert_eq!(
            guarded,
            tables.len() as i64,
            "every sentinel-guarded table is covered"
        );
        for predecessor in [12, 13] {
            let mut conn = Connection::open_in_memory().expect("open");
            migrate_through(&mut conn, predecessor).expect("predecessor");
            for (table, columns, values) in &tables {
                conn.execute_batch(&format!(
                    "INSERT INTO {table} (rowid, {columns}) VALUES (-3, {}), (-2, {})",
                    values.replace("{k}", "old"),
                    values.replace("{k}", "top")
                ))
                .unwrap_or_else(|e| panic!("{predecessor}/{table}: legacy rows: {e}"));
                if predecessor == 13 {
                    refused_with(
                        &conn,
                        &format!(
                            "INSERT INTO {table} ({columns}) VALUES ({})",
                            values.replace("{k}", "pre")
                        ),
                        &format!("{table} rowid -1 is reserved"),
                    );
                }
            }
            migrate(&mut conn).expect("0014");
            for (table, columns, values) in &tables {
                let rowids: Vec<i64> = conn
                    .prepare(&format!("SELECT rowid FROM {table} ORDER BY rowid"))
                    .expect("prepare")
                    .query_map([], |row| row.get(0))
                    .expect("query")
                    .collect::<Result<_, _>>()
                    .expect("rowids");
                assert_eq!(
                    rowids,
                    vec![-3, 0],
                    "{predecessor}/{table}: only the top row lifts"
                );
                for k in ["n1", "n2"] {
                    conn.execute_batch(&format!(
                        "INSERT INTO {table} ({columns}) VALUES ({})",
                        values.replace("{k}", k)
                    ))
                    .unwrap_or_else(|e| {
                        panic!("{predecessor}/{table}: omitted-rowid insert {k}: {e}")
                    });
                }
                refused_with(
                    &conn,
                    &format!(
                        "INSERT OR REPLACE INTO {table} (rowid, {columns}) VALUES (-1, {})",
                        values.replace("{k}", "s1")
                    ),
                    &format!("{table} rowid -1 is reserved"),
                );
                refused_with(
                    &conn,
                    &format!(
                        "INSERT OR REPLACE INTO {table} (rowid, {columns}) VALUES (-2, {})",
                        values.replace("{k}", "s2")
                    ),
                    &format!("{table} rowids below -1 are reserved"),
                );
                refused_with(
                    &conn,
                    &format!("UPDATE OR REPLACE {table} SET rowid = 7 WHERE rowid = 0"),
                    &format!("{table} rowid is immutable"),
                );
                let rowids: Vec<i64> = conn
                    .prepare(&format!("SELECT rowid FROM {table} ORDER BY rowid"))
                    .expect("prepare")
                    .query_map([], |row| row.get(0))
                    .expect("query")
                    .collect::<Result<_, _>>()
                    .expect("rowids");
                assert_eq!(rowids, vec![-3, 0, 1, 2], "{predecessor}/{table}");
            }
        }
    }

    #[test]
    fn epochs_and_revisions_are_integers() {
        let conn = wave4_db();
        local_account(&conn, "l1");
        conn.execute_batch(
            "UPDATE account_sources SET home_dev = 10, home_ino = 20, home_chain_pins = '[[1,2],[10,20]]'
             WHERE account_id = 'l1'",
        )
        .expect("initial pin");
        for generation in ["1.5", "'2x'", "X'02'"] {
            refused_with(
                &conn,
                &format!(
                    "UPDATE account_sources SET generation = {generation}, home_ino = 99,
                       home_chain_pins = '[[1,2],[10,99]]' WHERE account_id = 'l1'"
                ),
                "account_sources generation must be an integer",
            );
            refused_with(
                &conn,
                &format!(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                       priority, refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
                     VALUES ('frac', 'codex', 'frac', 'local', 0, 'local_harness', '/s/f', {generation}, 1, 1)"
                ),
                "account_sources generation must be an integer",
            );
        }
        conn.execute_batch(
            "INSERT INTO model_approval_policies (role, model, require_owner_approval, policy_revision, updated_at_ms)
               VALUES ('r', 'm', 1, 1, 1);",
        )
        .expect("policy");
        refused_with(
            &conn,
            "INSERT INTO model_approval_policies (role, model, require_owner_approval, policy_revision, updated_at_ms)
               VALUES ('r2', 'm', 1, 1.5, 1)",
            "model_approval_policies policy_revision must be an integer",
        );
        refused_with(
            &conn,
            "UPDATE model_approval_policies SET policy_revision = 1.5, require_owner_approval = 0
             WHERE role = 'r'",
            "model_approval_policies policy_revision must be an integer",
        );
        for (generation, revision) in [("1.5", "1"), ("1", "1.5"), ("'1x'", "1")] {
            refused_with(
                &conn,
                &format!(
                    "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
                       reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
                     VALUES ('ap', 'r', 's', 'm', 'high', 'l1', {generation}, {revision}, 'pending', 1)"
                ),
                "model_approval_bindings epochs are integers",
            );
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO model_approval_grants (grant_id, scope, role, route_spec, selected_model,
                       reasoning_effort, account_id, account_generation, policy_revision, granted_by,
                       granted_at_ms)
                     VALUES ('g', 'role', 'r', 's', 'm', 'high', 'l1', {generation}, {revision}, 'owner', 1)"
                ),
            );
        }
        conn.execute_batch(
            "INSERT INTO model_approval_grants (grant_id, scope, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, granted_by, granted_at_ms)
             VALUES ('g', 'role', 'r', 's', 'm', 'high', 'l1', 1, 1, 'owner', 1);",
        )
        .expect("an integer grant");
    }

    #[test]
    fn legacy_leading_zero_ports_normalize_with_a_generation_bump() {
        let mut conn = Connection::open_in_memory().expect("open");
        migrate_through(&mut conn, 12).expect("0012");
        conn.execute_batch(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('cp', 'claude', 'cp', 'cliproxy', 0, 0, 'cliproxy', 'https://proxy.test:0443/v1', 'keychain:p', 1, 1),
                    ('v6', 'claude', 'v6', 'custom', 0, 0, 'none', 'https://[::1]:08443', 'vault:g', 1, 1),
                    ('v6p', 'claude', 'v6p', 'custom', 0, 0, 'none', 'http://[::1]:00080/a/b', 'vault:g', 1, 1),
                    ('bare', 'claude', 'bare', 'custom', 0, 0, 'none', 'http://bare.test:080', 'vault:g', 1, 1),
                    ('ok', 'claude', 'ok', 'custom', 0, 0, 'none', 'https://ok.test:443/v1', 'vault:g', 1, 1),
                    ('zero', 'claude', 'zero', 'custom', 0, 0, 'none', 'https://zero.test:0000/v1', 'vault:g', 1, 1),
                    ('big', 'claude', 'big', 'custom', 0, 0, 'none', 'https://big.test:065536', 'vault:g', 1, 1),
                    ('dot', 'claude', 'dot', 'custom', 0, 0, 'none', 'https://proxy.test.:0443/v1', 'vault:g', 1, 1);",
        )
        .expect("legacy accounts");
        migrate(&mut conn).expect("0013");
        let row = |id: &str| -> (String, i64) {
            conn.query_row(
                "SELECT base_url, generation FROM account_sources WHERE account_id = ?1",
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("row")
        };
        assert_eq!(row("cp"), ("https://proxy.test:443/v1".into(), 2));
        assert_eq!(row("v6"), ("https://[::1]:8443".into(), 2));
        assert_eq!(row("v6p"), ("http://[::1]:80/a/b".into(), 2));
        assert_eq!(row("bare"), ("http://bare.test:80".into(), 2));
        assert_eq!(row("ok"), ("https://ok.test:443/v1".into(), 1));
        assert_eq!(row("zero"), ("https://zero.test:0000/v1".into(), 1));
        assert_eq!(row("big"), ("https://big.test:065536".into(), 1));
        assert_eq!(row("dot"), ("https://proxy.test.:443/v1".into(), 2));
        conn.execute_batch(
            "UPDATE account_sources SET base_url = base_url, generation = 3 WHERE account_id = 'dot'",
        )
        .expect("the normalized absolute host revalidates");
        let (base_url, generation) = row("cp");
        akort_proto::validate_account_source(&v1::AccountSource {
            kind: Some(v1::AccountSourceKind::Cliproxy as i32),
            harness_key: "claude".into(),
            upstream_identity: "cp".into(),
            base_url: Some(base_url),
            secret_ref: Some("keychain:p".into()),
            refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
            generation: generation as u64,
            ..Default::default()
        })
        .expect("the normalized source validates");
        conn.execute_batch(
            "UPDATE account_sources SET enabled = 1 WHERE account_id IN ('cp', 'v6')",
        )
        .expect("the normalized accounts re-enable");
    }

    #[test]
    fn wave4_rowids_are_never_replaced_or_rewritten() {
        let conn = wave4_db();
        conn.execute_batch(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
               VALUES ('acct', 'claude', 'org-1', 'cliproxy', 0, 0, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1);
             INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
               VALUES ('p', 'n', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);
             INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
               frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
               VALUES ('b1', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1);
             INSERT INTO rotation_attempts (attempt_id, agent_id, provider, reason, outcome, started_at_ms)
               VALUES ('r1', 'a', 'claude', 'x', 'pending', 1);
             INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
               VALUES ('ap1', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1);",
        )
        .expect("rows");
        let tables = [
            (
                "account_sources",
                "(rowid, account_id, provider, provider_account_id, source_kind, priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms) VALUES ({rowid}, 'acct2', 'claude', 'org-2', 'custom', 0, 0, 'none', 'https://q.test', 'vault:q', 1, 1)",
            ),
            (
                "design_approvals",
                "(rowid, plan_id, node_id, revision, artifact_kind, artifact_ref, content_digest, gate_state, created_at_ms) VALUES ({rowid}, 'p', 'n2', 1, 'external_fig', 'figma://g', 'd', 'pending', 1)",
            ),
            (
                "browser_tab_policies",
                "(rowid, binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms) VALUES ({rowid}, 'b2', 'a', 'm', 'p', '2', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1)",
            ),
            (
                "rotation_attempts",
                "(rowid, attempt_id, agent_id, provider, reason, outcome, started_at_ms) VALUES ({rowid}, 'r2', 'a', 'claude', 'x', 'pending', 1)",
            ),
            (
                "model_approval_bindings",
                "(rowid, approval_id, role, route_spec, selected_model, reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms) VALUES ({rowid}, 'ap2', 'r2', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1)",
            ),
        ];
        for (table, values) in tables {
            refused_with(
                &conn,
                &format!(
                    "INSERT OR REPLACE INTO {table} {}",
                    values.replace("{rowid}", "1")
                ),
                &format!("{table} rows are never replaced"),
            );
            for statement in ["INSERT", "INSERT OR REPLACE"] {
                refused_with(
                    &conn,
                    &format!(
                        "{statement} INTO {table} {}",
                        values.replace("{rowid}", "-1")
                    ),
                    &format!("{table} rowid -1 is reserved"),
                );
            }
            refused_with(
                &conn,
                &format!("UPDATE OR REPLACE {table} SET rowid = 7"),
                &format!("{table} rowid is immutable"),
            );
            conn.execute_batch(&format!(
                "INSERT INTO {table} {}",
                values.replace("{rowid}", "0")
            ))
            .unwrap_or_else(|e| panic!("{table}: a fresh rowid 0 inserts: {e}"));
            refused_with(
                &conn,
                &format!(
                    "INSERT OR REPLACE INTO {table} {}",
                    values.replace("{rowid}", "0")
                ),
                &format!("{table} rows are never replaced"),
            );
            refused_with(
                &conn,
                &format!("UPDATE OR REPLACE {table} SET rowid = 1 WHERE rowid = 0"),
                &format!("{table} rowid is immutable"),
            );
            let count: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("count");
            assert_eq!(count, 2, "{table} lost no row");
        }
    }

    fn request_binding(
        conn: &Connection,
        id: &str,
        mission: &str,
        agent: &str,
        scope: &str,
    ) -> rusqlite::Result<usize> {
        conn.execute(
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state,
               requested_at_ms, requester_mission_id, requester_agent_id, scope)
             VALUES (?1, 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, 1,
                     'pending', 1, ?2, ?3, ?4)",
            params![id, mission, agent, scope],
        )
    }

    #[test]
    fn once_bindings_are_scoped_to_their_requester() {
        let (dir, conn) = daemon_configured_db("once-requester");
        request_binding(&conn, "b1", "m1", "a1", "once").expect("first requester");
        request_binding(&conn, "b2", "m2", "a2", "once")
            .expect("a second requester holds its own live binding");
        assert!(
            request_binding(&conn, "b3", "m1", "a1", "once").is_err(),
            "same requester collides"
        );
        refused_with(
            &conn,
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state,
               requested_at_ms, requester_mission_id, requester_agent_id)
             VALUES ('b1', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'm9', 'a9')",
            "model_approval_bindings rows are never replaced",
        );
        refused_with(
            &conn,
            "INSERT OR REPLACE INTO model_approval_bindings (approval_id, role, route_spec,
               selected_model, reasoning_effort, account_id, account_generation, policy_revision,
               state, requested_at_ms, requester_mission_id, requester_agent_id)
             VALUES ('b9', 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, 1,
                     'pending', 1, 'm1', 'a1')",
            "model_approval_bindings rows are never replaced",
        );
        conn.execute(
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state,
               requested_at_ms)
             VALUES ('legacy', 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, 1,
                     'pending', 1)",
            [],
        )
        .expect("legacy requester-less binding");
        let defaults: (String, String, String) = conn
            .query_row(
                "SELECT requester_mission_id, requester_agent_id, scope FROM model_approval_bindings WHERE approval_id = 'legacy'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("defaults");
        assert_eq!(defaults, (String::new(), String::new(), "once".into()));
        conn.execute(
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
               decided_by = 'owner', scope = 'mission' WHERE approval_id = 'b1'",
            [],
        )
        .expect("approval widens scope to the mission");
        request_binding(&conn, "b4", "m1", "a1", "once")
            .expect("a widened binding no longer holds the once key");

        for scope in ["mission", "role"] {
            refused_with(
                &conn,
                &format!(
                    "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
                       reasoning_effort, account_id, account_generation, policy_revision, state,
                       requested_at_ms, requester_mission_id, requester_agent_id, scope)
                     VALUES ('w-{scope}', 'implementer', 'implementer/primary', 'm', 'high', 'acct', 1, 1,
                             'pending', 1, 'm7', 'a7', '{scope}')"
                ),
                "an approval binding starts with once scope",
            );
        }
        refused_with(
            &conn,
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state,
               requested_at_ms, scope)
             VALUES ('w-forever', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, 'forever')",
            "model_approval_bindings_scope",
        );
        // Reaches the update guard through a pending non-once row, which only a pre-F400 schema could hold.
        conn.execute_batch("DROP TRIGGER model_approval_bindings_insert_once")
            .expect("seed the legacy shape");
        request_binding(&conn, "x1", "m6", "a6", "mission").expect("a mission-scope request");
        request_binding(&conn, "x2", "m6", "a6", "once")
            .expect("a once request by the same requester");
        refused_with(
            &conn,
            "UPDATE OR REPLACE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
               decided_by = 'owner', scope = 'once' WHERE approval_id = 'x1'",
            "model_approval_bindings rows are never replaced",
        );
        let x2: String = conn
            .query_row(
                "SELECT state FROM model_approval_bindings WHERE approval_id = 'x2'",
                [],
                |row| row.get(0),
            )
            .expect("x2 survives");
        assert_eq!(x2, "pending");
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binding_scope_widens_only_on_approval_and_terminal_bindings_are_frozen() {
        let conn = wave4_db();
        request_binding(&conn, "p1", "m1", "a1", "once").expect("pending");
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET scope = 'role' WHERE approval_id = 'p1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET requester_agent_id = 'a2' WHERE approval_id = 'p1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET scope = 'galaxy', state = 'approved', decided_at_ms = 2, decided_by = 'o' WHERE approval_id = 'p1'",
        );
        conn.execute(
            "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = 2,
               decided_by = 'owner', scope = 'role' WHERE approval_id = 'p1'",
            [],
        )
        .expect("approve as a role grant");
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET scope = 'once' WHERE approval_id = 'p1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET decided_by = 'mallory' WHERE approval_id = 'p1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET decided_at_ms = 9 WHERE approval_id = 'p1'",
        );
        conn.execute(
            "UPDATE model_approval_bindings SET state = 'used', used_at_ms = 3 WHERE approval_id = 'p1'",
            [],
        )
        .expect("use it");
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET used_at_ms = 4 WHERE approval_id = 'p1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET scope = 'mission' WHERE approval_id = 'p1'",
        );

        request_binding(&conn, "d1", "m2", "a2", "once").expect("pending");
        conn.execute(
            "UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = 2, decided_by = 'owner' WHERE approval_id = 'd1'",
            [],
        )
        .expect("deny");
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET decided_by = 'other' WHERE approval_id = 'd1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_bindings SET decided_at_ms = 5 WHERE approval_id = 'd1'",
        );
        for id in ["p1", "d1"] {
            refused_with(
                &conn,
                &format!("DELETE FROM model_approval_bindings WHERE approval_id = '{id}'"),
                "model_approval_bindings rows are never deleted",
            );
        }
    }

    fn grant_sql(id: &str, scope: &str, mission: &str) -> String {
        format!(
            "INSERT INTO model_approval_grants (grant_id, scope, mission_id, role, route_spec,
               selected_model, reasoning_effort, account_id, account_generation, policy_revision,
               granted_by, granted_at_ms)
             VALUES ('{id}', '{scope}', {mission}, 'implementer', 'implementer/primary', 'm', 'high',
                     'acct', 1, 1, 'owner', 1)"
        )
    }

    #[test]
    fn model_approval_grants_bind_scope_and_revoke_once() {
        let (dir, conn) = daemon_configured_db("approval-grants");
        conn.execute_batch(&grant_sql("g1", "mission", "'m1'"))
            .expect("mission grant");
        conn.execute_batch(&grant_sql("g2", "mission", "'m2'"))
            .expect("another mission");
        conn.execute_batch(&grant_sql("g3", "role", "NULL"))
            .expect("role grant");
        refused_any(&conn, &grant_sql("g4", "mission", "NULL"));
        refused_any(&conn, &grant_sql("g4", "role", "'m1'"));
        refused_any(&conn, &grant_sql("g4", "mission", "''"));
        refused_any(&conn, &grant_sql("g4", "galaxy", "NULL"));
        refused_with(
            &conn,
            &grant_sql("", "role", "NULL").replace("'m', 'high'", "'m-empty-id', 'high'"),
            "model_approval_grants_text",
        );
        refused_with(
            &conn,
            &grant_sql("g4", "role", "NULL")
                .replace("'owner'", "''")
                .replace("'m', 'high'", "'m-empty-grantor', 'high'"),
            "model_approval_grants_text",
        );
        assert!(
            conn.prepare("SELECT rowid FROM model_approval_grants")
                .is_err(),
            "model_approval_grants has no implicit rowid to replace"
        );
        refused_with(
            &conn,
            &grant_sql("g4", "mission", "'m1'"),
            "model_approval_grants rows are never replaced",
        );
        refused_with(
            &conn,
            &grant_sql("g4", "role", "NULL"),
            "model_approval_grants rows are never replaced",
        );
        refused_with(
            &conn,
            &grant_sql("g1", "mission", "'m9'").replace("INSERT", "INSERT OR REPLACE"),
            "model_approval_grants rows are never replaced",
        );
        refused_any(
            &conn,
            &grant_sql("g5", "mission", "'m5'")
                .replace(
                    "granted_at_ms)",
                    "granted_at_ms, revoked_at_ms, revoked_by)",
                )
                .replace("'owner', 1)", "'owner', 1, 2, 'owner')"),
        );
        refused_any(
            &conn,
            "UPDATE model_approval_grants SET revoked_at_ms = 2 WHERE grant_id = 'g1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_grants SET revoked_by = '', revoked_at_ms = 2 WHERE grant_id = 'g1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_grants SET account_generation = 2 WHERE grant_id = 'g1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_grants SET mission_id = 'm7' WHERE grant_id = 'g1'",
        );
        conn.execute_batch("UPDATE model_approval_grants SET revoked_at_ms = 2, revoked_by = 'owner' WHERE grant_id = 'g1'")
            .expect("revoke");
        refused_any(
            &conn,
            "UPDATE model_approval_grants SET revoked_at_ms = NULL, revoked_by = NULL WHERE grant_id = 'g1'",
        );
        refused_any(
            &conn,
            "UPDATE model_approval_grants SET revoked_at_ms = 3 WHERE grant_id = 'g1'",
        );
        conn.execute_batch(&grant_sql("g6", "mission", "'m1'"))
            .expect("re-grant after revocation");
        for id in ["g1", "g3"] {
            refused_with(
                &conn,
                &format!("DELETE FROM model_approval_grants WHERE grant_id = '{id}'"),
                "model_approval_grants rows are never deleted",
            );
        }
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn local_account(conn: &Connection, id: &str) {
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES (?1, 'codex', ?1, 'local', 0, 'local_harness', '/s/a', 1, 1)",
            params![id],
        )
        .expect("local account");
    }

    #[test]
    fn local_account_homes_pin_once_and_repin_only_with_a_generation_bump() {
        let conn = wave4_db();
        local_account(&conn, "l1");
        conn.execute_batch(
            "UPDATE account_sources SET home_dev = 10, home_ino = 20, home_chain_pins = '[[1,2],[10,20]]'
             WHERE account_id = 'l1'",
        )
        .expect("initial pin needs no bump");
        refused_with(
            &conn,
            "UPDATE account_sources SET home_ino = 21 WHERE account_id = 'l1'",
            "an account binding change must bump its generation",
        );
        refused_with(
            &conn,
            "UPDATE account_sources SET home_chain_pins = '[[3,4],[10,20]]' WHERE account_id = 'l1'",
            "an account binding change must bump its generation",
        );
        refused_with(
            &conn,
            "UPDATE account_sources SET home_ino = 21, generation = 2 WHERE account_id = 'l1'",
            "a home pin is a complete",
        );
        conn.execute_batch(
            "UPDATE account_sources SET home_ino = 21, home_chain_pins = '[[1,2],[10,21]]',
               generation = 2 WHERE account_id = 'l1'",
        )
        .expect("a re-pin with a bump");
        refused_any(
            &conn,
            "UPDATE account_sources SET home_dev = NULL, home_ino = NULL, generation = 3 WHERE account_id = 'l1'",
        );
        refused_any(
            &conn,
            "UPDATE account_sources SET home_chain_pins = NULL, generation = 3 WHERE account_id = 'l1'",
        );
        refused_any(
            &conn,
            "UPDATE account_sources SET home_dev = 11, home_ino = NULL, generation = 3 WHERE account_id = 'l1'",
        );
        refused_any(
            &conn,
            "UPDATE account_sources SET home_dev = 'x', generation = 3 WHERE account_id = 'l1'",
        );
        refused_any(
            &conn,
            "UPDATE account_sources SET home_chain_pins = '{}', generation = 3 WHERE account_id = 'l1'",
        );
        refused_any(
            &conn,
            "UPDATE account_sources SET home_chain_pins = CAST('[]' AS BLOB), generation = 3 WHERE account_id = 'l1'",
        );

        local_account(&conn, "l2");
        refused_any(
            &conn,
            "UPDATE account_sources SET home_dev = 1 WHERE account_id = 'l2'",
        );
        refused_any(
            &conn,
            "UPDATE account_sources SET home_ino = 1 WHERE account_id = 'l2'",
        );
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, refresh_owner, home_path, home_dev, home_ino, home_chain_pins,
               created_at_ms, updated_at_ms)
             VALUES ('l3', 'codex', 'l3', 'local', 0, 'local_harness', '/s/b', 1, 2, '[[1,2]]', 1, 1)",
            [],
        )
        .expect("a local account inserted pinned");
        for (i, (dev, ino, pins, reason)) in [
            ("10", "20", "NULL"),
            ("NULL", "NULL", "'[[1,2],[10,20]]'"),
            ("10", "NULL", "'[[10,20]]'"),
            ("10", "20", "'[]'"),
            ("10", "20", "'[[1,\"2\"],[10,20]]'"),
            ("10", "20", "'[[1,2,3],[10,20]]'"),
            ("10", "20", "'[1,[10,20]]'"),
            ("10", "20", "'[[1],[10,20]]'"),
            ("10", "20", "'[[1.5,2],[10,20]]'"),
            ("10", "20", "'[[1,2],[99,99]]'"),
            ("10", "20", "'[[10,20],[1,2]]'"),
            ("'x'", "20", "'[[10,20]]'"),
        ]
        .into_iter()
        .map(|(dev, ino, pins)| (dev, ino, pins, "a home pin is a complete"))
        .chain(
            ["CAST('[[10,20]]' AS BLOB)", "'nope'", "'{\"a\":[10,20]}'"]
                .map(|pins| ("10", "20", pins, "account_sources_home_chain_pins")),
        )
        .enumerate()
        {
            let insert = format!(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, refresh_owner, home_path, home_dev, home_ino, home_chain_pins,
                   created_at_ms, updated_at_ms)
                 VALUES ('bad-pin-{i}', 'codex', 'bad-pin-{i}', 'local', 0, 'local_harness', '/s/x',
                         {dev}, {ino}, {pins}, 1, 1)"
            );
            refused_with(&conn, &insert, reason);
            local_account(&conn, &format!("unpinned-{i}"));
            refused_with(
                &conn,
                &format!(
                    "UPDATE account_sources SET home_dev = {dev}, home_ino = {ino}, home_chain_pins = {pins}
                     WHERE account_id = 'unpinned-{i}'"
                ),
                reason,
            );
        }
        refused_any(
            &conn,
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, refresh_owner, home_path, home_dev, created_at_ms, updated_at_ms)
             VALUES ('l4', 'codex', 'l4', 'local', 0, 'local_harness', '/s/c', 1, 1, 1)",
        );
        for pins in [
            "home_dev, home_ino) VALUES ('c1', 'claude', 'c1', 'cliproxy', 0, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1, 1, 2)",
            "home_chain_pins) VALUES ('c1', 'claude', 'c1', 'cliproxy', 0, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1, '[]')",
            "home_dev, home_ino, home_chain_pins) VALUES ('c1', 'claude', 'c1', 'cliproxy', 0, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1, 1, 2, '[[1,2]]')",
        ] {
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                       priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms, {pins}"
                ),
            );
        }
    }

    #[test]
    fn account_base_urls_carry_a_plain_authority() {
        let conn = wave4_db();
        let insert = |id: &str, url: &str| {
            conn.execute(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
                 VALUES (?1, 'claude', ?1, 'custom', 0, 0, 'none', ?2, 'vault:g', 1, 1)",
                params![id, url],
            )
        };
        for (i, url) in [
            "https://proxy.test",
            "http://127.0.0.1:8000/v1",
            "https://[::1]:8443/v1",
            "https://[::1]",
            "https://h/some/path",
            "https://gw.test:65535/v1",
            "https://gw-1.test:1",
            "https://[2001:db8::1]",
            "https://[::]:80",
            "https://[1::]",
            "https://[::1:2:3:4:5:6:7]",
            "https://[1:2:3:4:5:6:7::]",
            "https://[1:2:3:4:5:6::7]",
            "https://[1:2:3:4:5:6:7:8]",
            "https://[fe80::abcd]",
            &format!("https://{}.test", "a".repeat(63)),
            "https://example.test./v1",
            "https://proxy.test.:443/v1",
        ]
        .iter()
        .enumerate()
        {
            insert(&format!("ok{i}"), url).unwrap_or_else(|e| panic!("{url}: {e}"));
        }
        for (i, url) in [
            "https://host:sk-ant-api03-secret",
            "https://host:",
            "https://host:0",
            "https://host:080",
            "https://host:65536",
            "https://host:123456",
            "https:///v1",
            "https://:443",
            "https://[::1",
            "https://[::1]x",
            "https://[::1]:",
            "https://[]:80",
            "https://[zz::1]",
            "https://a b.test",
            "https://a.test/\tx",
            "https://a.test/\u{85}x",
            "https://h_x.test",
            "https://h\u{e9}.test",
            "https://[:::]",
            "https://[:]",
            "https://[1::2::3]",
            "https://[1:2]",
            "https://[1:2:3:4:5:6:7::8]",
            "https://[::1:2:3:4:5:6:7:8]",
            "https://[1:2:3:4:5:6:7:8:9]",
            "https://[:1:2:3:4:5:6:7]",
            "https://[1:2:3:4:5:6:7:]",
            "https://[12345::1]",
            "https://example..test",
            "https://.example.test",
            "https://./v1",
            "https://.:443/v1",
            "https://example.test../v1",
            "https://.example.test./v1",
            "https://-bad.test",
            "https://bad-.test",
            "https://a.-b.test",
            &format!("https://{}.test", "a".repeat(64)),
            &format!("https://{}ab", "a.".repeat(126)),
        ]
        .iter()
        .enumerate()
        {
            match insert(&format!("bad{i}"), url) {
                Err(rusqlite::Error::SqliteFailure(_, Some(message)))
                    if message.contains("account_sources_base_url") => {}
                other => panic!("{url:?} must be refused, got {other:?}"),
            }
        }
        refused_any(
            &conn,
            "UPDATE account_sources SET base_url = 'https://host:sk-raw', generation = 2 WHERE account_id = 'ok0'",
        );
        conn.execute_batch(
            "UPDATE account_sources SET base_url = 'https://other.test:8443', generation = 2 WHERE account_id = 'ok0'",
        )
        .expect("a plain authority change with a bump");
    }

    #[test]
    fn wave4_history_is_never_deleted_or_rewritten() {
        let conn = wave4_db();
        conn.execute_batch(
            "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
               content_digest, gate_state, created_at_ms)
               VALUES ('p', 'n', 1, 'external_fig', 'figma://f', 'd', 'pending', 1);
             INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
               frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
               VALUES ('b1', 'a', 'm', 'p', '1', '0', 'd', 'https://a.test', 'akort_tab_group', 'pending', 1);
             INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id, reason, outcome, started_at_ms)
               VALUES ('r1', 'a', 'claude', 'x', 'cooldown', 'pending', 1);",
        )
        .expect("rows");
        refused_any(
            &conn,
            "UPDATE design_approvals SET gate_state = 'waived', approver = 'o', decided_at_ms = 2,
               waiver_reason = 'skip' WHERE node_id = 'n'",
        );
        refused_any(&conn, "DELETE FROM design_approvals");
        refused_any(
            &conn,
            "UPDATE design_approvals SET gate_state = 'approved', approver = '', decided_at_ms = 2 WHERE node_id = 'n'",
        );
        for (plan, node, approver) in [
            ("''", "'n2'", "NULL"),
            ("'p'", "''", "NULL"),
            ("'p'", "X'6e33'", "NULL"),
        ] {
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO design_approvals (plan_id, node_id, revision, artifact_kind, artifact_ref,
                       content_digest, gate_state, approver, created_at_ms)
                     VALUES ({plan}, {node}, 1, 'external_fig', 'figma://f', 'd', 'pending', {approver}, 1)"
                ),
            );
        }
        refused_any(
            &conn,
            "INSERT INTO design_approvals (plan_id, node_id, revision, gate_state, approver,
               decided_at_ms, waiver_reason, created_at_ms)
             VALUES ('p', 'w', 1, 'waived', '', 1, 'backend only', 1)",
        );
        conn.execute_batch("UPDATE design_approvals SET gate_state = 'revise', approver = 'o', decided_at_ms = 2 WHERE node_id = 'n'")
            .expect("pending -> revise");

        conn.execute_batch("UPDATE browser_tab_policies SET revoked_at_ms = 2")
            .expect("revoke");
        refused_any(&conn, "DELETE FROM browser_tab_policies");
        for at in 0..8 {
            let mut values = [
                "'b9'",
                "'a'",
                "'m'",
                "'p'",
                "'9'",
                "'0'",
                "'d'",
                "'https://a.test'",
            ];
            values[at] = "''";
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id,
                       frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
                     VALUES ({}, 'akort_tab_group', 'pending', 1)",
                    values.join(", ")
                ),
            );
        }

        refused_any(
            &conn,
            "UPDATE rotation_attempts SET outcome = 'switched', finished_at_ms = 2 WHERE attempt_id = 'r1'",
        );
        refused_any(
            &conn,
            "UPDATE rotation_attempts SET to_account_id = '' WHERE attempt_id = 'r1'",
        );
        conn.execute_batch("UPDATE rotation_attempts SET outcome = 'failed', finished_at_ms = 2 WHERE attempt_id = 'r1'")
            .expect("finish without a target");
        refused_any(&conn, "DELETE FROM rotation_attempts");
        for (attempt, agent, provider, from, to) in [
            ("''", "'a'", "'claude'", "NULL", "NULL"),
            ("'r2'", "''", "'claude'", "NULL", "NULL"),
            ("'r2'", "'a'", "''", "NULL", "NULL"),
            ("'r2'", "'a'", "'claude'", "''", "NULL"),
            ("'r2'", "'a'", "'claude'", "NULL", "''"),
            ("X'7232'", "'a'", "'claude'", "NULL", "NULL"),
        ] {
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
                       to_account_id, reason, outcome, started_at_ms)
                     VALUES ({attempt}, {agent}, {provider}, {from}, {to}, 'x', 'pending', 1)"
                ),
            );
        }
    }

    #[test]
    fn wave4_text_keys_and_test_ids_refuse_blobs_and_empties() {
        let conn = wave4_db();
        for key in ["''", "X'6731'"] {
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO thread_read_grants (grant_id, grantor_principal, grantee_kind, grantee_id,
                       target_thread_id, target_mission_id, created_at_ms) VALUES ({key}, 'o', 'agent', 'a', 't', 'm', 1)"
                ),
            );
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                       priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
                     VALUES ({key}, 'codex', 'k', 'local', 0, 'local_harness', '/s/k', 1, 1)"
                ),
            );
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO model_approval_policies (role, model, require_owner_approval, policy_revision, updated_at_ms)
                     VALUES ({key}, 'm', 1, 1, 1)"
                ),
            );
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO model_approval_policies (role, model, require_owner_approval, policy_revision, updated_at_ms)
                     VALUES ('r', {key}, 1, 1, 1)"
                ),
            );
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
                       reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms)
                     VALUES ({key}, 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1)"
                ),
            );
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ({key}, 1)"
                ),
            );
            refused_any(
                &conn,
                &format!(
                    "INSERT INTO import_sessions (import_id, actor, source_kind, source_path, state,
                       created_at_ms, updated_at_ms) VALUES ({key}, 'o', 'repo', '/r', 'previewed', 1, 1)"
                ),
            );
        }
        conn.execute_batch(
            "INSERT INTO update_activations (update_id, listed_at_ms) VALUES ('u1', 1)",
        )
        .expect("activation");
        refused_any(
            &conn,
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', '', 1)",
        );
        refused_any(
            &conn,
            "INSERT INTO update_resume_list (update_id, agent_id, listed_at_ms) VALUES ('u1', X'61', 1)",
        );
        refused_any(
            &conn,
            "INSERT INTO model_approval_bindings (approval_id, role, route_spec, selected_model,
               reasoning_effort, account_id, account_generation, policy_revision, state, requested_at_ms,
               requester_mission_id) VALUES ('ap', 'r', 's', 'm', 'high', 'acct', 1, 1, 'pending', 1, X'6d')",
        );

        let sha = "a".repeat(40);
        let witness = |plan: &str, node: &str, test_ids: &str| {
            format!(
                "INSERT INTO lane_completion_witnesses (plan_id, node_id, attempt, test_command, test_ids,
                   red_at_sha, red_exit_code, red_output_digest, red_excerpt, green_at_sha, green_exit_code,
                   green_output_digest, green_excerpt, head_sha, diffstat, tests_passed, tests_failed, recorded_at)
                 VALUES ({plan}, {node}, 1, 'c', {test_ids}, '{sha}', 1, 'd', '', '{sha}', 0, 'd', '', '{sha}', '', 1, 0, 1)"
            )
        };
        refused_any(&conn, &witness("'p'", "'n'", "CAST('[\"t\"]' AS BLOB)"));
        refused_any(&conn, &witness("'p'", "'n'", "jsonb('[\"t\"]')"));
        refused_any(&conn, &witness("''", "'n'", "'[]'"));
        refused_any(&conn, &witness("'p'", "''", "'[]'"));
        refused_any(&conn, &witness("X'70'", "'n'", "'[]'"));
        conn.execute_batch(&witness("'p'", "'n'", "'[\"t\"]'"))
            .expect("a text witness");
    }
}
