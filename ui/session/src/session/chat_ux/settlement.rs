//! Follows one request by its client request ID until the host answered it or never got it.

use std::time::Duration;

use akort_client::{AkortStore, ClientError, Command, ConnectionState, StoreSnapshot};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::Instant;

use super::super::{ReceiptOutcome, classify_receipt};
use super::follow::Followed;
use super::request::{MessageRequest, RouteSwitch};
use super::turns::TurnFence;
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
    pub(super) outcome: Outcome,
    /// The route switch took effect, whatever became of the message.
    pub(super) switched: bool,
    /// The turn was over, so the message was asked to queue; an earlier attempt may still have won.
    pub(super) queued: bool,
}

/// The screen's side of a request in flight.
pub(super) struct Link {
    pub(super) retries: UnboundedReceiver<()>,
    /// Fired once an attempt ends without saying what became of the request.
    pub(super) stalled: Option<oneshot::Sender<()>>,
}

struct Attempts {
    link: Link,
    /// Set for a Restart or Steer that is sent as a message and so could be queued instead.
    fence: Option<TurnFence>,
    queued: bool,
}

impl Attempts {
    fn new(link: Link, fence: Option<TurnFence>) -> Self {
        Self {
            link,
            fence,
            queued: false,
        }
    }

    fn stall(&mut self) {
        if let Some(stalled) = self.link.stalled.take() {
            // A closed screen has nobody left to tell.
            stalled.send(()).ok();
        }
    }

    /// What to send right now: a message whose turn is not provably the current one is only queued.
    fn command(&mut self, store: &AkortStore, original: &Command) -> Command {
        let mut command = original.clone();
        let Command::Send(send) = &mut command else {
            return command;
        };
        // Keep on retries too: the host refuses a second payload under one ID (daemon storage.rs), so one runs.
        self.queued |= self
            .fence
            .as_ref()
            .is_some_and(|fence| !fence.holds(&store.snapshot()));
        if self.queued {
            send.delivery_mode = Some(v1::SendDeliveryMode::Queue as i32);
            send.expected_turn_id = None;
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

/// The host's answer to `id`, if the store already has it.
fn recorded(snapshot: &StoreSnapshot, id: &str) -> Option<Box<v1::Receipt>> {
    let receipt = snapshot.receipts.get(id).filter(|r| !is_superseded(r))?;
    Some(Box::new(receipt.clone()))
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

/// An answer that no attempt of this app has returned yet. A refused message goes back to its composer, so the device's outbox lets go of it first.
async fn released(store: &AkortStore, id: &str, receipt: Box<v1::Receipt>) -> Outcome {
    if !is_accepted(&receipt) {
        let settled = tokio::time::timeout(LOOKUP_LIMIT, store.reconcile_request(id)).await;
        match settled {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                tracing::warn!(code = "refusal_not_settled", %error, request = id, "the outbox may still hold a refused request");
            }
            Err(_) => {
                tracing::warn!(
                    code = "refusal_not_settled",
                    request = id,
                    "settling a refused request timed out"
                );
            }
        }
    }
    Outcome::Answered(receipt)
}

async fn settle(store: &AkortStore, command: Command, attempts: &mut Attempts) -> Outcome {
    let id = command
        .meta()
        .map(|meta| meta.client_request_id.clone())
        .unwrap_or_default();
    let mut changes = store.changes();
    let mut was_live = store.snapshot().connection == ConnectionState::Live;
    let mut retried = false;
    let mut pause = FIRST_LOOKUP;
    let mut next_lookup = Instant::now() + pause;
    let mut running = JoinSet::new();
    running.spawn(store.submit(attempts.command(store, &command)));
    let settled = loop {
        let snapshot = store.snapshot();
        if let Some(receipt) = recorded(&snapshot, &id) {
            break released(store, &id, receipt).await;
        }
        let live = snapshot.connection == ConnectionState::Live;
        if live && !was_live {
            next_lookup = Instant::now();
        }
        was_live = live;
        tokio::select! {
            Some(attempt) = running.join_next() => match attempt {
                Ok(Ok(receipt)) if !is_superseded(&receipt) => break Outcome::Answered(Box::new(receipt)),
                Ok(Ok(_)) => next_lookup = Instant::now(),
                Ok(Err(error)) => {
                    // Clearing the outbox can fail after the host answered; that answer stands.
                    if let Some(receipt) = recorded(&store.snapshot(), &id) {
                        tracing::warn!(%error, request = %id, "answered, but its local record remains");
                        break Outcome::Answered(receipt);
                    }
                    let unanswered = retried
                        || error.is_transport()
                        || store.snapshot().pending.contains_key(&id);
                    if !unanswered {
                        break Outcome::NotSent(error);
                    }
                    tracing::warn!(%error, request = %id, "no reply yet; following its receipt");
                    attempts.stall();
                }
                Err(join) => {
                    tracing::error!(%join, request = %id, "send attempt stopped");
                    attempts.stall();
                }
            },
            Some(()) = attempts.link.retries.recv() => {
                retried = true;
                running.spawn(store.submit(attempts.command(store, &command)));
            }
            () = tokio::time::sleep_until(next_lookup) => {
                if let Some(receipt) = look_up(store, &id).await {
                    if is_accepted(&receipt) {
                        retire_pending(store);
                    }
                    break released(store, &id, Box::new(receipt)).await;
                }
                pause = (pause * 2).min(MAX_LOOKUP_PAUSE);
                next_lookup = Instant::now() + pause;
            }
            Ok(()) = changes.changed() => {}
        }
    };
    running.detach_all();
    settled
}

/// Seals the body before the message is decided on; a retry starts a stuck upload over.
async fn send(store: &AkortStore, message: &MessageRequest, attempts: &mut Attempts) -> Outcome {
    let prepared = loop {
        tokio::select! {
            prepared = message.prepare(store) => break prepared,
            Some(()) = attempts.link.retries.recv() => {}
        }
    };
    match prepared {
        Ok(command) => settle(store, command, attempts).await,
        Err(error) => Outcome::NotSent(error),
    }
}

pub(super) async fn settle_one(store: AkortStore, followed: Followed, link: Link) -> Outcome {
    let mut attempts = Attempts::new(link, None);
    match followed {
        Followed::Command(command) => settle(&store, *command, &mut attempts).await,
        Followed::Message(message) => send(&store, &message, &mut attempts).await,
    }
}

/// Applies the route switch, then sends the message; returns only once both outcomes are certain.
pub(super) async fn deliver(
    store: AkortStore,
    switch: Option<RouteSwitch>,
    message: MessageRequest,
    fence: Option<TurnFence>,
    link: Link,
) -> Delivered {
    let mut attempts = Attempts::new(link, fence);
    let switched = switch.is_some();
    if let Some(switch) = switch {
        match settle(&store, switch.command(&store), &mut attempts).await {
            Outcome::Answered(receipt) if is_accepted(&receipt) => {}
            outcome => {
                return Delivered {
                    outcome,
                    switched: false,
                    queued: false,
                };
            }
        }
    }
    let outcome = send(&store, &message, &mut attempts).await;
    Delivered {
        outcome,
        switched,
        queued: attempts.queued,
    }
}
