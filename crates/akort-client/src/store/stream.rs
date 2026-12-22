use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use super::scheduled::covers_scheduled_tasks;
use super::{ConnectionState, Inner, MAX_BACKOFF_MS, OUTBOUND_CAPACITY};
use crate::client::Inbound;
use crate::sync::SyncAction;
use crate::{ClientError, v1};

impl Inner {
    async fn open_stream(self: &Arc<Self>) -> Result<(u64, Inbound), ClientError> {
        let (tx, rx) = mpsc::channel(OUTBOUND_CAPACITY);
        let (tx, inbound) = match self.client.sync_events(ReceiverStream::new(rx)).await {
            Ok(inbound) => (tx, inbound),
            Err(ClientError::Unauthorized(_)) => {
                let (retry_tx, retry_rx) = mpsc::channel(OUTBOUND_CAPACITY);
                let inbound = self
                    .client
                    .sync_events(ReceiverStream::new(retry_rx))
                    .await?;
                (retry_tx, inbound)
            }
            Err(error) => return Err(error),
        };
        let session = {
            let mut link = self.link.lock();
            if link.closed {
                return Err(ClientError::Closed);
            }
            link.session += 1;
            link.outbound = Some(tx);
            link.session
        };
        let frames = {
            let mut state = self.state.lock();
            let frames = state.table.reconnect();
            state.view.connection = ConnectionState::Live;
            self.publish(&mut state);
            frames
        };
        for frame in frames {
            self.send(frame);
        }
        Ok((session, inbound))
    }

    fn handle_frame(self: &Arc<Self>, frame: v1::ServerFrame) {
        let actions = {
            let mut state = self.state.lock();
            let actions = state.table.on_frame(frame);
            if let Some(ep) = state.table.epoch().map(str::to_owned) {
                state.scheduled_tasks_watermark.observe_epoch(&ep);
                state.sync_transcript_epoch();
            }
            if actions.is_empty() {
                self.publish(&mut state);
            }
            actions
        };
        for action in actions {
            self.run_action(action);
        }
    }

    fn run_action(self: &Arc<Self>, action: SyncAction) {
        match action {
            SyncAction::LoadSnapshot {
                interest_id,
                generation,
                cut,
            } => {
                let inner = self.clone();
                tokio::spawn(
                    async move { inner.load_snapshot(interest_id, generation, cut).await },
                );
            }
            SyncAction::Apply {
                interest_id,
                generation,
                cursor,
                events,
            } => {
                let mut state = self.state.lock();
                if !state.table.is_current(&interest_id, generation) {
                    return;
                }
                let sched_scope = state
                    .table
                    .spec(&interest_id)
                    .and_then(covers_scheduled_tasks)
                    .map(|s| s.map(str::to_owned));
                for event in events {
                    state.apply_event_at(event, cursor);
                }
                if let Some(scope) = sched_scope {
                    state
                        .scheduled_tasks_watermark
                        .advance_cursor(scope.as_deref(), cursor);
                }
                self.note_applied(&mut state, &interest_id, generation, cursor);
                self.publish(&mut state);
            }
            SyncAction::Send(frame) => self.send(*frame),
        }
    }
}

fn backoff(attempt: u32) -> Duration {
    if attempt <= 1 {
        return Duration::ZERO;
    }
    let base = 250u64
        .saturating_mul(1 << attempt.min(8))
        .min(MAX_BACKOFF_MS);
    let jitter = u64::from(attempt).wrapping_mul(7919) % (base / 4 + 1);
    Duration::from_millis(base / 2 + jitter)
}

/// One supervisor per environment: owns retries and immediate wake on explicit Retry or network-up.
pub(super) async fn supervise(weak: Weak<Inner>) {
    let mut attempt = 0u32;
    loop {
        let Some(inner) = weak.upgrade() else { return };
        if inner.link.lock().closed {
            return;
        }
        inner.set_connection(if attempt == 0 {
            ConnectionState::Connecting
        } else {
            ConnectionState::Reconnecting { attempt }
        });
        match inner.open_stream().await {
            Ok((session, inbound)) => {
                drop(inner);
                read_stream(weak.clone(), session, inbound).await;
                attempt = 1;
            }
            Err(ClientError::Closed) => return,
            Err(_) => attempt += 1,
        }
        let Some(inner) = weak.upgrade() else { return };
        if inner.link.lock().closed {
            return;
        }
        inner.set_connection(ConnectionState::Reconnecting { attempt });
        let delay = backoff(attempt);
        if !delay.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = inner.wake.notified() => {}
            }
        }
    }
}

/// Dropping the outbound sender (close, Retry) ends the inbound stream, which ends this reader.
async fn read_stream(weak: Weak<Inner>, session: u64, mut inbound: Inbound) {
    while let Some(Ok(frame)) = inbound.next().await {
        let Some(inner) = weak.upgrade() else { return };
        if inner.link.lock().session != session {
            break;
        }
        inner.handle_frame(frame);
    }
    if let Some(inner) = weak.upgrade() {
        let mut link = inner.link.lock();
        if link.session == session {
            link.outbound = None;
        }
        drop(link);
        inner.hurry_cursors();
    }
}
