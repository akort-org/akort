//! Sending, queueing, steering and stopping thread turns.

use akort_client::{AkortStore, Command, Rpc};
use gpui::Context;

use super::{
    AgentTarget, DesktopSession, ReceiptOutcome, StagedHandoff, agent, classify_receipt,
    to_proto_context_policy,
};
use crate::v1;

struct StagedSendRequest {
    label: &'static str,
    agent_id: String,
    thread_id: String,
    expected_draft: String,
    handoff: StagedHandoff,
}

impl DesktopSession {
    fn dispatch_send_with_staged_handoff(
        &mut self,
        req: StagedSendRequest,
        send_fn: impl FnOnce(AkortStore) -> Rpc<v1::Receipt> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let StagedSendRequest {
            label,
            agent_id,
            thread_id,
            expected_draft,
            handoff,
        } = req;
        let store = self.store.clone();
        let agent_for_rpc = agent_id.clone();
        let route = handoff.target_route.clone();
        let policy = to_proto_context_policy(handoff.context_mode);
        let account_opt = (!handoff.account_key.is_empty()).then(|| handoff.account_key.clone());
        let rpc: Rpc<v1::Receipt> = Box::pin(async move {
            let route_receipt = store
                .set_agent_route(
                    &agent_for_rpc,
                    route,
                    policy,
                    v1::RouteApplyTiming::Immediate,
                    account_opt,
                )
                .await?;
            match classify_receipt("switch route", &route_receipt) {
                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {}
                ReceiptOutcome::Rejected(_) | ReceiptOutcome::Failed(_) => {
                    return Ok(route_receipt);
                }
            }
            send_fn(store).await
        });
        let display_label = handoff.display_label.clone();
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt(label, &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            session.clear_thread_draft_if_unchanged(
                                &thread_id,
                                &expected_draft,
                                cx,
                            );
                            session.push_info_toast(
                                format!("Switched to {display_label} and sent"),
                                None,
                                cx,
                            );
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            session.staged_handoffs.entry(agent_id).or_insert(handoff);
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            session.push_error_toast(message, None, cx);
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("{label}: {error}");
                        session.staged_handoffs.entry(agent_id).or_insert(handoff);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("{label}: {join}");
                        session.staged_handoffs.entry(agent_id).or_insert(handoff);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn send_or_queue_for_target(
        &mut self,
        target: &AgentTarget,
        text: String,
        cx: &mut Context<Self>,
    ) {
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let thread_id = target.thread_id.clone();
        let expected_draft = self.expected_draft_snapshot(&thread_id, &text);
        if let Some(handoff) = self.take_local_staged_handoff(&target.agent_id) {
            let thread_for_rpc = thread_id.clone();
            let text_for_rpc = trimmed;
            self.dispatch_send_with_staged_handoff(
                StagedSendRequest {
                    label: "send",
                    agent_id: target.agent_id.clone(),
                    thread_id,
                    expected_draft,
                    handoff,
                },
                move |store| store.enter_message(&thread_for_rpc, &text_for_rpc),
                cx,
            );
            return;
        }
        let rpc = self.store.enter_message(&thread_id, &trimmed);
        self.run_receipt_with_toast("send", rpc, None, cx, move |session, _receipt, cx| {
            session.clear_thread_draft_if_unchanged(&thread_id, &expected_draft, cx);
        });
    }

    pub fn steer_queue_item(
        &mut self,
        target: &AgentTarget,
        item_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(turn) = self.current_turn(&target.thread_id) else {
            self.fail("steer: no active turn", cx);
            self.push_error_toast("steer: no active turn", None, cx);
            return;
        };
        let method = if self.composer_steer_native {
            v1::SteerMethod::SendNow
        } else {
            v1::SteerMethod::SafeRestart
        };
        let rpc = self.store.steer_agent(
            &target.agent_id,
            &turn,
            method,
            None,
            Some(item_id.to_owned()),
        );
        self.run_receipt_with_toast(
            "steer queued item",
            rpc,
            Some("Promoted queued item to steer"),
            cx,
            |_, _, _| {},
        );
    }

    /// Enter: sends when the target is idle with no backlog, otherwise queues. Text clears only on a receipt.
    pub fn send_or_queue_draft(&mut self, cx: &mut Context<Self>) {
        let raw_draft = self.composer_draft.clone();
        let text = raw_draft.trim().to_owned();
        let Some(thread) = self.coordinator_thread_id() else {
            return self.fail("send: no Coordinator thread", cx);
        };
        if text.is_empty() {
            return;
        }
        if let Some(agent_id) = self.coordinator_agent_id()
            && let Some(handoff) = self.take_local_staged_handoff(&agent_id)
        {
            let thread_for_rpc = thread.clone();
            let text_for_rpc = text;
            self.dispatch_send_with_staged_handoff(
                StagedSendRequest {
                    label: "send",
                    agent_id,
                    thread_id: thread,
                    expected_draft: raw_draft,
                    handoff,
                },
                move |store| store.enter_message(&thread_for_rpc, &text_for_rpc),
                cx,
            );
            return;
        }
        let rpc = self.store.enter_message(&thread, &text);
        self.run_receipt("send", rpc, cx, move |session, _receipt, cx| {
            session.clear_thread_draft_if_unchanged(&thread, &raw_draft, cx);
        });
    }

    /// Explicit Steer on the current turn; a stale turn is rejected and the draft is preserved.
    pub fn steer_now(&mut self, cx: &mut Context<Self>) {
        let raw_draft = self.composer_draft.clone();
        let text = raw_draft.trim().to_owned();
        let Some(agent_id) = self.composer_target_agent_id() else {
            return self.fail("steer: no target agent", cx);
        };
        let Some(turn) = self
            .agent(&agent_id)
            .and_then(|a| self.current_turn(&a.thread_id))
        else {
            return self.fail("steer: no active turn", cx);
        };
        let method = if self.composer_steer_native {
            v1::SteerMethod::SendNow
        } else {
            v1::SteerMethod::SafeRestart
        };
        let body = (!text.is_empty()).then_some(text);
        let rpc = self.store.steer_agent(&agent_id, &turn, method, body, None);
        let coord_thread = self.coordinator_thread_id();
        self.run_receipt("steer", rpc, cx, move |session, _receipt, cx| {
            if let Some(coord) = coord_thread {
                session.clear_thread_draft_if_unchanged(&coord, &raw_draft, cx);
            } else if session.composer_draft == raw_draft {
                session.composer_draft.clear();
            }
        });
    }

    pub fn queue_thread(&mut self, target: &AgentTarget, text: String, cx: &mut Context<Self>) {
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let thread_id = target.thread_id.clone();
        let expected_draft = self.expected_draft_snapshot(&thread_id, &text);
        let rpc = self.store.enter_message(&thread_id, &trimmed);
        self.run_receipt("queue", rpc, cx, move |session, _receipt, cx| {
            session.clear_thread_draft_if_unchanged(&thread_id, &expected_draft, cx);
        });
    }

    pub fn steer_thread(&mut self, target: &AgentTarget, text: String, cx: &mut Context<Self>) {
        let trimmed = text.trim().to_owned();
        let thread_id = target.thread_id.clone();
        let expected_draft = self.expected_draft_snapshot(&thread_id, &text);
        let Some(turn) = self.current_turn(&thread_id) else {
            return self.fail("steer: no active turn", cx);
        };
        let method = if self.composer_steer_native {
            v1::SteerMethod::SendNow
        } else {
            v1::SteerMethod::SafeRestart
        };
        let body = (!trimmed.is_empty()).then_some(trimmed);
        let rpc = self
            .store
            .steer_agent(&target.agent_id, &turn, method, body, None);
        self.run_receipt("steer", rpc, cx, move |session, _receipt, cx| {
            session.clear_thread_draft_if_unchanged(&thread_id, &expected_draft, cx);
        });
    }

    pub fn stop_thread(
        &mut self,
        target: &AgentTarget,
        stop_subtree: bool,
        cx: &mut Context<Self>,
    ) {
        if stop_subtree {
            let agent_ref = self.agent(&target.agent_id).and_then(|a| a.r#ref.clone());
            let request = agent::build_stop_subtree_request(&self.store, target, agent_ref);
            let rpc = self.store.submit(Command::StopSubtree(request));
            self.run_receipt("stop subtree", rpc, cx, |_, _, _| {});
            return;
        }
        let turn = self.current_turn(&target.thread_id).unwrap_or_default();
        let rpc = self.store.stop_agent(&target.agent_id, &turn);
        self.run_receipt("stop", rpc, cx, |_, _, _| {});
    }

    // ---- Remediation artifact upload & rich send -------------------------

    /// Uploads raw artifact bytes for a view to attach; upload responses never enter the snapshot.
    pub fn upload_artifact(
        &self,
        media_type: &str,
        filename: &str,
        data: Vec<u8>,
        thread_id: Option<String>,
        mission_id: Option<String>,
    ) -> Rpc<v1::UploadArtifactResponse> {
        self.store
            .upload_artifact(media_type, filename, data, thread_id, mission_id)
    }

    pub fn send_with_attachments(
        &mut self,
        thread_id: &str,
        message_ref: v1::Ref,
        attachment_refs: Vec<v1::Ref>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self
            .store
            .send_with_attachments(thread_id, message_ref, attachment_refs);
        self.run_receipt("send with attachments", rpc, cx, |_, _, _| {});
    }

    pub fn send_message_with_attachments(
        &mut self,
        thread_id: &str,
        text: &str,
        attachment_refs: Vec<v1::Ref>,
        cx: &mut Context<Self>,
    ) {
        let trimmed = text.trim().to_owned();
        if trimmed.is_empty() && attachment_refs.is_empty() {
            return;
        }
        let thread = thread_id.to_owned();
        let expected_draft = self.expected_draft_snapshot(thread_id, text);
        if let Some(agent_id) = self.agent_id_for_thread(thread_id)
            && let Some(handoff) = self.take_local_staged_handoff(&agent_id)
        {
            let thread_for_rpc = thread.clone();
            let text_for_rpc = trimmed;
            self.dispatch_send_with_staged_handoff(
                StagedSendRequest {
                    label: "send with attachments",
                    agent_id,
                    thread_id: thread,
                    expected_draft,
                    handoff,
                },
                move |store| {
                    store.send_message_with_attachments(
                        &thread_for_rpc,
                        &text_for_rpc,
                        attachment_refs,
                    )
                },
                cx,
            );
            return;
        }
        let rpc = self
            .store
            .send_message_with_attachments(thread_id, &trimmed, attachment_refs);
        self.run_receipt("send with attachments", rpc, cx, move |session, _, cx| {
            session.clear_thread_draft_if_unchanged(&thread, &expected_draft, cx);
        });
    }
}
