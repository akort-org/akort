//! Switching an agent's route: staged, backend-queued and applied handoffs, and switching back.

use gpui::Context;

use super::{
    DesktopSession, HandoffTiming, ReceiptOutcome, StagedHandoff, ToastUndoAction,
    classify_receipt, format_receipt_issue, to_proto_apply_timing, to_proto_context_policy,
};
use crate::v1;
use akort_ui_kit::theme::AgentState;

impl DesktopSession {
    pub(super) fn reconcile_backend_queued_handoffs(&mut self, cx: &mut Context<Self>) {
        let mut settled = Vec::new();
        for (agent_id, command_id) in &self.backend_queued_handoffs {
            let Some(receipt) = self.snapshot.receipts.get(command_id) else {
                continue;
            };
            let phase = receipt
                .phase
                .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok());
            match phase {
                Some(v1::ReceiptPhase::Completed) => {
                    settled.push((agent_id.clone(), Ok(())));
                }
                Some(v1::ReceiptPhase::Rejected) => {
                    let detail = if receipt.issue.is_some() {
                        format_receipt_issue("Queued route switch", receipt)
                    } else {
                        "Queued route switch was rejected".to_owned()
                    };
                    settled.push((agent_id.clone(), Err(detail)));
                }
                Some(v1::ReceiptPhase::Failed) => {
                    let detail = if receipt.issue.is_some() {
                        format_receipt_issue("Queued route switch", receipt)
                    } else {
                        "Queued route switch failed".to_owned()
                    };
                    settled.push((agent_id.clone(), Err(detail)));
                }
                Some(v1::ReceiptPhase::Accepted) | None => {}
            }
        }
        if !settled.is_empty() {
            cx.notify();
        }
        settled.sort_by(|a, b| a.0.cmp(&b.0));
        for (agent_id, outcome) in settled {
            self.backend_queued_handoffs.remove(&agent_id);
            let staged = self.staged_handoffs.remove(&agent_id);
            match outcome {
                Ok(()) => {
                    let title = match staged.as_ref().map(|h| h.display_label.as_str()) {
                        Some(label) if !label.is_empty() => format!("Switched route to {label}"),
                        _ => "Switched route".to_owned(),
                    };
                    self.push_info_toast(title, None, cx);
                }
                Err(message) => {
                    self.status_notice = None;
                    self.last_error = Some(message.clone());
                    self.push_error_toast(message, None, cx);
                }
            }
        }
    }

    pub fn is_handoff_backend_queued(&self, agent_id: &str) -> bool {
        self.backend_queued_handoffs.contains_key(agent_id)
    }

    #[cfg(test)]
    pub(super) fn backend_queued_command_id(&self, agent_id: &str) -> Option<&str> {
        self.backend_queued_handoffs
            .get(agent_id)
            .map(String::as_str)
    }

    pub fn handoff_agent_route(
        &mut self,
        agent_id: &str,
        handoff: StagedHandoff,
        cx: &mut Context<Self>,
    ) {
        let is_running =
            self.agent(agent_id).and_then(Self::agent_state) == Some(AgentState::Running);
        self.route_picker_open = false;
        self.route_picker_target_agent = None;
        if handoff.timing == HandoffTiming::AfterCurrentTurn && !is_running {
            let label = handoff.display_label.clone();
            self.staged_handoffs.insert(agent_id.to_owned(), handoff);
            self.backend_queued_handoffs.remove(agent_id);
            self.push_undo_toast(
                format!("Staged switch to {label}"),
                "Undo",
                ToastUndoAction::CancelStagedHandoff {
                    agent_id: agent_id.to_owned(),
                },
                cx,
            );
            return;
        }
        let account_opt = (!handoff.account_key.is_empty()).then(|| handoff.account_key.clone());
        let rpc = self.store.set_agent_route(
            agent_id,
            handoff.target_route.clone(),
            to_proto_context_policy(handoff.context_mode),
            to_proto_apply_timing(handoff.timing),
            account_opt,
        );
        let agent_key = agent_id.to_owned();
        let display_label = handoff.display_label.clone();
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                match outcome {
                    Ok(Ok(receipt)) => {
                        let latest_snapshot = session.store.snapshot();
                        let effective = (!receipt.client_request_id.is_empty())
                            .then(|| latest_snapshot.receipts.get(&receipt.client_request_id))
                            .flatten()
                            .unwrap_or(&receipt);
                        match classify_receipt("switch route", effective) {
                            ReceiptOutcome::Completed => {
                                session.last_error = None;
                                session.staged_handoffs.remove(&agent_key);
                                session.backend_queued_handoffs.remove(&agent_key);
                                let title = if display_label.is_empty() {
                                    "Switched route".to_owned()
                                } else {
                                    format!("Switched route to {display_label}")
                                };
                                session.push_info_toast(title, None, cx);
                            }
                            ReceiptOutcome::Accepted => {
                                session.last_error = None;
                                session.staged_handoffs.insert(agent_key.clone(), handoff);
                                session
                                    .backend_queued_handoffs
                                    .insert(agent_key, receipt.client_request_id);
                                session.push_info_toast(
                                    "Route switch queued for next turn",
                                    None,
                                    cx,
                                );
                            }
                            ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                                tracing::warn!(reason = %message, action = "switch route", "receipt rejected");
                                let preserves_earlier_queued = session
                                    .backend_queued_handoffs
                                    .get(&agent_key)
                                    .is_some_and(|existing_id| {
                                        existing_id != &receipt.client_request_id
                                    });
                                if !preserves_earlier_queued {
                                    session.staged_handoffs.remove(&agent_key);
                                    session.backend_queued_handoffs.remove(&agent_key);
                                }
                                session.status_notice = None;
                                session.last_error = Some(message.clone());
                                session.push_error_toast(message, None, cx);
                            }
                        }
                    }
                    Ok(Err(error)) => {
                        let message = format!("switch route: {error}");
                        tracing::warn!(%error, action = "switch route", "mutation failed");
                        if !session.backend_queued_handoffs.contains_key(&agent_key) {
                            session.staged_handoffs.remove(&agent_key);
                        }
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(message, None, cx);
                    }
                    Err(join) => {
                        let message = format!("switch route: {join}");
                        if !session.backend_queued_handoffs.contains_key(&agent_key) {
                            session.staged_handoffs.remove(&agent_key);
                        }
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

    pub fn cancel_staged_handoff(&mut self, agent_id: &str, cx: &mut Context<Self>) {
        if self.backend_queued_handoffs.contains_key(agent_id) {
            return;
        }
        if self.staged_handoffs.remove(agent_id).is_some() {
            cx.notify();
        }
    }

    pub fn failback_agent(&mut self, agent_id: &str, cx: &mut Context<Self>) {
        let pin_generation = self
            .snapshot
            .pins
            .get(agent_id)
            .map_or(0, |pin| pin.generation);
        let rpc = self.store.failback(agent_id, pin_generation);
        self.run_receipt_with_toast(
            "switch back",
            rpc,
            Some("Switched back to primary route"),
            cx,
            |_, _, _| {},
        );
    }

    pub(super) fn take_local_staged_handoff(&mut self, agent_id: &str) -> Option<StagedHandoff> {
        if self.backend_queued_handoffs.contains_key(agent_id) {
            None
        } else {
            self.staged_handoffs.remove(agent_id)
        }
    }
}
