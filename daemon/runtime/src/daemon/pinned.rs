//! Reads on one pooled connection whose WAL snapshot equals the projection they start from.

use akort_daemon_authz::authz::{self, ActorKind, ReadScope, UnknownBridge, Viewer};
use akort_proto::{REFUSAL_METADATA_KEY, REFUSAL_OWNER_ONLY, v1};
use rusqlite::Connection;
use tonic::Status;
use tonic::metadata::MetadataValue;

use super::{Actor, AkortDaemon};
use crate::error::DaemonError;
use crate::state::DaemonState;
use crate::storage::Projection;
use crate::transcript::Transcripts;

/// Locks connection, then projection: writers commit under the projection's write lock, so the snapshot pinned here equals it.
fn in_snapshot<A, R>(
    state: &Projection,
    conn: &Connection,
    under_state: impl FnOnce(&DaemonState, &Connection) -> A,
    after: impl FnOnce(A, &Connection) -> Result<R, DaemonError>,
) -> Result<R, DaemonError> {
    let tx = conn.unchecked_transaction()?;
    let first = {
        let state = state.read();
        tx.query_row("SELECT COUNT(*) FROM environment", [], |_| Ok(()))?;
        under_state(&state, &tx)
    };
    let result = after(first, &tx);
    tx.rollback()?;
    result
}

/// Tells a paired device by a marker that this host never serves it the read, unlike a revoked credential.
fn mark_owner_only(mut refusal: Status, actor: &Actor, scope: &ReadScope) -> Status {
    if matches!(
        (&actor.kind, scope),
        (ActorKind::Device, ReadScope::OwnerOnly)
    ) {
        let marker = MetadataValue::from_static(REFUSAL_OWNER_ONLY);
        refusal.metadata_mut().insert(REFUSAL_METADATA_KEY, marker);
    }
    refusal
}

impl AkortDaemon {
    /// Runs `under_state` on the projection and its snapshot, releases the projection, then runs `after` on the snapshot.
    pub(crate) async fn read_snapshot<A, R: Send + 'static>(
        &self,
        under_state: impl FnOnce(&DaemonState, &Connection) -> A + Send + 'static,
        after: impl FnOnce(A, &Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, DaemonError> {
        let state = self.store.state.clone();
        self.store
            .read_sql(move |conn| in_snapshot(&state, conn, under_state, after))
            .await
    }

    /// [`Self::read_snapshot`] for `actor`: verified active, then authorized for `scope`, before `under_state` sees anything.
    pub(crate) async fn read_pinned<A, R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        unknown_bridge: UnknownBridge,
        under_state: impl FnOnce(&DaemonState, &Viewer<'_>, &Connection) -> Result<A, Status>
        + Send
        + 'static,
        after: impl FnOnce(A, &Connection) -> Result<R, Status> + Send + 'static,
    ) -> Result<R, Status> {
        let actor = actor.clone();
        let clock = self.clock.clone();
        let authorized = move |state: &DaemonState, sql: &Connection| {
            let now_ms = clock.now().timestamp_millis();
            authz::verify_actor_active_at(sql, state, &actor, now_ms, unknown_bridge)?;
            let viewer = Viewer::resolve(sql, &actor);
            authz::authorize_read(state, &viewer, &scope)
                .map_err(|refusal| mark_owner_only(refusal, &actor, &scope))?;
            under_state(state, &viewer, sql)
        };
        self.read_snapshot(authorized, move |first, sql| {
            Ok(first.and_then(|first| after(first, sql)))
        })
        .await?
    }

    pub async fn read_authorized<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState) -> R + Send + 'static,
    ) -> Result<R, Status> {
        self.read_visible(actor, scope, move |state, _| read(state))
            .await
    }

    /// `read_authorized` that also hands the read the caller's effective caps for row visibility.
    pub async fn read_visible<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState, &Viewer<'_>) -> R + Send + 'static,
    ) -> Result<R, Status> {
        self.read_pinned(
            actor,
            scope,
            UnknownBridge::Unauthenticated,
            move |state, viewer, _| Ok(read(state, viewer)),
            |result, _| Ok(result),
        )
        .await
    }

    /// `read_authorized` that also hands the read the snapshot's connection.
    pub async fn read_state_and_sql_authorized<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState, &Connection) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, Status> {
        self.read_state_and_sql_visible(actor, scope, move |state, sql, _| read(state, sql))
            .await
    }

    /// `read_state_and_sql_authorized` that also hands the read the caller's effective caps for row visibility.
    pub async fn read_state_and_sql_visible<R: Send + 'static>(
        &self,
        actor: &Actor,
        scope: ReadScope,
        read: impl FnOnce(&DaemonState, &Connection, &Viewer<'_>) -> Result<R, DaemonError>
        + Send
        + 'static,
    ) -> Result<R, Status> {
        self.read_pinned(
            actor,
            scope,
            UnknownBridge::Denied,
            move |state, viewer, sql| read(state, sql, viewer).map_err(Status::from),
            |result, _| Ok(result),
        )
        .await
    }

    /// Host-internal, unauthorized: a thread's rows in `(ordinal, id)` order. Never call it inside [`Self::read`]: a pinned read locks its connection first.
    pub fn transcript_rows(&self, thread_id: &str) -> Result<Vec<v1::TranscriptItem>, DaemonError> {
        self.store
            .read_sql_blocking(|conn| Transcripts::new(conn).thread_range(thread_id, 0..=u64::MAX))
    }
}

#[cfg(test)]
mod tests;
