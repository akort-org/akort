//! Requests that are followed until they are answered: a timer only changes what the screen says.

use akort_client::Command;
use gpui::{App, Context};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinError;

use super::super::{AgentTarget, DesktopSession, ReceiptOutcome, classify_receipt};
use super::request::{self, Delivery, MessageRequest};
use super::settlement::{self, Link, Outcome};
use crate::v1;

/// Repeats one unanswered request under its own ID.
#[derive(Debug, Clone)]
#[doc(hidden)]
pub struct Retry(UnboundedSender<()>);

impl Retry {
    /// False when nothing follows the request any more.
    #[doc(hidden)]
    pub fn send(&self) -> bool {
        self.0.send(()).is_ok()
    }
}

/// A request outside a composer; its client request ID is fixed when it is built.
#[doc(hidden)]
pub enum Followed {
    Command(Box<Command>),
    Message(Box<MessageRequest>),
}

impl Followed {
    /// Steers `turn_id` when there is one, otherwise sends or queues.
    #[doc(hidden)]
    pub fn message(
        target: &AgentTarget,
        body: String,
        steer: Option<(String, v1::SteerMethod)>,
    ) -> Self {
        let delivery = match steer {
            Some((turn_id, method)) => Delivery::OnTurn { turn_id, method },
            None => Delivery::send_or_queue(),
        };
        Self::Message(Box::new(MessageRequest {
            id: akort_proto::new_request_id(),
            thread_id: target.thread_id.clone(),
            body,
            delivery,
        }))
    }
}

impl DesktopSession {
    /// Meta of a new command on plan node `node_id`, reviewed at `structural_revision`.
    #[doc(hidden)]
    pub fn node_request_meta(&self, node_id: &str, structural_revision: u64) -> v1::CommandMeta {
        let target = v1::Target {
            environment_id: self.store.scope().environment_id.clone(),
            node_id: Some(node_id.to_owned()),
            entity_id: Some(node_id.to_owned()),
            ..Default::default()
        };
        let id = akort_proto::new_request_id();
        v1::CommandMeta {
            expected_revision: structural_revision,
            ..request::meta(&self.store, &id, target)
        }
    }

    /// Runs `work` and calls `on_waiting` while its outcome is open, then `on_done` once.
    pub(super) fn follow<T, F>(
        &self,
        work: impl FnOnce(Link) -> F,
        on_waiting: impl Fn(&mut App) + Clone + 'static,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<T, JoinError>, &mut Context<Self>) + 'static,
    ) -> Retry
    where
        T: Send + 'static,
        F: Future<Output = T> + Send + 'static,
    {
        let (retry, retries) = unbounded_channel();
        let (stalled, stall) = oneshot::channel();
        let handle = self.rt.spawn(work(Link {
            retries,
            stalled: Some(stalled),
        }));
        let mark = || {
            let on_waiting = on_waiting.clone();
            move |_: &mut Self, cx: &mut Context<Self>| on_waiting(cx)
        };
        let notices = [
            self.notice_when_late(mark(), cx),
            self.notice_after(async move { stall.await.is_ok() }, mark(), cx),
        ];
        cx.spawn(async move |this, cx| {
            let done = handle.await;
            drop(notices);
            this.update(cx, |session, cx| {
                on_done(session, done, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
        Retry(retry)
    }

    /// Follows one request; `on_done` gets the host's answer, and is the only release of its guard.
    #[doc(hidden)]
    pub fn follow_request(
        &self,
        action: &'static str,
        followed: Followed,
        on_waiting: impl Fn(&mut App) + Clone + 'static,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) -> Retry {
        let store = self.store.clone();
        let work = move |link| settlement::settle_one(store, followed, link);
        self.follow(work, on_waiting, cx, move |session, done, cx| {
            let result = match done {
                Ok(Outcome::Answered(receipt)) => match classify_receipt(action, &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => Ok(()),
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        Err(message)
                    }
                },
                Ok(Outcome::NotSent(error)) => Err(format!("{action}: {error}")),
                Err(join) => {
                    // The request may have been sent, so its guard stays.
                    tracing::error!(%join, action, "request stopped without an outcome");
                    session.push_error_toast(format!("{action}: {join}"), None, cx);
                    return;
                }
            };
            if let Err(reason) = &result {
                tracing::warn!(%reason, action, "request not accepted");
            }
            on_done(session, result, cx);
        })
    }
}
