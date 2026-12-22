//! What a transaction staged or already flushed, and how it rolls back.

use akort_proto::v1;
use akort_proto::v1::event::Change;

use super::flush::CommitBatch;
use super::tx::{OutboxIntent, RollbackHooks, RowWrite, Undo};
use crate::state::{DaemonState, InternalState};
use crate::stream::EventScope;

/// What savepoints already wrote in this tx: their events, still unpublished, and their outbox kinds.
#[derive(Default)]
pub(super) struct Flushed {
    pub(super) batch: Option<CommitBatch>,
    pub(super) outbox_kinds: Vec<String>,
    pub(super) wakes: usize,
    pub(super) file_lock_writes: Vec<RowWrite>,
}

/// How much of [`Flushed`] existed when a savepoint opened.
type FlushedMark = (Option<u64>, usize, usize, usize, usize);

impl Flushed {
    pub(super) fn mark(&self) -> FlushedMark {
        (
            self.batch.as_ref().map(|batch| batch.head),
            self.batch.as_ref().map_or(0, |batch| batch.events.len()),
            self.outbox_kinds.len(),
            self.wakes,
            self.file_lock_writes.len(),
        )
    }

    /// Forgets what a rolled-back savepoint and its released children wrote, so none of it publishes.
    pub(super) fn rewind(&mut self, (head, events, kinds, wakes, file_locks): FlushedMark) {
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
pub(super) struct Staged {
    pub(super) undo: Vec<Undo>,
    pub(super) writes: Vec<RowWrite>,
    pub(super) events: Vec<(Change, EventScope)>,
    pub(super) settled_receipts: Vec<(String, String, v1::Receipt)>,
    pub(super) outbox: Vec<OutboxIntent>,
    pub(super) wake_outbox: bool,
    pub(super) internal_backup: Option<InternalState>,
    pub(super) flushed: Flushed,
    pub(super) mesh_effects: Vec<crate::mesh::MeshEffect>,
    pub(super) rollback_hooks: RollbackHooks,
}

impl Staged {
    /// Whether the commit must wake the agent outbox and the process-effects worker.
    pub(super) fn notifies(&self) -> (bool, bool) {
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

    pub(super) fn rollback(&mut self, state: &mut DaemonState) {
        for undo in self.undo.drain(..).rev() {
            undo(&mut state.tables);
        }
        if let Some(internal) = self.internal_backup.take() {
            state.internal = internal;
        }
        self.rollback_hooks.run();
    }

    pub(super) fn disarm_rollback(&mut self) {
        self.rollback_hooks.disarm();
    }
}
