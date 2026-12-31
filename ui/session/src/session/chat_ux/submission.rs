//! The one send path of every composer: one submission per thread, held until its request is answered.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use akort_client::SendOptions;
use gpui::{App, Context, Global};
use tokio::task::JoinError;

use super::super::{
    AgentTarget, DesktopSession, ReceiptOutcome, StagedHandoff, classify_receipt, failures::Failure,
};
use super::follow::Retry;
use super::request::{Delivery, MessageRequest, RouteSwitch};
use super::saving::ComposedMessage;
use super::settlement::{self, Delivered, Outcome};
use crate::composer::delivery::{self, TurnState};
use crate::v1;

struct InFlightRequest {
    message_id: String,
    retry: Retry,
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

/// Links the claimed `thread_id` to the request just launched for it.
fn track(thread_id: &str, request: InFlightRequest, cx: &App) {
    if let Some(threads) = cx.try_global::<ThreadsInFlight>()
        && let Some(entry) = threads.0.borrow_mut().get_mut(thread_id)
    {
        *entry = Some(request);
    }
}

/// Whether `message_id` is the request in flight of `thread_id` and its outcome is open.
pub(super) fn is_awaiting_reply(thread_id: &str, message_id: &str, cx: &App) -> bool {
    cx.try_global::<ThreadsInFlight>().is_some_and(|threads| {
        matches!(
            threads.0.borrow().get(thread_id),
            Some(Some(request)) if request.awaiting_reply && request.message_id == message_id
        )
    })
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
#[doc(hidden)]
pub enum SubmissionStatus {
    Sending,
    /// The outcome is open; only a retry of the same request is allowed.
    AwaitingReply,
}

impl SubmissionStatus {
    #[doc(hidden)]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Sending => "Sending message…",
            Self::AwaitingReply => delivery::AWAITING_REPLY,
        }
    }
}

/// One send of a thread, held until its outcome is certain.
pub(crate) struct ComposerSubmission {
    guard: SubmissionGuard,
    pub(crate) request_id: String,
    /// Set for a command without a message: the draft it is, which goes once the host accepted it.
    clears: Option<u64>,
    /// The turn a Restart or Steer of this message acts on.
    turn: TurnState,
    was_running: bool,
    selection: Option<delivery::DeliverySelection>,
}

impl ComposerSubmission {
    pub(crate) fn thread_id(&self) -> &str {
        &self.guard.thread_id
    }

    /// The composer keeps its command until that is accepted, and for good if it changed since `generation`.
    pub(super) fn clearing(mut self, generation: u64) -> Self {
        self.clears = Some(generation);
        self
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

/// Names the turn a Steer or Restart acts on, so the host refuses it once that turn is over.
fn delivery_for(turn: &TurnState, mut options: SendOptions) -> Delivery {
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
        (Some(_), Some(turn)) => {
            options.expected_turn_id = Some(turn.turn_id.clone());
            Delivery::Send(options)
        }
        _ => Delivery::Send(options),
    }
}

/// Classifies a settled submission; stale-turn refusals are expected and not logged.
fn classify_submission_outcome(
    step: &'static str,
    outcome: Outcome,
) -> (Result<v1::Receipt, String>, bool) {
    match outcome {
        Outcome::Answered(receipt) if is_stale_turn(&receipt) => (
            Err("The turn changed, so your message was not sent".to_owned()),
            false,
        ),
        Outcome::Answered(receipt) => match classify_receipt(step, &receipt) {
            ReceiptOutcome::Accepted | ReceiptOutcome::Completed => (Ok(*receipt), true),
            ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                (Err(message), true)
            }
        },
        Outcome::NotSent(error) => (Err(format!("{step}: {error}")), true),
    }
}

/// The host refused the message because its turn was over; it did nothing, so a new send is safe.
fn is_stale_turn(receipt: &v1::Receipt) -> bool {
    receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
        && receipt
            .issue
            .as_ref()
            .is_some_and(|issue| issue.code == Some(v1::IssueCode::StaleTurn as i32))
}

/// What a message whose turn was over really did, read from the receipt of whichever attempt won.
fn turn_over_notice(receipt: &v1::Receipt, mode: Option<v1::SendDeliveryMode>) -> &'static str {
    let result = receipt.result.as_ref().map(|result| result.kind.as_str());
    match (result, mode) {
        (Some("queue" | "queue_item"), _) => "The turn changed — message queued instead",
        (_, Some(v1::SendDeliveryMode::Restart)) => "Your message had already restarted the turn",
        _ => "Your message had already reached the turn",
    }
}

impl DesktopSession {
    pub fn is_submitting(&self, thread_id: &str, cx: &App) -> bool {
        is_submitting(thread_id, cx)
    }

    #[doc(hidden)]
    pub fn submission_status(&self, thread_id: &str, cx: &App) -> Option<SubmissionStatus> {
        let threads = cx.try_global::<ThreadsInFlight>()?.0.borrow();
        let request = threads.get(thread_id)?.as_ref();
        Some(if request.is_some_and(|request| request.awaiting_reply) {
            SubmissionStatus::AwaitingReply
        } else {
            SubmissionStatus::Sending
        })
    }

    /// Repeats the unanswered request of `thread_id` under its own ID; false when there is none.
    #[doc(hidden)]
    pub fn retry_unanswered(&mut self, thread_id: &str, cx: &mut Context<Self>) -> bool {
        if self.submission_status(thread_id, cx) != Some(SubmissionStatus::AwaitingReply) {
            return false;
        }
        let retry = {
            let threads = cx.global::<ThreadsInFlight>().0.borrow();
            let Some(Some(request)) = threads.get(thread_id) else {
                return false;
            };
            request.retry.clone()
        };
        if retry.send() {
            self.push_info_toast("Trying the same message again…", None, cx);
        } else {
            self.push_error_toast(
                "This message cannot be followed any more",
                Some("Restart Akort to check whether it arrived".into()),
                cx,
            );
        }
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
        self.report_failure(Failure::input(reason), cx);
        self.push_info_toast(
            reason,
            Some("Your message is still in the composer".into()),
            cx,
        );
    }

    /// Claims `thread_id` for one send; while an earlier one is unanswered, that one is retried.
    pub(crate) fn begin_submission(
        &mut self,
        thread_id: &str,
        cx: &mut Context<Self>,
    ) -> Option<ComposerSubmission> {
        if self.retry_unanswered(thread_id, cx) {
            return None;
        }
        // A message on its way back would otherwise be saved twice, in the draft and as sent.
        if self.draft_book.is_moving(thread_id) && !is_submitting(thread_id, cx) {
            self.push_info_toast("Still putting a message back…", None, cx);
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
            request_id: akort_proto::new_request_id(),
            clears: None,
            turn: self.restart_turn(thread_id),
            was_running: self.is_thread_running(thread_id),
            selection,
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
    #[doc(hidden)]
    pub fn submit_pane_draft(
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
        let Some(submission) = self.begin_submission(thread_id, cx) else {
            return;
        };
        self.show_as_draft(thread_id, text, cx);
        let message = ComposedMessage::text_only(self.thread_draft(thread_id), body.clone());
        self.save_then_send(
            submission,
            message,
            cx,
            move |session, submission, _, cx| {
                session.launch_pane_message(submission, body, turn_id, cx);
            },
        );
    }

    fn launch_pane_message(
        &mut self,
        submission: ComposerSubmission,
        body: String,
        turn_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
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
                delivery: Delivery::send_or_queue(),
                handoff: self.take_handoff_for(submission.thread_id()),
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
        let message_id = submission.request_id.clone();
        let switch = handoff.as_ref().map(|(agent_id, handoff)| RouteSwitch {
            id: akort_proto::new_request_id(),
            agent_id: agent_id.clone(),
            handoff: handoff.clone(),
        });
        // Seen here first, a changed turn queues the message; the host refuses one that slips past.
        let send_mode = match &delivery {
            Delivery::Send(options) => options.delivery_mode.filter(|m| delivery::acts_on_turn(*m)),
            Delivery::OnTurn { .. } | Delivery::ClearContext => None,
        };
        let fence = submission
            .turn
            .known()
            .filter(|_| send_mode.is_some())
            .map(|turn| self.turns.fence(turn, &thread_id, submission.was_running));
        let message = MessageRequest {
            id: message_id.clone(),
            thread_id: thread_id.clone(),
            body,
            delivery,
        };
        let store = self.store.clone();
        let (waiting_thread, waiting_id) = (thread_id.clone(), message_id.clone());
        let retry = self.follow(
            move |link| settlement::deliver(store, switch, message, fence, link),
            move |cx| mark_awaiting_reply(&waiting_thread, &waiting_id, cx),
            cx,
            move |session, delivered, cx| {
                let accepted =
                    session.finish_submission(submission, label, handoff, send_mode, delivered, cx);
                if let Some(notice) = accepted_notice.filter(|_| accepted) {
                    session.push_info_toast(notice, None, cx);
                }
            },
        );
        let request = InFlightRequest {
            message_id,
            retry,
            awaiting_reply: false,
        };
        track(&thread_id, request, cx);
    }

    /// Settles draft, attachments, selection and staged handoff from the one outcome; true when accepted.
    fn finish_submission(
        &mut self,
        submission: ComposerSubmission,
        label: &'static str,
        handoff: Option<(String, StagedHandoff)>,
        send_mode: Option<v1::SendDeliveryMode>,
        delivered: Result<Delivered, JoinError>,
        cx: &mut Context<Self>,
    ) -> bool {
        let Delivered {
            outcome,
            switched,
            queued,
        } = match delivered {
            Ok(delivered) => delivered,
            Err(join) => {
                // The request may have been sent, so nothing may release the thread to a second one.
                mark_awaiting_reply(submission.thread_id(), &submission.request_id, cx);
                std::mem::forget(submission);
                tracing::error!(%join, action = label, "submission stopped without an outcome");
                self.report_unsent(format!("{label}: {join}"), None, true, cx);
                return false;
            }
        };
        let step = if handoff.is_some() && !switched {
            "switch route"
        } else {
            label
        };
        let (outcome, log_failure) = classify_submission_outcome(step, outcome);
        match outcome {
            Ok(receipt) => {
                self.clear_last_error();
                self.accept_submission(submission, &receipt, cx);
                if queued {
                    self.push_info_toast(turn_over_notice(&receipt, send_mode), None, cx);
                }
                if let Some((_, handoff)) = handoff {
                    let title = format!("Switched to {} and sent", handoff.display_label);
                    self.push_info_toast(title, None, cx);
                }
                true
            }
            Err(message) => {
                tracing::warn!(reason = %message, action = step, "message not accepted");
                self.fail_outgoing(&submission.request_id, &message, cx);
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
                self.report_unsent(message, detail, log_failure, cx);
                false
            }
        }
    }

    fn report_unsent(
        &mut self,
        message: String,
        detail: Option<String>,
        log: bool,
        cx: &mut Context<Self>,
    ) {
        let mut failure = Failure::action(message, detail);
        failure.log = log;
        self.report_failure(failure, cx);
    }

    #[cfg(test)]
    pub(in crate::session) fn report_submission_receipt(
        &mut self,
        step: &'static str,
        receipt: v1::Receipt,
        cx: &mut Context<Self>,
    ) {
        let (outcome, log) =
            classify_submission_outcome(step, Outcome::Answered(Box::new(receipt)));
        if let Err(message) = outcome {
            self.report_unsent(message, None, log, cx);
        }
    }

    fn accept_submission(
        &mut self,
        submission: ComposerSubmission,
        receipt: &v1::Receipt,
        cx: &mut Context<Self>,
    ) {
        let thread_id = submission.thread_id();
        if let Some(selection) = &submission.selection {
            delivery::consume_selection(thread_id, selection, cx);
        }
        if let Some(generation) = submission.clears {
            self.clear_accepted_command(thread_id, generation, cx);
        }
        self.accept_outgoing(&submission.request_id, receipt.clone(), cx);
    }

    /// Ends a send whose attachments could not be uploaded; the message was never sent.
    pub(crate) fn abandon_submission(
        &mut self,
        submission: ComposerSubmission,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        self.fail_outgoing(&submission.request_id, reason, cx);
    }
}
