use akort_client::{Rpc, SendOptions};
use gpui::Context;

use super::{
    DesktopSession, ReceiptOutcome, StagedHandoff, classify_receipt, to_proto_context_policy,
};
use crate::theme::AgentState;
use crate::v1;
use crate::views::{agent_chat, coordinator};

fn apply_composer_accept(
    session: &mut DesktopSession,
    thread_id: &str,
    expected_draft: Option<&str>,
    submitted_citations: &[v1::MessageCitation],
    cx: &mut Context<DesktopSession>,
) {
    session.inline_steer_armed = false;
    if let Some(expected) = expected_draft {
        session.clear_thread_draft_if_unchanged(thread_id, expected, cx);
        agent_chat::clear_composer_inputs_if_unchanged(thread_id, expected, cx);
        coordinator::clear_coordinator_inputs_if_unchanged(thread_id, expected, cx);
    }
    agent_chat::citations::remove_matching_citations(thread_id, submitted_citations, cx);
}

impl DesktopSession {
    pub fn agent_for_thread(&self, thread_id: &str) -> Option<&v1::Agent> {
        self.agent_id_for_thread(thread_id)
            .and_then(|id| self.agent(&id))
    }

    pub fn is_thread_running(&self, thread_id: &str) -> bool {
        self.agent_for_thread(thread_id).and_then(Self::agent_state) == Some(AgentState::Running)
    }

    pub fn steer_delivery_mode(&self) -> v1::SendDeliveryMode {
        if self.composer_steer_native {
            v1::SendDeliveryMode::Steer
        } else {
            v1::SendDeliveryMode::Restart
        }
    }

    pub fn send_message_with_ux(
        &mut self,
        thread_id: String,
        body: String,
        options: SendOptions,
        cx: &mut Context<Self>,
    ) {
        self.send_message_with_ux_accepted(thread_id, body, options, None, Vec::new(), cx);
    }

    pub fn send_message_with_ux_accepted(
        &mut self,
        thread_id: String,
        body: String,
        options: SendOptions,
        expected_draft: Option<String>,
        submitted_citations: Vec<v1::MessageCitation>,
        cx: &mut Context<Self>,
    ) {
        let trimmed = body.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let expected_draft =
            expected_draft.unwrap_or_else(|| self.expected_draft_snapshot(&thread_id, &body));
        if let Some(agent_id) = self.agent_id_for_thread(&thread_id)
            && let Some(handoff) = self.take_local_staged_handoff(&agent_id)
        {
            self.dispatch_ux_send_with_staged_handoff(
                agent_id,
                thread_id,
                trimmed,
                options,
                expected_draft,
                submitted_citations,
                handoff,
                cx,
            );
            return;
        }
        let rpc = self
            .store
            .send_message_with_options(&thread_id, &trimmed, options);
        self.run_receipt_with_toast("send", rpc, None, cx, move |session, _receipt, cx| {
            apply_composer_accept(
                session,
                &thread_id,
                Some(&expected_draft),
                &submitted_citations,
                cx,
            );
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_ux_send_with_staged_handoff(
        &mut self,
        agent_id: String,
        thread_id: String,
        trimmed: String,
        options: SendOptions,
        expected_draft: String,
        submitted_citations: Vec<v1::MessageCitation>,
        handoff: StagedHandoff,
        cx: &mut Context<Self>,
    ) {
        let store = self.store.clone();
        let agent_for_rpc = agent_id.clone();
        let thread_for_rpc = thread_id.clone();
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
            store
                .send_message_with_options(&thread_for_rpc, &trimmed, options)
                .await
        });
        let display_label = handoff.display_label.clone();
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            let _ = this.update(cx, |session, cx| {
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt("send", &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            apply_composer_accept(
                                session,
                                &thread_id,
                                Some(&expected_draft),
                                &submitted_citations,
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
                        let message = format!("send: {error}");
                        session.staged_handoffs.entry(agent_id).or_insert(handoff);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("send: {join}");
                        session.staged_handoffs.entry(agent_id).or_insert(handoff);
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn clear_context_for_thread(&mut self, thread_id: String, cx: &mut Context<Self>) {
        self.clear_context_for_thread_with_draft(thread_id, None, cx);
    }

    pub fn clear_context_for_thread_with_draft(
        &mut self,
        thread_id: String,
        expected_draft: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let rpc = self.store.clear_context(&thread_id);
        self.run_receipt_with_toast(
            "clear context",
            rpc,
            Some(akort_proto::CONTEXT_CLEARED_MARKER_LABEL),
            cx,
            move |session, _receipt, cx| {
                apply_composer_accept(session, &thread_id, expected_draft.as_deref(), &[], cx);
            },
        );
    }

    pub fn regenerate_mission_title(&mut self, mission_id: String, cx: &mut Context<Self>) {
        let rpc = self.store.regenerate_mission_title(&mission_id);
        self.run_receipt_with_toast(
            "regenerate title",
            rpc,
            Some("Title regenerated"),
            cx,
            |_, _, _| {},
        );
    }

    pub fn rename_mission(&mut self, mission_id: String, title: String, cx: &mut Context<Self>) {
        let trimmed = title.trim().to_owned();
        if trimmed.is_empty() {
            self.fail("rename mission: title cannot be empty", cx);
            self.push_error_toast("Mission title cannot be empty", None, cx);
            return;
        }
        let expected_rev = self
            .snapshot
            .missions
            .get(&mission_id)
            .and_then(|m| m.r#ref.as_ref())
            .map(|r| r.revision);
        let rpc = self
            .store
            .rename_mission(&mission_id, &trimmed, expected_rev);
        self.run_receipt_with_toast(
            "rename mission",
            rpc,
            Some("Title updated"),
            cx,
            |_, _, _| {},
        );
    }
}
