//! Answers to owner requests: one in flight per request, settled only by a receipt or the host's own row.

mod host;

use std::collections::HashMap;

use akort_client::{ClientError, Command};
use gpui::{Context, Task};

use super::{DesktopSession, ReceiptOutcome, ToastKind, classify_receipt, failures::Failure};
use crate::request_text::{outcome_label, request_question};
use crate::v1;
use crate::v1::request_answer::Answer;
use host::{HostReading, HostReceipt, read_answer};

type OnAccepted = Box<dyn FnOnce(&mut DesktopSession, &mut Context<DesktopSession>)>;
type Reply = Result<Result<v1::Receipt, ClientError>, tokio::task::JoinError>;

#[derive(Clone)]
pub(super) enum SentAnswer {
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

    fn command(&self, meta: v1::CommandMeta, request_id: &str) -> Result<Command, ClientError> {
        let meta = Some(meta);
        match self {
            Self::Answer(answer) => Ok(Command::AnswerRequest(v1::AnswerRequestRequest {
                meta,
                request_id: request_id.to_owned(),
                answer: Some(answer.clone()),
            })),
            Self::ApproveModel(binding) => {
                Command::approve_model(meta, request_id, binding.clone())
            }
            Self::DenyModel => Command::deny_model(meta, request_id),
            Self::BrowserOrigin(decision) => {
                Command::answer_browser_origin_approval(meta, request_id, *decision)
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
    /// The host is being asked what became of it.
    Checking,
    /// The host could not be asked, or did not say; it can be asked again.
    Unconfirmed,
    /// The host returned the request as still open, and never committed the command.
    StillOpen,
    Refused(String),
    Resolved(AnswerOutcome),
}

/// What became of a request whose answer was in doubt, as recorded by the backend.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct AnswerOutcome {
    #[doc(hidden)]
    pub question: Option<String>,
    #[doc(hidden)]
    pub label: String,
}

/// What a card says about its last answer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub enum AnswerNotice {
    NoReply,
    /// Carries what was sent, as in "Denied".
    StillOpen(String),
    Refused(String),
}

struct TrackedAnswer {
    attempt: u64,
    command_id: String,
    /// The command returned without an outcome, so nothing more will come from it.
    ended: bool,
    /// Numbers the latest question to the host; answers to earlier ones are ignored.
    check: u64,
    sent: SentAnswer,
    phase: Phase,
    in_doubt: bool,
    on_accepted: Option<OnAccepted>,
    _late_notice: Task<()>,
}

#[derive(Default)]
pub(super) struct RequestAnswers {
    attempts: u64,
    by_request: HashMap<String, TrackedAnswer>,
    /// Rows known to be newer than the cached ones, until the cache catches up.
    host_rows: HashMap<String, v1::OwnerRequest>,
    /// The environment subscription last seen; every reconnect starts a new generation of it.
    link_generation: u64,
}

/// Counts every mutable access to `T`, so that a cache can tell that nothing changed.
#[derive(Default)]
pub(super) struct Counted<T> {
    value: T,
    accesses: u64,
}

impl<T> std::ops::Deref for Counted<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T> std::ops::DerefMut for Counted<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.accesses += 1;
        &mut self.value
    }
}

fn revision(request: &v1::OwnerRequest) -> u64 {
    request.r#ref.as_ref().map_or(0, |r| r.revision)
}

impl RequestAnswers {
    fn current(&mut self, request_id: &str, attempt: u64) -> Option<&mut TrackedAnswer> {
        let tracked = self.by_request.get_mut(request_id)?;
        (tracked.attempt == attempt).then_some(tracked)
    }
}

impl DesktopSession {
    /// Rises whenever what is known about answers, or about requests beyond the snapshot, may have changed.
    pub fn answers_revision(&self) -> u64 {
        self.request_answers.accesses
    }

    /// The newest version of a request this session has seen, cached or read from the host.
    fn known_request(&self, request_id: &str) -> Option<&v1::OwnerRequest> {
        let read = self.request_answers.host_rows.get(request_id);
        read.or_else(|| self.snapshot.requests.get(request_id))
    }

    /// Replaces cached open rows the host is known to have changed, and drops the resolved ones.
    pub(super) fn open_requests_at_host(&self) -> Vec<&v1::OwnerRequest> {
        let cached = self.snapshot.open_requests().into_iter();
        cached
            .map(|request| {
                let id = request.r#ref.as_ref().map_or("", |r| r.id.as_str());
                self.request_answers.host_rows.get(id).unwrap_or(request)
            })
            .filter(|request| request.resolution.is_none())
            .collect()
    }

    /// How many requests the store still has open, but the host is known to have settled.
    #[doc(hidden)]
    pub fn requests_settled_at_host(&self) -> usize {
        let is_open = |id| {
            let cached = self.snapshot.requests.get(id);
            cached.is_some_and(|request| request.resolution.is_none())
        };
        let read = self.request_answers.host_rows.iter();
        read.filter(|(id, row)| row.resolution.is_some() && is_open(id.as_str()))
            .count()
    }

    pub(super) fn keep_host_row(&mut self, request_id: &str, row: v1::OwnerRequest) {
        let is_news = self.known_request(request_id).is_none_or(|known| {
            revision(&row) > revision(known)
                || row.resolution.is_some() && known.resolution.is_none()
        });
        if is_news {
            self.request_answers
                .host_rows
                .insert(request_id.to_owned(), row);
        }
    }

    /// An accepted receipt settles the request even before, or without, a newer row.
    pub(super) fn record_accepted(
        &mut self,
        request_id: &str,
        sent: &SentAnswer,
        receipt: &v1::Receipt,
    ) {
        let Some(mut row) = self.known_request(request_id).cloned() else {
            return;
        };
        if row.resolution.is_some() {
            return;
        }
        let result = receipt.result.as_ref().filter(|r| r.id == request_id);
        let next = result.map_or(revision(&row) + 1, |r| r.revision);
        if let Some(row_ref) = row.r#ref.as_mut() {
            row_ref.revision = next;
        }
        row.resolution = Some(v1::RequestResolution {
            answer: Some(v1::RequestAnswer {
                answer: sent.answer(),
            }),
            ..Default::default()
        });
        self.keep_host_row(request_id, row);
    }

    /// True while an answer may still take effect, so no other one can be sent.
    pub fn is_answering(&self, request_id: &str) -> bool {
        let tracked = self.request_answers.by_request.get(request_id);
        tracked.is_some_and(|tracked| match &tracked.phase {
            Phase::Sending | Phase::Overdue | Phase::Checking | Phase::Unconfirmed => true,
            Phase::StillOpen | Phase::Refused(_) | Phase::Resolved(_) => false,
        })
    }

    /// True once the host returned the request as open and holds no receipt for the answer.
    #[doc(hidden)]
    pub fn can_send_again(&self, request_id: &str) -> bool {
        let tracked = self.request_answers.by_request.get(request_id);
        tracked.is_some_and(|tracked| tracked.phase == Phase::StillOpen)
    }

    /// True when only the user or a reconnect can move this answer on.
    #[doc(hidden)]
    pub fn can_check_again(&self, request_id: &str) -> bool {
        let tracked = self.request_answers.by_request.get(request_id);
        tracked.is_some_and(|tracked| matches!(tracked.phase, Phase::Overdue | Phase::Unconfirmed))
    }

    #[doc(hidden)]
    pub fn answer_notice(&self, request_id: &str) -> Option<AnswerNotice> {
        let tracked = self.request_answers.by_request.get(request_id)?;
        match &tracked.phase {
            Phase::Overdue | Phase::Checking | Phase::Unconfirmed => Some(AnswerNotice::NoReply),
            Phase::StillOpen => {
                let request = self.known_request(request_id)?;
                let sent = tracked.sent.answer();
                Some(AnswerNotice::StillOpen(outcome_label(
                    request,
                    sent.as_ref(),
                )))
            }
            Phase::Refused(reason) => Some(AnswerNotice::Refused(reason.clone())),
            Phase::Sending | Phase::Resolved(_) => None,
        }
    }

    /// Outcomes the user was left waiting for, oldest first, until dismissed.
    #[doc(hidden)]
    pub fn answer_outcomes(&self) -> Vec<(&str, &AnswerOutcome)> {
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

    #[doc(hidden)]
    pub fn dismiss_answer_outcome(&mut self, request_id: &str, cx: &mut Context<Self>) {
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
        let command_id = akort_proto::new_request_id();
        let meta = v1::CommandMeta {
            client_request_id: command_id.clone(),
            target: Some(v1::Target {
                environment_id: self.store.scope().environment_id.clone(),
                entity_id: Some(id.clone()),
                ..Default::default()
            }),
            expected_revision: self.known_request(request_id).map_or(0, revision),
            device_id: self.store.scope().device_id.clone(),
        };
        let command = match sent.command(meta, request_id) {
            Ok(command) => command,
            Err(error) => {
                let reason = format!("{}: {error}", sent.label());
                self.report_failure(Failure::input(reason).with_toast(), cx);
                return;
            }
        };
        let reply = self.rt.spawn(self.store.submit(command));
        let late_id = id.clone();
        let late_notice = self.notice_when_late(
            move |session, _| {
                if let Some(tracked) = session.request_answers.current(&late_id, attempt)
                    && tracked.phase == Phase::Sending
                {
                    tracked.phase = Phase::Overdue;
                    tracked.in_doubt = true;
                }
            },
            cx,
        );
        let tracked = TrackedAnswer {
            attempt,
            command_id,
            ended: false,
            check: 0,
            sent,
            phase: Phase::Sending,
            in_doubt: false,
            on_accepted,
            _late_notice: late_notice,
        };
        self.request_answers.by_request.insert(id.clone(), tracked);
        cx.notify();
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
        tracked.ended = true;
        let settled = matches!(tracked.phase, Phase::Resolved(_));
        match known_outcome(tracked.sent.label(), reply) {
            Some(outcome) => self.take_receipt(request_id, attempt, outcome, cx),
            None if settled => {}
            None => {
                tracked.in_doubt = true;
                self.ask_host(request_id, attempt, cx);
            }
        }
        self.apply_store_snapshot(self.store.snapshot(), cx);
        self.settle_resolved_answers(cx);
    }

    fn take_receipt(
        &mut self,
        request_id: &str,
        attempt: u64,
        outcome: Result<v1::Receipt, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(tracked) = self.request_answers.current(request_id, attempt) else {
            return;
        };
        match outcome {
            Ok(receipt) => {
                let (sent, on_accepted) = (tracked.sent.clone(), tracked.on_accepted.take());
                self.last_error = None;
                self.record_accepted(request_id, &sent, &receipt);
                if self.known_request(request_id).is_none() {
                    self.request_answers.by_request.remove(request_id);
                }
                if let Some(on_accepted) = on_accepted {
                    on_accepted(self, cx);
                }
            }
            Err(_) if matches!(tracked.phase, Phase::Resolved(_)) => {}
            Err(reason) => {
                tracked.phase = Phase::Refused(reason.clone());
                self.report_failure(Failure::action(reason, None), cx);
            }
        }
    }

    #[doc(hidden)]
    pub fn check_answer_again(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if self.can_check_again(request_id)
            && let Some(tracked) = self.request_answers.by_request.get(request_id)
        {
            self.ask_host(request_id, tracked.attempt, cx);
        }
    }

    fn ask_host(&mut self, request_id: &str, attempt: u64, cx: &mut Context<Self>) {
        let Some(tracked) = self.request_answers.current(request_id, attempt) else {
            return;
        };
        tracked.phase = Phase::Checking;
        tracked.check += 1;
        let check = tracked.check;
        let id = request_id.to_owned();
        let reading = read_answer(self.store.clone(), tracked.command_id.clone(), id.clone());
        let reading = self.rt.spawn(reading);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let reading = reading.await;
            this.update(cx, |session, cx| {
                let current = session.request_answers.current(&id, attempt);
                if current.is_none_or(|tracked| tracked.check != check) {
                    return;
                }
                match reading {
                    Ok(reading) => session.take_reading(&id, attempt, reading, cx),
                    Err(error) => {
                        tracing::warn!(%error, "host check ended; the answer stays unknown");
                        session.leave_unconfirmed(&id, attempt);
                    }
                }
                session.settle_resolved_answers(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The command may still arrive unless it ended, so only then is an open request open to answers.
    fn take_reading(
        &mut self,
        request_id: &str,
        attempt: u64,
        reading: HostReading,
        cx: &mut Context<Self>,
    ) {
        let resolved = reading.request.as_ref().map(|row| row.resolution.is_some());
        if let Some(row) = reading.request {
            self.keep_host_row(request_id, row);
        }
        self.leave_unconfirmed(request_id, attempt);
        let Some(tracked) = self.request_answers.current(request_id, attempt) else {
            return;
        };
        let outcome = match reading.receipt {
            HostReceipt::Found(receipt) => known_outcome(tracked.sent.label(), Ok(Ok(*receipt))),
            HostReceipt::Absent => {
                if tracked.ended && resolved == Some(false) {
                    tracked.phase = Phase::StillOpen;
                }
                None
            }
            HostReceipt::Unread => None,
        };
        match outcome {
            Some(Err(_)) if resolved == Some(true) => {}
            Some(outcome) => self.take_receipt(request_id, attempt, outcome, cx),
            None => {}
        }
    }

    fn leave_unconfirmed(&mut self, request_id: &str, attempt: u64) {
        if let Some(tracked) = self.request_answers.current(request_id, attempt)
            && tracked.phase == Phase::Checking
        {
            tracked.phase = if tracked.ended {
                Phase::Unconfirmed
            } else {
                Phase::Overdue
            };
        }
    }

    fn drop_caught_up_rows(&mut self, cx: &mut Context<Self>) {
        let cached = &self.snapshot.requests;
        let is_newer = |id: &String, row: &v1::OwnerRequest| {
            cached.get(id).is_none_or(|cached| {
                cached.resolution.is_none() && revision(cached) < revision(row)
            })
        };
        let rows = &self.request_answers.host_rows;
        if rows.iter().all(|(id, row)| is_newer(id, row)) {
            return;
        }
        self.request_answers
            .host_rows
            .retain(|id, row| is_newer(id, row));
        cx.notify();
    }

    /// Asks again about every unconfirmed answer once the host is reachable again.
    fn recheck_after_reconnect(&mut self, cx: &mut Context<Self>) {
        let link = self.snapshot.interest("environment");
        let generation = link.map_or(0, |interest| interest.generation);
        let seen = self.request_answers.link_generation;
        if generation != seen {
            self.request_answers.link_generation = generation;
        }
        if generation <= seen {
            return;
        }
        let tracked = self.request_answers.by_request.iter();
        let waiting: Vec<_> = tracked
            .filter(|(_, tracked)| tracked.phase == Phase::Unconfirmed)
            .map(|(id, tracked)| (id.clone(), tracked.attempt))
            .collect();
        for (id, attempt) in waiting {
            self.ask_host(&id, attempt, cx);
        }
    }

    /// Closes every tracked answer whose request now carries a resolution, and says what it was.
    pub(super) fn settle_resolved_answers(&mut self, cx: &mut Context<Self>) {
        self.drop_caught_up_rows(cx);
        self.recheck_after_reconnect(cx);
        let resolved: Vec<_> = self
            .request_answers
            .by_request
            .iter()
            .filter(|(_, tracked)| !matches!(tracked.phase, Phase::Resolved(_)))
            .filter_map(|(id, tracked)| {
                let request = self.known_request(id)?;
                let resolution = request.resolution.as_ref()?;
                let recorded = resolution.answer.as_ref().and_then(|a| a.answer.as_ref());
                let label = outcome_label(request, recorded);
                let as_sent = recorded == tracked.sent.answer().as_ref();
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
    #[doc(hidden)]
    pub fn send_answer_again(&mut self, request_id: &str, cx: &mut Context<Self>) {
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
    #[doc(hidden)]
    pub fn answer_request_then(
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
fn known_outcome(label: &'static str, reply: Reply) -> Option<Result<v1::Receipt, String>> {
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
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => Ok(receipt),
        ReceiptOutcome::Rejected(reason) | ReceiptOutcome::Failed(reason) => {
            tracing::warn!(%reason, action = label, "receipt rejected");
            Err(reason)
        }
    })
}
