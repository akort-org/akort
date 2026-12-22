//! Follows one composer request by its client request ID until the host answered it or never got it.

use std::time::Duration;

use akort_client::{AkortStore, ClientError, Command, ConnectionState};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::super::{ReceiptOutcome, classify_receipt};
use super::request::{MessageRequest, RouteSwitch};
use crate::v1;

/// Pause before the first receipt lookup; it doubles after each one that finds nothing.
const FIRST_LOOKUP: Duration = Duration::from_secs(2);
const MAX_LOOKUP_PAUSE: Duration = Duration::from_secs(30);
const LOOKUP_LIMIT: Duration = Duration::from_secs(10);

pub(super) enum Outcome {
    Answered(Box<v1::Receipt>),
    /// The request never took effect and cannot any more.
    NotSent(ClientError),
}

pub(super) struct Delivered {
    pub(super) settled: Outcome,
    /// The route switch took effect, whatever became of the message.
    pub(super) switched: bool,
}

/// A retry of the request in flight, under its own ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Replay {
    Same,
    /// The turn it was meant for is over: only queue it, should the first try have been lost.
    Queued,
}

/// The composer's side of a request in flight.
pub(super) struct Link {
    pub(super) requests: UnboundedReceiver<Replay>,
    /// Fired once an attempt ends without saying what became of the request.
    pub(super) stalled: Option<oneshot::Sender<()>>,
}

struct Replays {
    link: Link,
    queued: bool,
}

impl Replays {
    async fn next(&mut self) -> Option<()> {
        let replay = self.link.requests.recv().await?;
        self.queued |= replay == Replay::Queued;
        Some(())
    }

    fn stall(&mut self) {
        if let Some(stalled) = self.link.stalled.take() {
            // A closed composer has nobody left to tell.
            stalled.send(()).ok();
        }
    }

    fn command(&self, original: &Command) -> Command {
        let mut command = original.clone();
        let send = match &mut command {
            Command::Send(send) => Some(send),
            Command::SendWithAttachments(request) => request.send.as_mut(),
            _ => None,
        };
        if self.queued
            && let Some(send) = send
        {
            send.delivery_mode = Some(v1::SendDeliveryMode::Queue as i32);
        }
        command
    }
}

pub(super) fn is_accepted(receipt: &v1::Receipt) -> bool {
    matches!(
        classify_receipt("", receipt),
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed
    )
}

/// The host kept another request under this ID, so its receipt is the answer, not this one.
fn is_superseded(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
        && receipt
            .issue
            .as_ref()
            .is_some_and(|issue| issue.code == Some(v1::IssueCode::IdempotencyConflict as i32))
}

async fn look_up(store: &AkortStore, id: &str) -> Option<v1::Receipt> {
    let query = store.receipt(v1::ReceiptQuery {
        environment_id: store.scope().environment_id.clone(),
        device_id: store.scope().device_id.clone(),
        client_request_id: id.to_owned(),
    });
    match tokio::time::timeout(LOOKUP_LIMIT, query).await {
        Ok(Ok(found)) => match found.lookup? {
            v1::receipt_lookup::Lookup::Receipt(receipt) => Some(receipt),
            v1::receipt_lookup::Lookup::Absent(_) => None,
        },
        Ok(Err(error)) => {
            tracing::warn!(%error, request = id, "receipt lookup failed");
            None
        }
        Err(_) => {
            tracing::warn!(request = id, "receipt lookup timed out");
            None
        }
    }
}

/// Lets the store drop its own record of a request whose receipt was found by lookup.
fn retire_pending(store: &AkortStore) {
    let reconcile = store.reconcile_pending();
    tokio::spawn(async move {
        if let Err(error) = reconcile.await {
            tracing::warn!(%error, "some unanswered requests remain unresolved");
        }
    });
}

async fn settle(store: &AkortStore, command: Command, replays: &mut Replays) -> Outcome {
    let id = command
        .meta()
        .map(|meta| meta.client_request_id.clone())
        .unwrap_or_default();
    let mut changes = store.changes();
    let mut was_live = store.snapshot().connection == ConnectionState::Live;
    let mut replayed = false;
    let mut pause = FIRST_LOOKUP;
    let mut next_lookup = Instant::now() + pause;
    let mut attempts = JoinSet::new();
    attempts.spawn(store.submit(replays.command(&command)));
    let settled = loop {
        let snapshot = store.snapshot();
        if let Some(receipt) = snapshot.receipts.get(&id).filter(|r| !is_superseded(r)) {
            break Outcome::Answered(Box::new(receipt.clone()));
        }
        let live = snapshot.connection == ConnectionState::Live;
        if live && !was_live {
            next_lookup = Instant::now();
        }
        was_live = live;
        tokio::select! {
            Some(attempt) = attempts.join_next() => match attempt {
                Ok(Ok(receipt)) if !is_superseded(&receipt) => break Outcome::Answered(Box::new(receipt)),
                Ok(Ok(_)) => next_lookup = Instant::now(),
                Ok(Err(error)) => {
                    let unanswered = replayed
                        || error.is_transport()
                        || store.snapshot().pending.contains_key(&id);
                    if !unanswered {
                        break Outcome::NotSent(error);
                    }
                    tracing::warn!(%error, request = %id, "no reply yet; following its receipt");
                    replays.stall();
                }
                Err(join) => {
                    tracing::error!(%join, request = %id, "send attempt stopped");
                    replays.stall();
                }
            },
            Some(()) = replays.next() => {
                replayed = true;
                attempts.spawn(store.submit(replays.command(&command)));
            }
            () = tokio::time::sleep_until(next_lookup) => {
                if let Some(receipt) = look_up(store, &id).await {
                    retire_pending(store);
                    break Outcome::Answered(Box::new(receipt));
                }
                pause = (pause * 2).min(MAX_LOOKUP_PAUSE);
                next_lookup = Instant::now() + pause;
            }
            Ok(()) = changes.changed() => {}
        }
    };
    attempts.detach_all();
    settled
}

/// Applies the route switch, then sends the message; returns only once both outcomes are certain.
pub(super) async fn deliver(
    store: AkortStore,
    switch: Option<RouteSwitch>,
    message: MessageRequest,
    link: Link,
) -> Delivered {
    let mut replays = Replays {
        link,
        queued: false,
    };
    let mut switched = false;
    if let Some(switch) = switch {
        match settle(&store, switch.command(&store), &mut replays).await {
            Outcome::Answered(receipt) if is_accepted(&receipt) => switched = true,
            settled => return Delivered { settled, switched },
        }
    }
    let prepared = loop {
        tokio::select! {
            prepared = message.prepare(&store) => break prepared,
            Some(()) = replays.next() => {}
        }
    };
    let settled = match prepared {
        Ok(command) => settle(&store, command, &mut replays).await,
        Err(error) => Outcome::NotSent(error),
    };
    Delivered { settled, switched }
}
