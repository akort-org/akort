//! Owner decisions on a design gate: one at a time, reported only after the backend answers.

use akort_client::Rpc;

use super::*;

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingDecision {
    generation: u64,
    pub decision: GateDecision,
}

fn structural_revision(session: &DesktopSession, node_id: &str) -> u64 {
    session
        .snapshot
        .plan_nodes
        .get(node_id)
        .map_or(0, |node| node.structural_revision)
}

pub(super) fn sending_block(cx: &App) -> Option<&'static str> {
    cx.try_global::<DesignInspectorUiState>()
        .and_then(|ui| ui.pending_decision)
        .map(|pending| pending.decision.sending())
}

fn submit(
    session: &DesktopSession,
    node_id: &str,
    decision: GateDecision,
    sent_text: Option<String>,
    rpc: Rpc<v1::Receipt>,
    cx: &mut Context<DesktopSession>,
) {
    let generation = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.decision_generation = ui.decision_generation.wrapping_add(1);
        ui.pending_decision = Some(PendingDecision {
            generation: ui.decision_generation,
            decision,
        });
        ui.last_status = Some(decision.sending().to_owned());
        ui.decision_generation
    };
    let node_id = node_id.to_owned();
    receipt::await_receipt(
        session,
        decision.action(),
        rpc,
        cx,
        move |session, result, cx| {
            finish(
                session, &node_id, decision, generation, sent_text, result, cx,
            );
        },
    );
}

fn finish(
    session: &mut DesktopSession,
    node_id: &str,
    decision: GateDecision,
    generation: u64,
    sent_text: Option<String>,
    result: Result<(), String>,
    cx: &mut Context<DesktopSession>,
) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    let on_screen = ui
        .pending_decision
        .is_some_and(|pending| pending.generation == generation);
    if on_screen {
        ui.pending_decision = None;
        ui.last_status = Some(match &result {
            Ok(()) => decision.done().to_owned(),
            Err(message) => message.clone(),
        });
    }
    match result {
        Ok(()) => {
            if on_screen {
                close_feedback(decision, sent_text, cx);
            }
        }
        Err(message) => {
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
    if let Some(reason) = sending_block(cx).or_else(|| review::review_block(session, reviewed, cx))
    {
        return Err(reason);
    }
    let rpc = session.store.approve_design(
        &reviewed.node_id,
        structural_revision(session, &reviewed.node_id),
        reviewed.revision,
        &reviewed.content_digest,
    );
    submit(
        session,
        &reviewed.node_id,
        GateDecision::Approve,
        None,
        rpc,
        cx,
    );
    Ok(())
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
    if let Some(reason) = sending_block(cx).or_else(|| review::feedback_block(session, cx)) {
        return Err(reason);
    }
    let reviewed = cx
        .default_global::<DesignInspectorUiState>()
        .feedback_artifact
        .clone()
        .ok_or("Open the design first")?;
    let rpc = session.store.revise_design(
        &reviewed.node_id,
        structural_revision(session, &reviewed.node_id),
        reviewed.revision,
        feedback,
    );
    let sent = Some(feedback.to_owned());
    submit(
        session,
        &reviewed.node_id,
        GateDecision::Revise,
        sent,
        rpc,
        cx,
    );
    Ok(())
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
    if let Some(blocked) = sending_block(cx) {
        return Err(blocked);
    }
    let structural = structural_revision(session, node_id);
    let rpc = session.store.waive_design_gate(node_id, structural, reason);
    let sent = Some(reason.to_owned());
    submit(session, node_id, GateDecision::Waive, sent, rpc, cx);
    Ok(())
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
    if let Some(blocked) = sending_block(cx) {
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
    let structural = structural_revision(session, node_id);
    let rpc = session
        .store
        .revise_design(node_id, structural, waiver_revision, reason);
    let sent = Some(reason.to_owned());
    submit(session, node_id, GateDecision::RevokeWaiver, sent, rpc, cx);
    Ok(())
}
