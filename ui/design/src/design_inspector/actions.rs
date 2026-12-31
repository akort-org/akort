//! The owner's buttons on a step: skip, request changes, approve and attach.

use super::block::{MainAction, Situation};
use super::*;

/// What the form is about, as it was on screen when the owner opened it.
#[derive(Clone)]
struct Opened {
    artifact: Option<ArtifactCacheKey>,
    /// The structural revision of the step.
    step: Option<u64>,
}

/// A change request is about the shown design, unless text for an earlier revision is still in the field.
fn open_feedback(mode: GateFeedbackMode, opened: Opened, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.feedback_mode = Some(mode);
    ui.feedback_revision = opened.step;
    ui.attach_to = None;
    ui.last_status = None;
    if mode == GateFeedbackMode::Revise {
        let has_text = !gate::feedback_input(cx).read(cx).text().trim().is_empty();
        let ui = cx.default_global::<DesignInspectorUiState>();
        if !has_text || ui.feedback_artifact.is_none() {
            ui.feedback_artifact = opened.artifact;
        }
    }
    cx.notify();
}

type Look = fn(&'static str, SharedString) -> gpui::Stateful<gpui::Div>;

/// `design-…` action button, or its disabled twin when `blocked` gives a reason.
pub(super) fn action_button(
    id: &'static str,
    label: impl Into<SharedString>,
    blocked: Option<&'static str>,
    enabled: Look,
    on_click: impl Fn(&mut DesktopSession, &gpui::Window, &mut Context<DesktopSession>) + 'static,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let label = label.into();
    match blocked {
        Some(reason) => components::disabled_cta(id, label, reason),
        None => enabled(id, label)
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| on_click(s, window, cx))),
    }
    .debug_selector(move || id.to_owned())
}

/// Errors do not stop the owner, but the button names them.
fn approve_label(errors: usize) -> SharedString {
    match errors {
        0 => "Approve".into(),
        1 => "Approve with 1 error".into(),
        more => format!("Approve with {more} errors").into(),
    }
}

fn approve_button(
    shown: &ArtifactCacheKey,
    blocked: Option<&'static str>,
    primary: bool,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let ui = cx.default_global::<DesignInspectorUiState>();
    let is_reported = review::is_loaded(ui, shown);
    let report = ui.document_report.as_ref().filter(|_| is_reported);
    let label = approve_label(findings::error_count(report));
    let shown = shown.clone();
    let look: Look = if primary {
        components::primary_button
    } else {
        components::secondary_button
    };
    action_button(
        "design-approve",
        label,
        blocked,
        look,
        move |s, window, cx| {
            let window = window.window_handle().window_id();
            if let Err(message) = trigger_approve(s, &shown, window, cx) {
                cx.default_global::<DesignInspectorUiState>().last_status =
                    Some(message.to_owned());
                cx.notify();
            }
        },
        cx,
    )
}

fn feedback_buttons(
    session: &DesktopSession,
    node_id: &str,
    shown: Option<&ArtifactCacheKey>,
    situation: &Situation,
    cx: &mut Context<DesktopSession>,
) -> Vec<gpui::Stateful<gpui::Div>> {
    let opened = Opened {
        artifact: shown.cloned(),
        step: steps::structural_revision(&session.snapshot, node_id),
    };
    let sending = decision::sending_block(node_id, cx);
    let mut button = |id, label: &'static str, mode, blocked, look: Look| {
        let opened = opened.clone();
        let open =
            move |_: &mut DesktopSession, _: &gpui::Window, cx: &mut Context<DesktopSession>| {
                open_feedback(mode, opened.clone(), cx);
            };
        action_button(id, label, blocked, look, open, cx)
    };
    if situation.is_skipped {
        return vec![button(
            "design-revoke-waiver",
            "Review after all",
            GateFeedbackMode::RevokeWaiver,
            sending,
            components::secondary_button,
        )];
    }
    let skip = button(
        "design-waive",
        "Skip review",
        GateFeedbackMode::Waive,
        sending,
        components::ghost_button,
    );
    let Some(shown) = shown else {
        return vec![skip];
    };
    let unreviewed = review::review_block(session, shown, cx);
    let open_revise = opened.clone();
    let revise = action_button(
        "design-revise",
        "Request changes",
        sending.or(unreviewed),
        components::secondary_button,
        move |_, _, cx| open_feedback(GateFeedbackMode::Revise, open_revise.clone(), cx),
        cx,
    );
    vec![skip, revise]
}

/// Attach, attach again or ask the agent, whichever brings a design that can be approved.
fn attach_buttons(
    session: &DesktopSession,
    node_id: &str,
    artifact: Option<&v1::DesignArtifact>,
    main: MainAction,
    primary: bool,
    cx: &mut Context<DesktopSession>,
) -> Vec<gpui::Stateful<gpui::Div>> {
    let look: Look = if primary {
        components::primary_button
    } else {
        components::secondary_button
    };
    let sending = decision::sending_block(node_id, cx);
    let step = node_id.to_owned();
    let attach = |label: &'static str, look: Look, cx: &mut Context<DesktopSession>| {
        let step = step.clone();
        let begin =
            move |_: &mut DesktopSession, _: &gpui::Window, cx: &mut Context<DesktopSession>| {
                attach::begin(&step, cx)
            };
        action_button("design-attach", label, sending, look, begin, cx)
    };
    match main {
        MainAction::Approve | MainAction::Nothing => Vec::new(),
        MainAction::Attach => vec![attach("Attach a design", look, cx)],
        MainAction::AttachAgain => {
            let agent = attach::agent_with_the_file(&session.snapshot, node_id, artifact);
            if let Some(agent_id) = agent {
                let other = attach("Attach another", components::ghost_button, cx);
                let ask = action_button(
                    "design-ask-agent",
                    "Ask the agent",
                    None,
                    look,
                    move |s, _, cx| attach::ask_agent(s, &agent_id, cx),
                    cx,
                );
                return vec![other, ask];
            }
            let artifact = artifact.cloned();
            let step = node_id.to_owned();
            vec![action_button(
                "design-attach-again",
                "Attach again",
                sending,
                look,
                move |s, _, cx| attach::begin_again(s, &step, artifact.as_ref(), cx),
                cx,
            )]
        }
    }
}

pub(super) fn render_actions(
    session: &DesktopSession,
    node_id: &str,
    shown: Option<&DisplayedDesign>,
    situation: &Situation,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let is_approved = gate::gate_state_of(session, node_id) == Some(v1::DesignGateState::Approved);
    let is_busy = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.feedback_mode.is_some() || ui.pin_mode || ui.attach_to.is_some()
    };
    let key = shown.map(|shown| &shown.key);
    let artifact = shown.map(|shown| &shown.artifact);
    let sending = decision::sending_block(node_id, cx);
    let mut actions = row(6.0)
        .flex_none()
        .children(feedback_buttons(session, node_id, key, situation, cx));
    if let Some(retry) = decision::retry_of(node_id, cx) {
        let button = receipt::retry_button("design-decision-retry", retry, cx);
        actions = actions.child(button.debug_selector(|| "design-decision-retry".to_owned()));
    }
    if let Some(key) = key {
        let outdated =
            review::review_block(session, key, cx).filter(|reason| *reason == review::OUTDATED);
        let unapprovable = if situation.is_skipped {
            Some("Undo the skipped review to approve")
        } else if situation.approve_refusal.is_some() {
            situation.approve_refusal
        } else if is_approved {
            Some("This design is already approved")
        } else {
            approve_block(session, key, cx)
        };
        let is_main = situation.main == MainAction::Approve && !is_busy;
        let blocked = sending.or(outdated).or(unapprovable);
        actions = actions.child(approve_button(key, blocked, is_main, cx));
    }
    let main = situation.main;
    let refresh_id = node_id.to_owned();
    actions
        .children(attach_buttons(
            session, node_id, artifact, main, !is_busy, cx,
        ))
        .child(
            components::icon_button("design-refresh", "rotate-cw", false)
                .debug_selector(|| "design-refresh".to_owned())
                .tooltip(components::text_tooltip("Refresh"))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.refresh_design_gate(&refresh_id, cx);
                    let mission_id = s.active_mission_id.clone();
                    design_gates::reload(&mission_id, cx);
                    retry_artifact_fetch(s, &refresh_id, cx);
                })),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_approve_button_names_the_errors() {
        assert_eq!(approve_label(0), "Approve");
        assert_eq!(approve_label(1), "Approve with 1 error");
        assert_eq!(approve_label(3), "Approve with 3 errors");
    }
}
