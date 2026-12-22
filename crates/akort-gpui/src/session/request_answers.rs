//! Answers to owner requests: one in flight per request, settled only by a receipt or the request itself.

use std::collections::HashMap;
use std::time::Duration;

use akort_client::{AkortStore, ClientError, Collection, InterestSpec, Rpc};
use gpui::Context;

use super::{DesktopSession, ReceiptOutcome, ToastKind, classify_receipt, interest_live_at_least};
use crate::v1;
use crate::v1::request_answer::Answer;
use crate::views::needs_you::{outcome_label, request_question};

/// A missing reply is reported after this long; the command itself is never given up.
const REPLY_EXPECTED: Duration = Duration::from_secs(60);

type OnAccepted = Box<dyn FnOnce(&mut DesktopSession, &mut Context<DesktopSession>)>;
type Reply = Result<Result<v1::Receipt, ClientError>, tokio::task::JoinError>;

#[derive(Clone)]
enum SentAnswer {
    Answer(v1::RequestAnswer),
    ApproveModel(v1::ModelApprovalBinding),
    DenyModel,
    BrowserOrigin(v1::ApprovalDecision),
}

impl SentAnswer {
    fn label(&self) -> &'static str {
        match self {
            Self::Answer(_) => "answer",
            Self::ApproveModel(_) => "approve model",
            Self::DenyModel => "deny model",
            Self::BrowserOrigin(_) => "browser origin approval",
        }
    }

    fn rpc(&self, store: &AkortStore, request_id: &str) -> Rpc<v1::Receipt> {
        match self {
            Self::Answer(answer) => store.answer_request(request_id, answer.clone()),
            Self::ApproveModel(binding) => store.approve_model(request_id, binding.clone()),
            Self::DenyModel => store.deny_model(request_id),
            Self::BrowserOrigin(decision) => {
                store.answer_browser_origin_approval(request_id, *decision)
            }
        }
    }

    fn answer(&self) -> Option<Answer> {
        let decision = match self {
            Self::Answer(answer) => return answer.answer.clone(),
            Self::ApproveModel(_) => v1::ApprovalDecision::AllowOnce,
            Self::DenyModel => v1::ApprovalDecision::Deny,
            Self::BrowserOrigin(decision) => *decision,
        };
        Some(Answer::Approval(decision as i32))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Sending,
    /// No reply in time; the command is still running.
    Overdue,
    /// The command ended without a known outcome; the request is being read again.
    Checking,
    /// Read again after an unknown outcome, and still open.
    StillOpen,
    /// Accepted at this request revision; its resolution has not arrived yet.
    Accepted(u64),
    Refused(String),
    Resolved(AnswerOutcome),
}

/// What became of a request whose answer was in doubt, as recorded by the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnswerOutcome {
    pub(crate) question: Option<String>,
    pub(crate) label: String,
}

/// What a card says about its last answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AnswerNotice {
    NoReply,
    /// Carries what was sent, as in "Denied".
    StillOpen(String),
    Refused(String),
}

struct TrackedAnswer {
    attempt: u64,
    revision: u64,
    sent: SentAnswer,
    phase: Phase,
    in_doubt: bool,
    on_accepted: Option<OnAccepted>,
}

#[derive(Default)]
pub(super) struct RequestAnswers {
    attempts: u64,
    by_request: HashMap<String, TrackedAnswer>,
}

impl RequestAnswers {
    fn current(&mut self, request_id: &str, attempt: u64) -> Option<&mut TrackedAnswer> {
        let tracked = self.by_request.get_mut(request_id)?;
        (tracked.attempt == attempt).then_some(tracked)
    }
}

impl DesktopSession {
    fn request_revision(&self, request_id: &str) -> u64 {
        let request = self.snapshot.requests.get(request_id);
        request
            .and_then(|r| r.r#ref.as_ref())
            .map_or(0, |r| r.revision)
    }

    /// True while an answer may still take effect, so no other one can be sent.
    pub fn is_answering(&self, request_id: &str) -> bool {
        let tracked = self.request_answers.by_request.get(request_id);
        tracked.is_some_and(|tracked| match &tracked.phase {
            Phase::Sending | Phase::Overdue | Phase::Checking => true,
            Phase::Accepted(revision) => self.request_revision(request_id) == *revision,
            Phase::StillOpen | Phase::Refused(_) | Phase::Resolved(_) => false,
        })
    }

    /// True once an unanswered command's request was read again and is still open.
    pub(crate) fn can_send_again(&self, request_id: &str) -> bool {
        let tracked = self.request_answers.by_request.get(request_id);
        tracked.is_some_and(|tracked| tracked.phase == Phase::StillOpen)
    }

    pub(crate) fn answer_notice(&self, request_id: &str) -> Option<AnswerNotice> {
        let tracked = self.request_answers.by_request.get(request_id)?;
        match &tracked.phase {
            Phase::Overdue | Phase::Checking => Some(AnswerNotice::NoReply),
            Phase::StillOpen => {
                let request = self.snapshot.requests.get(request_id)?;
                let sent = tracked.sent.answer();
                Some(AnswerNotice::StillOpen(outcome_label(
                    request,
                    sent.as_ref(),
                )))
            }
            Phase::Refused(reason) => Some(AnswerNotice::Refused(reason.clone())),
            Phase::Sending | Phase::Accepted(_) | Phase::Resolved(_) => None,
        }
    }

    /// Outcomes the user was left waiting for, oldest first, until dismissed.
    pub(crate) fn answer_outcomes(&self) -> Vec<(&str, &AnswerOutcome)> {
        let mut settled: Vec<_> = self
            .request_answers
            .by_request
            .iter()
            .filter_map(|(id, tracked)| match &tracked.phase {
                Phase::Resolved(outcome) => Some((tracked.attempt, id.as_str(), outcome)),
                _ => None,
            })
            .collect();
        settled.sort_by_key(|(attempt, _, _)| *attempt);
        settled
            .into_iter()
            .map(|(_, id, outcome)| (id, outcome))
            .collect()
    }

    pub(crate) fn dismiss_answer_outcome(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.request_answers.by_request.remove(request_id);
        cx.notify();
    }

    fn submit_answer(
        &mut self,
        request_id: &str,
        sent: SentAnswer,
        on_accepted: Option<OnAccepted>,
        cx: &mut Context<Self>,
    ) {
        if self.is_answering(request_id) {
            return;
        }
        let id = request_id.to_owned();
        self.request_answers.attempts += 1;
        let attempt = self.request_answers.attempts;
        let reply = self.rt.spawn(sent.rpc(&self.store, request_id));
        let tracked = TrackedAnswer {
            attempt,
            revision: self.request_revision(request_id),
            sent,
            phase: Phase::Sending,
            in_doubt: false,
            on_accepted,
        };
        self.request_answers.by_request.insert(id.clone(), tracked);
        cx.notify();

        let overdue_id = id.clone();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REPLY_EXPECTED).await;
            this.update(cx, |session, cx| {
                if let Some(tracked) = session.request_answers.current(&overdue_id, attempt)
                    && tracked.phase == Phase::Sending
                {
                    tracked.phase = Phase::Overdue;
                    tracked.in_doubt = true;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let reply = reply.await;
            this.update(cx, |session, cx| {
                session.receive_reply(&id, attempt, reply, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn receive_reply(
        &mut self,
        request_id: &str,
        attempt: u64,
        reply: Reply,
        cx: &mut Context<Self>,
    ) {
        let Some(tracked) = self.request_answers.current(request_id, attempt) else {
            return;
        };
        let label = tracked.sent.label();
        let settled = matches!(tracked.phase, Phase::Resolved(_));
        match known_outcome(label, reply) {
            Some(Ok(())) => {
                if !settled {
                    tracked.phase = Phase::Accepted(tracked.revision);
                }
                let on_accepted = tracked.on_accepted.take();
                self.last_error = None;
                if let Some(on_accepted) = on_accepted {
                    on_accepted(self, cx);
                }
            }
            _ if settled => {}
            Some(Err(reason)) => {
                tracked.phase = Phase::Refused(reason.clone());
                self.status_notice = None;
                self.last_error = Some(reason.clone());
                self.push_error_toast(reason, None, cx);
            }
            None => {
                tracked.phase = Phase::Checking;
                tracked.in_doubt = true;
                self.read_request_again(request_id.to_owned(), attempt, cx);
            }
        }
        self.apply_store_snapshot(self.store.snapshot(), cx);
        self.settle_resolved_answers(cx);
    }

    /// Waits for a listing taken after the unknown outcome; offline, that is the next reconnect.
    fn read_request_again(&mut self, request_id: String, attempt: u64, cx: &mut Context<Self>) {
        let interest = format!("answer-check-{attempt}");
        self.store.open_interest(InterestSpec {
            interest_id: interest.clone(),
            collection: Collection::Requests,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        });
        let live = interest.clone();
        let wait = self
            .store
            .wait_for(move |snapshot| interest_live_at_least(snapshot, &live, 0));
        let listed = self.rt.spawn(wait);
        cx.spawn(async move |this, cx| {
            let listed = listed.await;
            this.update(cx, |session, cx| {
                session.store.close_interest(&interest);
                if !matches!(listed, Ok(Ok(_))) {
                    tracing::warn!(%request_id, "request not read again; its answer stays unknown");
                    return;
                }
                session.apply_store_snapshot(session.store.snapshot(), cx);
                session.settle_resolved_answers(cx);
                session.settle_reread_request(&request_id, attempt);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn settle_reread_request(&mut self, request_id: &str, attempt: u64) {
        let listed = self.snapshot.requests.contains_key(request_id);
        let Some(tracked) = self.request_answers.current(request_id, attempt) else {
            return;
        };
        if tracked.phase == Phase::Checking {
            tracked.phase = if listed {
                Phase::StillOpen
            } else {
                Phase::Resolved(AnswerOutcome {
                    question: None,
                    label: "This request is no longer open".to_owned(),
                })
            };
        }
    }

    /// Closes every tracked answer whose request now carries a resolution, and says what it was.
    pub(super) fn settle_resolved_answers(&mut self, cx: &mut Context<Self>) {
        let resolved: Vec<_> = self
            .request_answers
            .by_request
            .iter()
            .filter(|(_, tracked)| !matches!(tracked.phase, Phase::Resolved(_)))
            .filter_map(|(id, tracked)| {
                let request = self.snapshot.requests.get(id)?;
                let resolution = request.resolution.as_ref()?;
                let recorded = resolution.answer.as_ref().and_then(|a| a.answer.as_ref());
                let label = outcome_label(request, recorded);
                let as_sent = label == outcome_label(request, tracked.sent.answer().as_ref());
                let question = request_question(request);
                Some((id.clone(), as_sent, AnswerOutcome { question, label }))
            })
            .collect();
        for (id, as_sent, outcome) in resolved {
            let Some(tracked) = self.request_answers.by_request.get_mut(&id) else {
                continue;
            };
            let quiet = as_sent && !tracked.in_doubt;
            let on_accepted = as_sent.then(|| tracked.on_accepted.take()).flatten();
            tracked.phase = Phase::Resolved(outcome.clone());
            if quiet {
                self.request_answers.by_request.remove(&id);
            } else {
                let detail = outcome.question.map(Into::into);
                self.push_toast(ToastKind::Info, outcome.label, detail, None, None, None, cx);
            }
            if let Some(on_accepted) = on_accepted {
                on_accepted(self, cx);
            }
            cx.notify();
        }
    }

    /// Repeats an answer whose request was confirmed to be still open.
    pub(crate) fn send_answer_again(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if !self.can_send_again(request_id) {
            return;
        }
        if let Some(tracked) = self.request_answers.by_request.remove(request_id) {
            self.submit_answer(request_id, tracked.sent, tracked.on_accepted, cx);
        }
    }

    pub fn answer_request(
        &mut self,
        request_id: &str,
        answer: v1::RequestAnswer,
        cx: &mut Context<Self>,
    ) {
        self.submit_answer(request_id, SentAnswer::Answer(answer), None, cx);
    }

    /// `on_accepted` is where a form drops what it sent; no other outcome reaches it.
    pub(crate) fn answer_request_then(
        &mut self,
        request_id: &str,
        answer: v1::RequestAnswer,
        cx: &mut Context<Self>,
        on_accepted: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let on_accepted = Some(Box::new(on_accepted) as OnAccepted);
        self.submit_answer(request_id, SentAnswer::Answer(answer), on_accepted, cx);
    }

    pub fn approve_model(
        &mut self,
        request_id: &str,
        binding: v1::ModelApprovalBinding,
        cx: &mut Context<Self>,
    ) {
        self.submit_answer(request_id, SentAnswer::ApproveModel(binding), None, cx);
    }

    pub fn deny_model(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.submit_answer(request_id, SentAnswer::DenyModel, None, cx);
    }

    pub fn answer_browser_origin_approval(
        &mut self,
        request_id: &str,
        decision: v1::ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        self.submit_answer(request_id, SentAnswer::BrowserOrigin(decision), None, cx);
    }
}

/// Accepted or refused by a receipt; `None` when nothing proves what happened to the command.
fn known_outcome(label: &'static str, reply: Reply) -> Option<Result<(), String>> {
    let receipt = match reply {
        Ok(Ok(receipt)) => receipt,
        Ok(Err(error)) => {
            tracing::warn!(%error, action = label, "no receipt; outcome unknown");
            return None;
        }
        Err(error) => {
            tracing::warn!(%error, action = label, "command task ended; outcome unknown");
            return None;
        }
    };
    let phase = receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok());
    if phase.is_none() {
        tracing::warn!(action = label, "receipt without a phase; outcome unknown");
        return None;
    }
    Some(match classify_receipt(label, &receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => Ok(()),
        ReceiptOutcome::Rejected(reason) | ReceiptOutcome::Failed(reason) => {
            tracing::warn!(%reason, action = label, "receipt rejected");
            Err(reason)
        }
    })
}
