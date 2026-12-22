//! Owner decisions on a design gate: one at a time, reported only after the backend answers.

use akort_client::{ClientError, Command};

use super::*;
use crate::session::{Followed, Retry};
use crate::views::agent_chat::delivery::AWAITING_REPLY;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    Approve,
    Revise,
    Waive,
    RevokeWaiver,
}

impl GateDecision {
    fn action(self) -> &'static str {
        match self {
            Self::Approve => "approve design",
            Self::Revise => "revise design",
            Self::Waive => "waive design gate",
            Self::RevokeWaiver => "revoke design waiver",
        }
    }

    fn sending(self) -> &'static str {
        match self {
            Self::Approve => "Sending your approval",
            Self::Revise => "Sending your change request",
            Self::Waive => "Skipping the review",
            Self::RevokeWaiver => "Bringing the review back",
        }
    }

    fn done(self) -> &'static str {
        match self {
            Self::Approve => "Design approved",
            Self::Revise => "Change request sent",
            Self::Waive => "Review skipped",
            Self::RevokeWaiver => "Review is needed again",
        }
    }

    fn feedback_mode(self) -> Option<GateFeedbackMode> {
        match self {
            Self::Approve => None,
            Self::Revise => Some(GateFeedbackMode::Revise),
            Self::Waive => Some(GateFeedbackMode::Waive),
            Self::RevokeWaiver => Some(GateFeedbackMode::RevokeWaiver),
        }
    }
}

/// A decision the backend has not answered yet.
#[derive(Debug, Clone)]
pub struct PendingDecision {
    decision: GateDecision,
    retry: Retry,
    awaiting_reply: bool,
}

fn new_meta(session: &DesktopSession, node_id: &str) -> Option<v1::CommandMeta> {
    let node = session.snapshot.plan_nodes.get(node_id);
    let structural_revision = node.map_or(0, |node| node.structural_revision);
    Some(session.node_request_meta(node_id, structural_revision))
}

pub(super) fn sending_block(node_id: &str, cx: &App) -> Option<&'static str> {
    let ui = cx.try_global::<DesignInspectorUiState>()?;
    let pending = ui.pending_decisions.get(node_id)?;
    Some(if pending.awaiting_reply {
        AWAITING_REPLY
    } else {
        pending.decision.sending()
    })
}

/// The unanswered decision on `node_id`, once only a retry of the same request is allowed.
pub(super) fn retry_of(node_id: &str, cx: &App) -> Option<Retry> {
    let ui = cx.try_global::<DesignInspectorUiState>()?;
    let pending = ui.pending_decisions.get(node_id)?;
    pending.awaiting_reply.then(|| pending.retry.clone())
}

fn submit(
    session: &DesktopSession,
    node_id: &str,
    decision: GateDecision,
    sent_text: Option<String>,
    command: Result<Command, ClientError>,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let command = command.map_err(|error| {
        tracing::warn!(%error, action = decision.action(), "decision refused before sending");
        "This decision is not valid. Refresh and try again"
    })?;
    let (waiting_node, done_node) = (node_id.to_owned(), node_id.to_owned());
    let retry = session.follow_request(
        decision.action(),
        Followed::Command(Box::new(command)),
        move |cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            if let Some(pending) = ui.pending_decisions.get_mut(&waiting_node) {
                pending.awaiting_reply = true;
                ui.say_on(&waiting_node, AWAITING_REPLY);
            }
        },
        cx,
        move |session, result, cx| finish(session, &done_node, sent_text, result, cx),
    );
    let ui = cx.default_global::<DesignInspectorUiState>();
    let pending = PendingDecision {
        decision,
        retry,
        awaiting_reply: false,
    };
    ui.pending_decisions.insert(node_id.to_owned(), pending);
    ui.last_status = Some(decision.sending().to_owned());
    Ok(())
}

fn finish(
    session: &mut DesktopSession,
    node_id: &str,
    sent_text: Option<String>,
    result: Result<(), String>,
    cx: &mut Context<DesktopSession>,
) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    let Some(PendingDecision { decision, .. }) = ui.pending_decisions.remove(node_id) else {
        return;
    };
    let on_screen = ui.is_showing(node_id);
    match result {
        Ok(()) => {
            ui.say_on(node_id, decision.done());
            if on_screen {
                close_feedback(decision, sent_text, cx);
            }
        }
        Err(message) => {
            ui.say_on(node_id, message.clone());
            session.push_error_toast(message, None, cx);
        }
    }
    session.refresh_design_gate(node_id, cx);
}

fn close_feedback(
    decision: GateDecision,
    sent_text: Option<String>,
    cx: &mut Context<DesktopSession>,
) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    if decision.feedback_mode().is_none() || ui.feedback_mode != decision.feedback_mode() {
        return;
    }
    let input = gate::feedback_input(cx);
    if Some(input.read(cx).text().trim()) != sent_text.as_deref() {
        return;
    }
    input.update(cx, |input, cx| input.clear(cx));
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.feedback_mode = None;
    ui.feedback_artifact = None;
}

/// Approves exactly the revision and digest the owner has on screen.
pub fn trigger_approve(
    session: &mut DesktopSession,
    reviewed: &ArtifactCacheKey,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    if let Some(reason) =
        sending_block(&reviewed.node_id, cx).or_else(|| review::review_block(session, reviewed, cx))
    {
        return Err(reason);
    }
    let node_id = &reviewed.node_id;
    let command = Command::approve_design(
        new_meta(session, node_id),
        reviewed.revision,
        reviewed.content_digest.clone(),
    );
    submit(session, node_id, GateDecision::Approve, None, command, cx)
}

/// Requests changes on the revision the feedback was written for.
pub fn trigger_revise(
    session: &mut DesktopSession,
    feedback: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let feedback = feedback.trim();
    if feedback.is_empty() {
        return Err("revise feedback is required");
    }
    let reviewed = cx
        .default_global::<DesignInspectorUiState>()
        .feedback_artifact
        .clone()
        .ok_or("Open the design first")?;
    let node_id = &reviewed.node_id;
    if let Some(reason) = sending_block(node_id, cx).or_else(|| review::feedback_block(session, cx))
    {
        return Err(reason);
    }
    let meta = new_meta(session, node_id);
    let command = Command::revise_design(meta, reviewed.revision, feedback);
    let sent = Some(feedback.to_owned());
    submit(session, node_id, GateDecision::Revise, sent, command, cx)
}

pub fn trigger_waive(
    session: &mut DesktopSession,
    node_id: &str,
    reason: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("waiver reason is required");
    }
    if let Some(blocked) = sending_block(node_id, cx) {
        return Err(blocked);
    }
    let command = Command::waive_design_gate(new_meta(session, node_id), reason);
    let sent = Some(reason.to_owned());
    submit(session, node_id, GateDecision::Waive, sent, command, cx)
}

/// The daemon revokes a waiver through `ReviseDesign` aimed at the waiver's revision.
pub fn trigger_revoke_waiver(
    session: &mut DesktopSession,
    node_id: &str,
    reason: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("revocation reason is required");
    }
    if let Some(blocked) = sending_block(node_id, cx) {
        return Err(blocked);
    }
    let gate = session
        .design_gate(node_id)
        .ok_or("no design gate cached for node")?;
    if gate.state != Some(v1::DesignGateState::Waived as i32) {
        return Err("design gate is not waived");
    }
    let waiver_revision = gate
        .artifact
        .as_ref()
        .map(|artifact| artifact.revision)
        .filter(|revision| *revision > 0)
        .ok_or("waiver revision is missing")?;
    let command = Command::revise_design(new_meta(session, node_id), waiver_revision, reason);
    let sent = Some(reason.to_owned());
    submit(
        session,
        node_id,
        GateDecision::RevokeWaiver,
        sent,
        command,
        cx,
    )
}
