use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::Duration;

use parking_lot::{Mutex, MutexGuard};
use tokio::sync::{Notify, mpsc};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use super::scheduled::covers_scheduled_tasks;
use super::{ConnectionState, Inner, MAX_BACKOFF_MS, OUTBOUND_CAPACITY, State};
use crate::client::Inbound;
use crate::sync::SyncAction;
use crate::v1::server_frame::Frame as ServerFrame;
use crate::{ClientError, v1};

/// Most frames reduced under one state lock and published as one snapshot.
const MAX_FRAME_BATCH: usize = 256;

#[derive(Default)]
pub(super) struct Link {
    pub(super) session: u64,
    pub(super) outbound: Option<mpsc::Sender<v1::ClientFrame>>,
    pub(super) closed: bool,
    pub(super) supervising: bool,
    /// Frames in the order the state produced them, not yet handed to `outbound`.
    queued: VecDeque<v1::ClientFrame>,
}

/// The sending half of the environment stream; its lock is only ever held for a few memory operations.
#[derive(Default)]
pub(super) struct Uplink {
    link: Mutex<Link>,
    pub(super) wake: Notify,
}

impl Uplink {
    pub(super) fn lock(&self) -> MutexGuard<'_, Link> {
        self.link.lock()
    }

    pub(super) fn queue(&self, frame: v1::ClientFrame) {
        self.link.lock().queued.push_back(frame);
    }

    /// Hands over every queued frame without waiting; a stream that takes no more is dropped and reopened.
    pub(super) fn flush(&self) {
        let mut link = self.link.lock();
        let frames = std::mem::take(&mut link.queued);
        let count = frames.len();
        if count == 0 {
            return;
        }
        let Some(outbound) = link.outbound.clone() else {
            tracing::debug!(count, "no event stream; reconnecting subscribes again");
            return;
        };
        for (sent, frame) in frames.into_iter().enumerate() {
            if let Err(error) = outbound.try_send(frame) {
                let dropped = count - sent;
                tracing::warn!(%error, dropped, "event stream takes no more frames; reconnecting");
                link.outbound = None;
                self.wake.notify_one();
                return;
            }
        }
    }
}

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
            let mut link = self.uplink.lock();
            if link.closed {
                return Err(ClientError::Closed);
            }
            link.session += 1;
            link.outbound = Some(tx);
            link.session
        };
        let mut state = self.state.lock();
        let frames = state.table.reconnect();
        state.follow_feeds();
        for frame in frames {
            state.send(frame);
        }
        state.view.connection = ConnectionState::Live;
        state.view.live_connections = session;
        self.publish(&mut state);
        drop(state);
        Ok((session, inbound))
    }

    /// Reduces `frames` in order under one lock and publishes at most once.
    ///
    /// Events and new interest statuses publish; cursors that only moved forward wait for the next publish.
    fn handle_frames(self: &Arc<Self>, frames: Vec<v1::ServerFrame>) {
        let mut loads = Vec::new();
        {
            let mut state = self.state.lock();
            let mut has_events = false;
            if let Some(epoch) = state.table.epoch().map(str::to_owned) {
                state.scheduled_tasks_watermark.observe_epoch(&epoch);
                has_events |= state.follow_epoch();
            }
            for frame in frames {
                let is_turn = matches!(
                    frame.frame,
                    Some(ServerFrame::Ready(_) | ServerFrame::Gap(_))
                );
                let actions = state.table.on_frame(frame);
                if is_turn {
                    state.follow_feeds();
                }
                for action in actions {
                    match action {
                        SyncAction::LoadSnapshot {
                            interest_id,
                            generation,
                            cut,
                        } => loads.push((interest_id, generation, cut)),
                        SyncAction::Apply {
                            interest_id,
                            generation,
                            cursor,
                            events,
                        } => {
                            has_events |= !events.is_empty();
                            self.apply_commit(&mut state, &interest_id, generation, cursor, events);
                        }
                        SyncAction::Send(frame) => state.send(*frame),
                    }
                }
            }
            if has_events || state.has_new_interest_status() {
                self.publish(&mut state);
            }
        }
        for (interest_id, generation, cut) in loads {
            let inner = self.clone();
            tokio::spawn(async move { inner.load_snapshot(interest_id, generation, cut).await });
        }
    }

    fn apply_commit(
        self: &Arc<Self>,
        state: &mut State,
        interest_id: &str,
        generation: u64,
        cursor: u64,
        events: Vec<(u64, v1::Event)>,
    ) {
        let scheduled_scope = state
            .table
            .spec(interest_id)
            .and_then(covers_scheduled_tasks)
            .map(|scope| scope.map(str::to_owned));
        for (at, event) in events {
            state.apply_delta(event, at, cursor);
        }
        if let Some(scope) = scheduled_scope {
            state
                .scheduled_tasks_watermark
                .advance_cursor(scope.as_deref(), cursor);
        }
        self.note_applied(state, interest_id, generation, cursor);
    }
}

pub(super) fn backoff(attempt: u32) -> Duration {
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
        if inner.uplink.lock().closed {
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
        if inner.uplink.lock().closed {
            return;
        }
        inner.set_connection(ConnectionState::Reconnecting { attempt });
        let delay = backoff(attempt);
        if !delay.is_zero() {
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = inner.uplink.wake.notified() => {}
            }
        }
    }
}

/// Waits for one frame, then takes those that are already there; `false` once the stream has ended.
async fn next_frames(inbound: &mut Inbound) -> (Vec<v1::ServerFrame>, bool) {
    let mut frames = Vec::new();
    let mut next = Poll::Ready(inbound.next().await);
    loop {
        match next {
            Poll::Ready(Some(Ok(frame))) => frames.push(frame),
            Poll::Ready(Some(Err(error))) => {
                tracing::warn!(%error, "event stream failed");
                return (frames, false);
            }
            Poll::Ready(None) => return (frames, false),
            Poll::Pending => return (frames, true),
        }
        if frames.len() == MAX_FRAME_BATCH {
            return (frames, true);
        }
        // The cooperative budget would report ready frames as pending; the batch cap bounds this instead.
        let ready = poll_fn(|cx| Poll::Ready(inbound.as_mut().poll_next(cx)));
        next = tokio::task::unconstrained(ready).await;
    }
}

/// Dropping the outbound sender (close, Retry) ends the inbound stream, which ends this reader.
async fn read_stream(weak: Weak<Inner>, session: u64, mut inbound: Inbound) {
    loop {
        let (frames, is_open) = next_frames(&mut inbound).await;
        let Some(inner) = weak.upgrade() else { return };
        if inner.uplink.lock().session != session {
            break;
        }
        let is_full = frames.len() == MAX_FRAME_BATCH;
        if !frames.is_empty() {
            inner.handle_frames(frames);
        }
        if !is_open {
            break;
        }
        drop(inner);
        if is_full {
            tokio::task::yield_now().await;
        }
    }
    if let Some(inner) = weak.upgrade() {
        let mut link = inner.uplink.lock();
        if link.session == session {
            link.outbound = None;
        }
        drop(link);
        inner.hurry_cursors();
    }
}
