//! The one send path of every composer: one submission per thread, held until its request is answered.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use akort_client::SendOptions;
use gpui::{App, Context, Global, Task};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinError;

use super::super::{AgentTarget, DesktopSession, ReceiptOutcome, StagedHandoff, classify_receipt};
use super::request::{Delivery, MessageRequest, RouteSwitch};
use super::settlement::{self, Delivered, Link, Outcome, Replay};
use crate::v1;
use crate::views::agent_chat::delivery::{self, ActiveTurn, TurnState};
use crate::views::{agent_chat, coordinator};

/// After this the composer says it still waits and offers a retry; the request itself never expires.
pub(super) const REPLY_NOTICE_AFTER: Duration = Duration::from_secs(60);

struct InFlightRequest {
    message_id: String,
    replays: UnboundedSender<Replay>,
    /// The turn an unfenced Restart or Steer is meant for; the host cannot check it.
    unfenced_turn: Option<ActiveTurn>,
    awaiting_reply: bool,
}

/// Threads with a submission; the request is `None` while its attachments upload.
#[derive(Default)]
struct ThreadsInFlight(Rc<RefCell<HashMap<String, Option<InFlightRequest>>>>);

impl Global for ThreadsInFlight {}

/// Held while `thread_id` has a submission; dropping it is the only release, whatever the outcome.
pub(super) struct SubmissionGuard {
    thread_id: String,
    in_flight: Rc<RefCell<HashMap<String, Option<InFlightRequest>>>>,
}

impl SubmissionGuard {
    pub(super) fn acquire(thread_id: &str, cx: &mut App) -> Option<Self> {
        let in_flight = Rc::clone(&cx.default_global::<ThreadsInFlight>().0);
        if in_flight.borrow().contains_key(thread_id) {
            return None;
        }
        in_flight.borrow_mut().insert(thread_id.to_owned(), None);
        Some(Self {
            thread_id: thread_id.to_owned(),
            in_flight,
        })
    }

    fn track(&self, request: InFlightRequest) {
        self.in_flight
            .borrow_mut()
            .insert(self.thread_id.clone(), Some(request));
    }
}

impl Drop for SubmissionGuard {
    fn drop(&mut self) {
        self.in_flight.borrow_mut().remove(&self.thread_id);
    }
}

pub(super) fn is_submitting(thread_id: &str, cx: &App) -> bool {
    cx.try_global::<ThreadsInFlight>()
        .is_some_and(|threads| threads.0.borrow().contains_key(thread_id))
}

fn mark_awaiting_reply(thread_id: &str, message_id: &str, cx: &App) {
    if let Some(threads) = cx.try_global::<ThreadsInFlight>()
        && let Some(Some(request)) = threads.0.borrow_mut().get_mut(thread_id)
        && request.message_id == message_id
    {
        request.awaiting_reply = true;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubmissionStatus {
    Sending,
    /// The outcome is open; only a retry of the same request is allowed.
    AwaitingReply,
}

impl SubmissionStatus {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Sending => "Sending message…",
            Self::AwaitingReply => delivery::AWAITING_REPLY,
        }
    }
}

/// What one send took from the composer; only its accepted receipt clears it.
pub(crate) struct ComposerSubmission {
    guard: SubmissionGuard,
    draft: String,
    /// The turn a Restart or Steer of this message acts on.
    turn: TurnState,
    was_running: bool,
    selection: Option<delivery::DeliverySelection>,
    pub(crate) citations: Vec<v1::MessageCitation>,
    pub(crate) attachment_ids: Vec<String>,
}

impl ComposerSubmission {
    pub(crate) fn thread_id(&self) -> &str {
        &self.guard.thread_id
    }
}

pub(super) struct Outgoing {
    pub(super) label: &'static str,
    pub(super) body: String,
    pub(super) delivery: Delivery,
    /// Agent and staged route change to apply before the message.
    pub(super) handoff: Option<(String, StagedHandoff)>,
    pub(super) accepted_notice: Option<&'static str>,
}

/// Steer and Restart name their turn whenever the host's fenced request can carry the whole message.
fn delivery_for(turn: &TurnState, options: SendOptions) -> Delivery {
    let method = match options.delivery_mode {
        Some(v1::SendDeliveryMode::Steer) => Some(v1::SteerMethod::SendNow),
        Some(v1::SendDeliveryMode::Restart) => Some(v1::SteerMethod::SafeRestart),
        _ => None,
    };
    let is_plain = options.citations.is_empty()
        && options.attachment_refs.is_empty()
        && !options.fresh_context;
    match (method, turn.known()) {
        (Some(method), Some(turn)) if is_plain => Delivery::OnTurn {
            turn_id: turn.turn_id.clone(),
            method,
        },
        _ => Delivery::Send(options),
    }
}

impl DesktopSession {
    pub fn is_submitting(&self, thread_id: &str, cx: &App) -> bool {
        is_submitting(thread_id, cx)
    }

    pub(crate) fn submission_status(&self, thread_id: &str, cx: &App) -> Option<SubmissionStatus> {
        let threads = cx.try_global::<ThreadsInFlight>()?.0.borrow();
        let request = threads.get(thread_id)?.as_ref();
        Some(if request.is_some_and(|request| request.awaiting_reply) {
            SubmissionStatus::AwaitingReply
        } else {
            SubmissionStatus::Sending
        })
    }

    /// Repeats the unanswered request of `thread_id` under its own ID; false when there is none.
    pub(crate) fn retry_unanswered(&mut self, thread_id: &str, cx: &mut Context<Self>) -> bool {
        if self.submission_status(thread_id, cx) != Some(SubmissionStatus::AwaitingReply) {
            return false;
        }
        let now = self.restart_turn(thread_id);
        let sent = {
            let threads = cx.global::<ThreadsInFlight>().0.borrow();
            let Some(Some(request)) = threads.get(thread_id) else {
                return false;
            };
            let turn = request.unfenced_turn.as_ref();
            let replay = if turn.is_some_and(|turn| now.known() != Some(turn)) {
                Replay::Queued
            } else {
                Replay::Same
            };
            request.replays.send(replay).map(|()| replay)
        };
        match sent {
            Ok(Replay::Same) => self.push_info_toast("Trying the same message again…", None, cx),
            Ok(Replay::Queued) => self.push_info_toast(
                "Trying the same message again…",
                Some("The turn changed, so it is queued if it never arrived".into()),
                cx,
            ),
            Err(_) => self.push_error_toast(
                "This message cannot be followed any more",
                Some("Restart Akort to check whether it arrived".into()),
                cx,
            ),
        };
        true
    }

    /// Refuses `mode` when it needs a turn that is not known; the draft stays.
    pub(crate) fn refuse_blocked_mode(
        &mut self,
        thread_id: &str,
        mode: v1::SendDeliveryMode,
        cx: &mut Context<Self>,
    ) -> bool {
        let turn = if mode == v1::SendDeliveryMode::Restart {
            self.restart_turn(thread_id)
        } else {
            self.turn_state(thread_id)
        };
        let Some(reason) = turn.block(mode) else {
            return false;
        };
        self.refuse_steer(reason, cx);
        true
    }

    fn refuse_steer(&mut self, reason: &'static str, cx: &mut Context<Self>) {
        self.fail(reason, cx);
        self.push_info_toast(
            reason,
            Some("Your message is still in the composer".into()),
            cx,
        );
    }

    /// Claims `thread_id` for one send of `draft`; while an earlier one is unanswered, that one is retried.
    pub(crate) fn begin_submission(
        &mut self,
        thread_id: &str,
        draft: String,
        cx: &mut Context<Self>,
    ) -> Option<ComposerSubmission> {
        if self.retry_unanswered(thread_id, cx) {
            return None;
        }
        let Some(guard) = SubmissionGuard::acquire(thread_id, cx) else {
            self.push_info_toast("Still sending the previous message…", None, cx);
            return None;
        };
        cx.notify();
        let selection = delivery::current_selection(thread_id, &self.turn_state(thread_id), cx);
        Some(ComposerSubmission {
            guard,
            draft,
            turn: self.restart_turn(thread_id),
            was_running: self.is_thread_running(thread_id),
            selection,
            citations: Vec::new(),
            attachment_ids: Vec::new(),
        })
    }

    /// `mode`, unless it acts on a turn that is no longer exactly the one the submission was made for.
    pub(crate) fn mode_at_dispatch(
        &mut self,
        submission: &ComposerSubmission,
        mode: v1::SendDeliveryMode,
        cx: &mut Context<Self>,
    ) -> v1::SendDeliveryMode {
        use v1::SendDeliveryMode as Mode;
        if !delivery::acts_on_turn(mode) {
            return mode;
        }
        let thread_id = submission.thread_id();
        let is_running = self.is_thread_running(thread_id);
        let now = self.restart_turn(thread_id);
        if now.known().is_some() && now == submission.turn && is_running == submission.was_running {
            return mode;
        }
        let (fallback, notice) = match now {
            TurnState::Idle if submission.turn == TurnState::Idle => return Mode::Auto,
            TurnState::Loading => (
                Mode::Queue,
                "The turn cannot be confirmed — message queued instead",
            ),
            _ if !is_running => (Mode::Auto, "The turn ended — message sent normally"),
            _ => (Mode::Queue, "The turn changed — message queued instead"),
        };
        self.push_info_toast(notice, None, cx);
        fallback
    }

    /// Sends `body` with a locally staged route switch applied first, if there is one.
    pub(crate) fn dispatch_submission(
        &mut self,
        submission: ComposerSubmission,
        body: String,
        mut options: SendOptions,
        cx: &mut Context<Self>,
    ) {
        if let Some(mode) = options.delivery_mode {
            options.delivery_mode = Some(self.mode_at_dispatch(&submission, mode, cx));
        }
        let label = if options.attachment_refs.is_empty() {
            "send"
        } else {
            "send with attachments"
        };
        let outgoing = Outgoing {
            label,
            body,
            delivery: delivery_for(&submission.turn, options),
            handoff: self.take_handoff_for(submission.thread_id()),
            accepted_notice: None,
        };
        self.launch_submission(submission, outgoing, cx);
    }

    fn take_handoff_for(&mut self, thread_id: &str) -> Option<(String, StagedHandoff)> {
        let agent_id = self.agent_id_for_thread(thread_id)?;
        let handoff = self.take_local_staged_handoff(&agent_id)?;
        Some((agent_id, handoff))
    }

    /// Sends or steers a grid pane's draft; panes show no mode control, so the shortcut alone decides.
    pub(crate) fn submit_pane_draft(
        &mut self,
        target: &AgentTarget,
        text: &str,
        steer: bool,
        cx: &mut Context<Self>,
    ) {
        let thread_id = target.thread_id.as_str();
        let body = text.trim().to_owned();
        if body.is_empty() || self.retry_unanswered(thread_id, cx) {
            return;
        }
        let turn_id = if steer {
            if let Some(reason) = self.pane_steer_block(&target.agent_id, thread_id) {
                return self.refuse_steer(reason, cx);
            }
            self.known_turn(thread_id)
        } else {
            None
        };
        let draft = self.expected_draft_snapshot(thread_id, text);
        let Some(submission) = self.begin_submission(thread_id, draft, cx) else {
            return;
        };
        let outgoing = match turn_id {
            Some(turn_id) => Outgoing {
                label: "steer",
                body,
                delivery: Delivery::OnTurn {
                    turn_id,
                    method: if self.composer_steer_native {
                        v1::SteerMethod::SendNow
                    } else {
                        v1::SteerMethod::SafeRestart
                    },
                },
                handoff: None,
                accepted_notice: None,
            },
            None => Outgoing {
                label: "send",
                body,
                delivery: Delivery::Send(SendOptions {
                    delivery_mode: Some(v1::SendDeliveryMode::Auto),
                    ..Default::default()
                }),
                handoff: self.take_handoff_for(thread_id),
                accepted_notice: None,
            },
        };
        self.launch_submission(submission, outgoing, cx);
    }

    /// Hands the request to the runtime and holds `submission` until its outcome is certain.
    pub(super) fn launch_submission(
        &mut self,
        submission: ComposerSubmission,
        outgoing: Outgoing,
        cx: &mut Context<Self>,
    ) {
        let Outgoing {
            label,
            body,
            delivery,
            handoff,
            accepted_notice,
        } = outgoing;
        let thread_id = submission.thread_id().to_owned();
        let message_id = akort_proto::new_request_id();
        let switch = handoff.as_ref().map(|(agent_id, handoff)| RouteSwitch {
            id: akort_proto::new_request_id(),
            agent_id: agent_id.clone(),
            handoff: handoff.clone(),
        });
        let unfenced_turn = match &delivery {
            Delivery::Send(options)
                if options.delivery_mode.is_some_and(delivery::acts_on_turn) =>
            {
                submission.turn.known().cloned()
            }
            _ => None,
        };
        let (replays, requests) = unbounded_channel();
        submission.guard.track(InFlightRequest {
            message_id: message_id.clone(),
            replays,
            unfenced_turn,
            awaiting_reply: false,
        });
        let message = MessageRequest {
            id: message_id.clone(),
            thread_id: thread_id.clone(),
            body,
            delivery,
        };
        let (stalled, stall) = oneshot::channel();
        let link = Link {
            requests,
            stalled: Some(stalled),
        };
        let request = settlement::deliver(self.store.clone(), switch, message, link);
        let handle = self.rt.spawn(request);
        let timer = cx.background_executor().timer(REPLY_NOTICE_AFTER);
        let notices = [
            self.notice_after(
                async move {
                    timer.await;
                    true
                },
                &thread_id,
                &message_id,
                cx,
            ),
            self.notice_after(
                async move { stall.await.is_ok() },
                &thread_id,
                &message_id,
                cx,
            ),
        ];
        cx.spawn(async move |this, cx| {
            let delivered = handle.await;
            drop(notices);
            this.update(cx, |session, cx| {
                let accepted = session.finish_submission(submission, label, handoff, delivered, cx);
                if let Some(notice) = accepted_notice.filter(|_| accepted) {
                    session.push_info_toast(notice, None, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Says that the request still has no reply, once `due` resolves to true.
    fn notice_after(
        &self,
        due: impl Future<Output = bool> + 'static,
        thread_id: &str,
        message_id: &str,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        let (thread_id, message_id) = (thread_id.to_owned(), message_id.to_owned());
        cx.spawn(async move |this, cx| {
            if due.await {
                this.update(cx, |_, cx| {
                    mark_awaiting_reply(&thread_id, &message_id, cx);
                    cx.notify();
                })
                .ok();
            }
        })
    }

    /// Settles draft, attachments, selection and staged handoff from the one outcome; true when accepted.
    fn finish_submission(
        &mut self,
        submission: ComposerSubmission,
        label: &'static str,
        handoff: Option<(String, StagedHandoff)>,
        delivered: Result<Delivered, JoinError>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Delivered { settled, switched } = match delivered {
            Ok(delivered) => delivered,
            Err(join) => {
                // The request may have been sent, so nothing may release the thread to a second one.
                std::mem::forget(submission);
                tracing::error!(%join, action = label, "submission stopped without an outcome");
                self.report_unsent(format!("{label}: {join}"), None, cx);
                return false;
            }
        };
        let step = if handoff.is_some() && !switched {
            "switch route"
        } else {
            label
        };
        let outcome = match settled {
            Outcome::Answered(receipt) => match classify_receipt(step, &receipt) {
                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => Ok(()),
                ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => Err(message),
            },
            Outcome::NotSent(error) => Err(format!("{step}: {error}")),
        };
        match outcome {
            Ok(()) => {
                self.last_error = None;
                self.accept_submission(submission, cx);
                if let Some((_, handoff)) = handoff {
                    let title = format!("Switched to {} and sent", handoff.display_label);
                    self.push_info_toast(title, None, cx);
                }
                true
            }
            Err(message) => {
                tracing::warn!(reason = %message, action = step, "message not accepted");
                drop(submission);
                let detail = match handoff {
                    Some((_, handoff)) if switched => Some(format!(
                        "Switched to {}, but the message was not sent",
                        handoff.display_label
                    )),
                    Some((agent_id, handoff)) => {
                        self.staged_handoffs.entry(agent_id).or_insert(handoff);
                        None
                    }
                    None => None,
                };
                self.report_unsent(message, detail, cx);
                false
            }
        }
    }

    fn report_unsent(&mut self, message: String, detail: Option<String>, cx: &mut Context<Self>) {
        self.fail(message.clone(), cx);
        self.push_error_toast(message, detail.map(Into::into), cx);
    }

    fn accept_submission(&mut self, submission: ComposerSubmission, cx: &mut Context<Self>) {
        let thread_id = submission.thread_id();
        if let Some(selection) = &submission.selection {
            delivery::consume_selection(thread_id, selection, cx);
        }
        if self.clear_thread_draft_if_unchanged(thread_id, &submission.draft, cx) {
            agent_chat::clear_composer_inputs(thread_id, &submission.draft, cx);
            coordinator::clear_coordinator_inputs(thread_id, &submission.draft, cx);
        }
        agent_chat::citations::remove_matching_citations(thread_id, &submission.citations, cx);
        agent_chat::discard_sent_attachments(thread_id, &submission.attachment_ids, cx);
    }
}
