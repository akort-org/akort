//! The single writer: idempotent commands and host-internal writes.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use akort_proto::v1;
use prost::Message;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use tokio::sync::{Notify, broadcast};

use super::flush::{CommitBatch, flush};
use super::projection::Projection;
use super::raw_rows;
use super::receipts::{command_digest, replay_receipt, request_owner_epoch};
use super::staged::{Flushed, Staged};
use super::tx::{RollbackHooks, Tx};
use super::wake::Wakes;
use crate::error::DaemonError;
use crate::identity::ActorKind;
use crate::state::DaemonState;

/// What a decision returns when it accepts a command.
#[derive(Debug, Clone, Default)]
pub struct Accepted {
    pub phase: Option<v1::ReceiptPhase>,
    pub revision: u64,
    pub result: Option<v1::Ref>,
    /// What the command left undone; the receipt stays accepted.
    pub issue: Option<v1::Issue>,
}

impl Accepted {
    pub fn intent(revision: u64, result: Option<v1::Ref>) -> Self {
        Self {
            phase: Some(v1::ReceiptPhase::Accepted),
            revision,
            result,
            issue: None,
        }
    }

    pub fn completed(revision: u64, result: Option<v1::Ref>) -> Self {
        Self {
            phase: Some(v1::ReceiptPhase::Completed),
            revision,
            result,
            issue: None,
        }
    }

    pub fn with_issue(mut self, issue: v1::Issue) -> Self {
        self.issue = Some(issue);
        self
    }
}

pub type Decision = Result<Accepted, crate::error::Rejection>;

/// Identity and canonical bytes of one client command, used for durable idempotent replay.
#[derive(Debug, Clone)]
pub struct CommandEnvelope {
    pub method: &'static str,
    pub actor: String,
    /// The kind of `actor`, as authenticated; required, so no caller counts as the owner by omission.
    pub sender: ActorKind,
    pub device: String,
    pub request_id: String,
    pub target: Option<v1::Target>,
    /// Feeds the idempotency digest.
    pub request: Vec<u8>,
    /// Stored in `receipts.request` instead of `request` when the command redacts fields.
    pub redacted_request: Option<Vec<u8>>,
}

#[doc(hidden)]
pub struct Writer {
    pub(super) conn: Connection,
    pub(super) state: Arc<Projection>,
    pub(super) env: String,
    pub(super) epoch: String,
    pub(super) head: u64,
    pub(super) head_shared: Arc<AtomicU64>,
    pub(super) events: broadcast::Sender<Arc<CommitBatch>>,
    pub(super) outbox_notify: Arc<Notify>,
    pub(super) wakes: Arc<Wakes>,
    pub(super) clock: Arc<dyn crate::clock::Clock>,
    pub(super) mesh: crate::mesh::MeshRuntime,
    pub(super) commits: CommitMark,
}

/// Whether the latest write transaction is durable; every one on the writer begins and commits here.
#[derive(Default)]
pub(super) struct CommitMark {
    committed: bool,
}

impl CommitMark {
    pub(super) fn begin<'conn>(
        &mut self,
        conn: &'conn mut Connection,
    ) -> Result<Transaction<'conn>, DaemonError> {
        self.committed = false;
        Ok(conn.transaction_with_behavior(TransactionBehavior::Immediate)?)
    }

    pub(super) fn commit(&mut self, sql: Transaction<'_>) -> Result<(), DaemonError> {
        sql.commit()?;
        self.committed = true;
        Ok(())
    }

    pub(super) fn committed(&self) -> bool {
        self.committed
    }

    /// Forgets the previous job, so one that commits nothing does not report its result.
    pub(super) fn reset(&mut self) {
        self.committed = false;
    }
}

pub(super) type Job = Box<dyn FnOnce(&mut Writer) + Send>;

#[doc(hidden)]
pub type PreReplayGuard =
    Box<dyn FnOnce(&Connection, &DaemonState) -> Result<(), tonic::Status> + Send>;

impl Writer {
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn command(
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

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn command_with_guard(
        &mut self,
        envelope: &CommandEnvelope,
        guard: Option<PreReplayGuard>,
        decide: impl FnOnce(&mut Tx) -> Decision,
    ) -> Result<Result<v1::Receipt, tonic::Status>, DaemonError> {
        self.command_checked(envelope, guard, |_, _| Ok(()), decide)
    }

    #[doc(hidden)]
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    #[doc(hidden)]
    pub fn env(&self) -> &str {
        &self.env
    }

    /// `fresh` vets only a request that did not replay; its refusal is returned unrecorded.
    #[doc(hidden)]
    pub fn command_checked(
        &mut self,
        envelope: &CommandEnvelope,
        guard: Option<PreReplayGuard>,
        fresh: impl FnOnce(&Connection, &DaemonState) -> Result<(), tonic::Status>,
        decide: impl FnOnce(&mut Tx) -> Decision,
    ) -> Result<Result<v1::Receipt, tonic::Status>, DaemonError> {
        self.command_checked_with_post_receipt(envelope, guard, fresh, decide, |_, _| Ok(()))
    }

    /// Runs `post_receipt` inside the same SQLite tx right after `INSERT INTO receipts` for fresh commands only.
    #[doc(hidden)]
    pub fn command_checked_with_post_receipt(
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
        let sql = self.commits.begin(&mut self.conn)?;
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
        let owner_epoch = request_owner_epoch(envelope.target.as_ref()).to_string();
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
            sender: Some(&envelope.sender),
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
            failed: None,
            file_lock_before: Default::default(),
            mesh_effects: Vec::new(),
            rollback_hooks: RollbackHooks::default(),
            journal: Default::default(),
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
                receipt.issue = accepted.issue;
            }
            Err(rejection) => {
                receipt.phase = Some(v1::ReceiptPhase::Rejected as i32);
                receipt.revision = rejection.issue().current_revision.unwrap_or_default();
                receipt.issue = Some(rejection.into_issue());
            }
        }
        let (notify_agent_outbox, woken) = staged.notifies();
        if let Err(error) = raw_rows::announce(&sql, &self.env, &state_guard, &mut staged) {
            staged.rollback(&mut state_guard);
            return Err(error);
        }
        let flushed = flush(
            &sql,
            &self.env,
            &self.epoch,
            self.head,
            &mut staged,
            &state_guard.internal,
            Some(&mut receipt),
            Some(&envelope.request_id),
            now,
        )
        .and_then(|batch| {
            sql.prepare_cached(
                "INSERT INTO receipts (
                    actor, device_id, environment_id, client_request_id, method, request, receipt,
                    committed_cursor, owner_epoch, command_digest
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?
            .execute(params![
                envelope.actor,
                envelope.device,
                self.env,
                envelope.request_id,
                envelope.method,
                envelope
                    .redacted_request
                    .as_ref()
                    .unwrap_or(&envelope.request),
                receipt.encode_to_vec(),
                batch.head as i64,
                owner_epoch,
                cmd_digest,
            ])?;
            post_receipt(&sql, &receipt)?;
            Ok(batch)
        })
        .and_then(|batch| {
            self.commits.commit(sql)?;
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
                self.wakes.committed(&woken);
                #[cfg(any(test, feature = "test-support"))]
                self.check_commit(envelope.method)?;
                Ok(Ok(receipt))
            }
            Err(error) => {
                staged.rollback(&mut state_guard);
                Err(error)
            }
        }
    }

    /// Host-internal write (observations, supervisor transitions, seeding) without a client receipt.
    #[doc(hidden)]
    pub fn internal<R>(
        &mut self,
        decide: impl FnOnce(&mut Tx) -> Result<R, crate::error::Rejection>,
    ) -> Result<Result<R, crate::error::Rejection>, DaemonError> {
        #[cfg(any(test, feature = "test-support"))]
        let what = std::any::type_name_of_val(&decide);
        let now = self.clock.now();
        let sql = self.commits.begin(&mut self.conn)?;
        let mut guard = self.state.write();
        let mut tx = Tx {
            state: &mut guard,
            sql: &sql,
            now,
            env: &self.env,
            actor: "host",
            sender: None,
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
            failed: None,
            file_lock_before: Default::default(),
            mesh_effects: Vec::new(),
            rollback_hooks: RollbackHooks::default(),
            journal: Default::default(),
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
        let (notify_agent_outbox, woken) = staged.notifies();
        if let Err(error) = raw_rows::announce(&sql, &self.env, &guard, &mut staged) {
            staged.rollback(&mut guard);
            return Err(error);
        }
        let flushed = flush(
            &sql,
            &self.env,
            &self.epoch,
            self.head,
            &mut staged,
            &guard.internal,
            None,
            None,
            now,
        )
        .and_then(|batch| {
            self.commits.commit(sql)?;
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
                self.wakes.committed(&woken);
                #[cfg(any(test, feature = "test-support"))]
                self.check_commit(what)?;
                Ok(Ok(value))
            }
            Err(error) => {
                staged.rollback(&mut guard);
                Err(error)
            }
        }
    }

    /// Runs the installed [`super::commit_check`] over what was just committed, in a transaction that writes nothing.
    #[cfg(any(test, feature = "test-support"))]
    fn check_commit(&mut self, what: &str) -> Result<(), DaemonError> {
        let Some(check) = super::commit_check::installed() else {
            return Ok(());
        };
        let sql = self.conn.transaction()?;
        let found = check(&Tx {
            state: &mut self.state.write(),
            sql: &sql,
            now: self.clock.now(),
            env: &self.env,
            actor: "commit-check",
            sender: None,
            device: "commit-check",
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
            failed: None,
            file_lock_before: Default::default(),
            mesh_effects: Vec::new(),
            rollback_hooks: RollbackHooks::default(),
            journal: Default::default(),
        });
        drop(sql);
        super::commit_check::report(what, found);
        Ok(())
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
