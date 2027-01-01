//! What a transaction staged or already flushed, and how it rolls back.

use akort_proto::v1;
use akort_proto::v1::event::Change;

use super::flush::CommitBatch;
use super::internal_rows::RowKey;
use super::tx::{OutboxIntent, RollbackHooks, RowWrite, Undo};
use crate::event_scope::EventScope;
use crate::state::{DaemonState, InternalState};

/// What savepoints already wrote in this tx: their events, still unpublished, and their outbox kinds; and every key it wakes.
#[derive(Default)]
pub(super) struct Flushed {
    pub(super) batch: Option<CommitBatch>,
    pub(super) outbox_kinds: Vec<String>,
    pub(super) wakes: usize,
    /// Each `Tx::wake` key, recorded here at once because it has no row to flush.
    pub(super) wake_keys: Vec<&'static str>,
    pub(super) file_lock_writes: Vec<RowWrite>,
    /// Internal state rows already in SQLite; each level end rewrites those recorded since it began.
    pub(super) internal_keys: Vec<RowKey>,
}

/// How much of [`Flushed`] existed when a savepoint opened.
#[derive(Clone, Copy)]
pub(super) struct FlushedMark {
    head: Option<u64>,
    events: usize,
    outbox_kinds: usize,
    wakes: usize,
    wake_keys: usize,
    file_lock_writes: usize,
    pub(super) internal_keys: usize,
}

impl Flushed {
    pub(super) fn mark(&self) -> FlushedMark {
        FlushedMark {
            head: self.batch.as_ref().map(|batch| batch.head),
            events: self.batch.as_ref().map_or(0, |batch| batch.events.len()),
            outbox_kinds: self.outbox_kinds.len(),
            wakes: self.wakes,
            wake_keys: self.wake_keys.len(),
            file_lock_writes: self.file_lock_writes.len(),
            internal_keys: self.internal_keys.len(),
        }
    }

    /// Forgets what a rolled-back savepoint and its released children wrote, so none of it publishes.
    pub(super) fn rewind(&mut self, mark: FlushedMark) {
        match mark.head {
            Some(head) => {
                if let Some(batch) = self.batch.as_mut() {
                    batch.events.truncate(mark.events);
                    batch.head = head;
                }
            }
            None => self.batch = None,
        }
        self.outbox_kinds.truncate(mark.outbox_kinds);
        self.wakes = mark.wakes;
        self.wake_keys.truncate(mark.wake_keys);
        self.file_lock_writes.truncate(mark.file_lock_writes);
        self.internal_keys.truncate(mark.internal_keys);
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
    /// Whether the commit must wake the agent outbox, and every key it wakes in [`super::wake::Wakes`].
    pub(super) fn notifies(&self) -> (bool, Vec<String>) {
        let kinds = || {
            self.outbox
                .iter()
                .map(|intent| intent.kind.as_str())
                .chain(self.flushed.outbox_kinds.iter().map(String::as_str))
        };
        (
            kinds().any(crate::outbox::is_agent_outbox_kind)
                || self.wake_outbox
                || self.flushed.wakes > 0,
            kinds()
                .chain(self.flushed.wake_keys.iter().copied())
                .map(str::to_owned)
                .collect(),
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
