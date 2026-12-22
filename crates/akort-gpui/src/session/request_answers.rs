//! Answers to owner requests: one in flight per request, and a refusal its card can show.

use std::collections::HashMap;

use akort_client::{AkortStore, Rpc};
use gpui::Context;

use super::DesktopSession;
use super::chat_ux::bounded_receipt;
use crate::v1;

#[derive(Debug)]
enum AnswerState {
    Waiting,
    /// Accepted at this revision; the request stays listed until its resolution arrives.
    Accepted(u64),
    Refused(String),
}

#[derive(Debug, Default)]
pub(super) struct RequestAnswers(HashMap<String, AnswerState>);

impl DesktopSession {
    fn request_revision(&self, request_id: &str) -> u64 {
        let request = self.snapshot.requests.get(request_id);
        request
            .and_then(|r| r.r#ref.as_ref())
            .map_or(0, |r| r.revision)
    }

    /// True from the submit until the request resolves or its answer is refused.
    pub fn is_answering(&self, request_id: &str) -> bool {
        match self.request_answers.0.get(request_id) {
            Some(AnswerState::Waiting) => true,
            Some(AnswerState::Accepted(revision)) => self.request_revision(request_id) == *revision,
            Some(AnswerState::Refused(_)) | None => false,
        }
    }

    /// Why the last answer to this request was refused, until it is answered again.
    pub fn answer_error(&self, request_id: &str) -> Option<&str> {
        match self.request_answers.0.get(request_id)? {
            AnswerState::Refused(reason) => Some(reason),
            AnswerState::Waiting | AnswerState::Accepted(_) => None,
        }
    }

    fn submit_answer(
        &mut self,
        label: &'static str,
        request_id: &str,
        send: impl FnOnce(&AkortStore) -> Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
        on_accepted: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        if self.is_answering(request_id) {
            return;
        }
        let id = request_id.to_owned();
        let revision = self.request_revision(request_id);
        self.request_answers
            .0
            .insert(id.clone(), AnswerState::Waiting);
        cx.notify();
        let rpc: Rpc<v1::Receipt> = Box::pin(bounded_receipt(send(&self.store)));
        self.run_receipt_with_result(label, rpc, cx, move |session, result, cx| {
            let state = match result {
                Ok(_) => {
                    on_accepted(session, cx);
                    AnswerState::Accepted(revision)
                }
                Err(reason) => {
                    session.push_error_toast(reason.clone(), None, cx);
                    AnswerState::Refused(reason)
                }
            };
            session.request_answers.0.insert(id, state);
        });
    }

    pub fn answer_request(
        &mut self,
        request_id: &str,
        answer: v1::RequestAnswer,
        cx: &mut Context<Self>,
    ) {
        self.answer_request_then(request_id, answer, cx, |_, _| {});
    }

    /// `on_accepted` is where a form drops what it sent; a refused answer never reaches it.
    pub(crate) fn answer_request_then(
        &mut self,
        request_id: &str,
        answer: v1::RequestAnswer,
        cx: &mut Context<Self>,
        on_accepted: impl FnOnce(&mut Self, &mut Context<Self>) + 'static,
    ) {
        let send = |store: &AkortStore| store.answer_request(request_id, answer);
        self.submit_answer("answer", request_id, send, cx, on_accepted);
    }

    pub fn approve_model(
        &mut self,
        request_id: &str,
        binding: v1::ModelApprovalBinding,
        cx: &mut Context<Self>,
    ) {
        let send = |store: &AkortStore| store.approve_model(request_id, binding);
        self.submit_answer("approve model", request_id, send, cx, |_, _| {});
    }

    pub fn deny_model(&mut self, request_id: &str, cx: &mut Context<Self>) {
        let send = |store: &AkortStore| store.deny_model(request_id);
        self.submit_answer("deny model", request_id, send, cx, |_, _| {});
    }

    pub fn answer_browser_origin_approval(
        &mut self,
        request_id: &str,
        decision: v1::ApprovalDecision,
        cx: &mut Context<Self>,
    ) {
        let send = |store: &AkortStore| store.answer_browser_origin_approval(request_id, decision);
        self.submit_answer("browser origin approval", request_id, send, cx, |_, _| {});
    }
}
