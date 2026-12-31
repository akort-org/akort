//! The review header: which design, its decision state, and the owner's actions.

use super::actions::{action_button, render_actions};
use super::block::{Situation, situation};
use super::*;

pub(super) fn gate_state_of(
    session: &DesktopSession,
    node_id: &str,
) -> Option<v1::DesignGateState> {
    session
        .design_gate(node_id)
        .and_then(|gate| gate.state)
        .and_then(|raw| v1::DesignGateState::try_from(raw).ok())
}

fn gate_state_label(state: Option<v1::DesignGateState>) -> &'static str {
    match state {
        Some(v1::DesignGateState::Approved) => "Approved",
        Some(v1::DesignGateState::Revise) => "Changes requested",
        Some(v1::DesignGateState::Waived) => "Review skipped",
        Some(v1::DesignGateState::Pending) | None => "Waiting for approval",
    }
}

fn gate_state_colors(state: Option<v1::DesignGateState>) -> (theme::Token, theme::Token) {
    match state {
        Some(v1::DesignGateState::Approved) => {
            (theme::STATUS_POSITIVE, AgentState::Running.color())
        }
        Some(v1::DesignGateState::Revise) => (theme::STATUS_WARN, AgentState::NeedsYou.color()),
        Some(v1::DesignGateState::Waived) => (theme::STATUS_PURPLE, theme::ACCENT),
        Some(v1::DesignGateState::Pending) | None => {
            (theme::STATUS_BLUE, AgentState::Waiting.color())
        }
    }
}

/// What stops the step, from the list and from whatever is newer.
pub(super) fn situation_of(session: &DesktopSession, node_id: &str) -> Situation {
    let need = session.snapshot.design_gate_needs.get(node_id);
    let gate = session.design_gate(node_id);
    let artifact = match gate {
        Some(gate) => gate.artifact.as_ref(),
        None => active_design_artifact(session, node_id),
    };
    let has_design = artifact.is_some_and(|artifact| artifact.source.is_some());
    situation(need, gate_state_of(session, node_id), has_design)
}

/// The state in a word or two; a decision that no longer counts does not show.
fn pill(
    situation: &Situation,
    state: Option<v1::DesignGateState>,
) -> (&'static str, (theme::Token, theme::Token)) {
    use v1::DesignGateBlock as Block;
    let warn = gate_state_colors(Some(v1::DesignGateState::Revise));
    match situation.block {
        Some(Block::NoDesign) => ("Needs a design", warn),
        Some(Block::StepChanged) => ("Step changed", warn),
        Some(Block::FilesChanged) => ("Files changed", warn),
        Some(Block::RecordMismatch) => ("Attach again", warn),
        Some(Block::AwaitingReview | Block::ChangesRequested) | None => {
            let is_open = matches!(state, None | Some(v1::DesignGateState::Pending));
            if is_open && !situation.has_design {
                ("No design", gate_state_colors(None))
            } else {
                (gate_state_label(state), gate_state_colors(state))
            }
        }
    }
}

pub(super) fn feedback_input(cx: &mut Context<DesktopSession>) -> gpui::Entity<TextInput> {
    let placeholder = match cx.default_global::<DesignInspectorUiState>().feedback_mode {
        Some(GateFeedbackMode::Revise) => "Describe the change",
        _ => "Give a reason",
    };
    ensure_design_input(GATE_INPUT_KEY, placeholder, false, cx)
}

/// Offers the newer revision without replacing the one being inspected.
fn render_newer_notice(
    session: &DesktopSession,
    shown: &DisplayedDesign,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<gpui::Div> {
    let newer = review::newer_design(session, &shown.key)?;
    let node_id = shown.key.node_id.clone();
    let open = components::primary_button(
        "design-review-newer",
        format!("Review version {}", newer.revision),
    )
    .debug_selector(|| "design-review-newer".to_owned())
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        review_newer_design(s, &node_id, cx);
    }));
    Some(
        row(12.0)
            .flex_wrap()
            .justify_between()
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                format!(
                    "Version {} is out. You are looking at version {}.",
                    newer.revision, shown.key.revision
                ),
            ))
            .child(open),
    )
}

/// Asks whether a change request written for an earlier revision still applies.
fn render_confirm_feedback(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<gpui::Div> {
    let (written, shown) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        (ui.feedback_artifact.clone()?, ui.displayed.clone()?.key)
    };
    if written == shown {
        return None;
    }
    let id = "design-confirm-feedback";
    let label = format!("Use it for version {}", shown.revision);
    let confirm = match review::review_block(session, &shown, cx) {
        Some(reason) => components::disabled_cta(id, label, reason),
        None => components::secondary_button(id, label).on_click(cx.listener(
            |s, _: &ClickEvent, _, cx| {
                if let Err(message) = confirm_feedback(s, cx) {
                    cx.default_global::<DesignInspectorUiState>().last_status =
                        Some(message.to_owned());
                    cx.notify();
                }
            },
        )),
    };
    Some(
        row(12.0)
            .justify_between()
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                AgentState::NeedsYou.color(),
                format!("You wrote this for version {}.", written.revision),
            ))
            .child(confirm.debug_selector(move || id.to_owned())),
    )
}

/// Closes the form and keeps its text, so that the owner looks at the step before deciding again.
fn render_check_again(cx: &mut Context<DesktopSession>) -> gpui::Stateful<gpui::Div> {
    action_button(
        "design-gate-check-again",
        decision::STEP_CHANGED,
        None,
        components::secondary_button,
        |_, _, cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            ui.feedback_mode = None;
            ui.feedback_revision = None;
            cx.notify();
        },
        cx,
    )
}

fn render_submit(
    mode: GateFeedbackMode,
    label: &'static str,
    node_id: &str,
    opened_at: Option<u64>,
    input: gpui::Entity<TextInput>,
    blocked: Option<&'static str>,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let node_id = node_id.to_owned();
    action_button(
        "design-gate-submit",
        label,
        blocked,
        components::primary_button,
        move |s, _, cx| {
            let text = input.read(cx).text().to_owned();
            let result = match (mode, opened_at) {
                (GateFeedbackMode::Revise, _) => trigger_revise(s, &text, cx),
                (_, None) => Err(decision::STEP_MISSING),
                (GateFeedbackMode::Waive, Some(reviewed)) => {
                    trigger_waive(s, &node_id, reviewed, &text, cx)
                }
                (GateFeedbackMode::RevokeWaiver, Some(reviewed)) => {
                    trigger_revoke_waiver(s, &node_id, reviewed, &text, cx)
                }
            };
            if let Err(message) = result {
                cx.default_global::<DesignInspectorUiState>().last_status =
                    Some(message.to_owned());
                cx.notify();
            }
        },
        cx,
    )
}

fn render_feedback_bar(
    session: &DesktopSession,
    node_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<gpui::Div> {
    let mode = cx
        .default_global::<DesignInspectorUiState>()
        .feedback_mode?;
    let (label, action_label) = match mode {
        GateFeedbackMode::Revise => ("What should change?", "Send"),
        GateFeedbackMode::Waive => ("Why skip the review?", "Skip review"),
        GateFeedbackMode::RevokeWaiver => ("Why review it after all?", "Bring review back"),
    };
    let input = feedback_input(cx);
    let is_revise = mode == GateFeedbackMode::Revise;
    let outdated = is_revise
        .then(|| review::feedback_block(session, cx))
        .flatten();
    let blocked = decision::sending_block(node_id, cx).or(outdated);
    let opened_at = cx
        .default_global::<DesignInspectorUiState>()
        .feedback_revision;
    let has_moved =
        !is_revise && opened_at != steps::structural_revision(&session.snapshot, node_id);
    let submit = if has_moved && blocked.is_none() {
        render_check_again(cx)
    } else {
        render_submit(
            mode,
            action_label,
            node_id,
            opened_at,
            input.clone(),
            blocked,
            cx,
        )
    };
    let confirm = is_revise
        .then(|| render_confirm_feedback(session, bump, cx))
        .flatten();
    let cancel = components::ghost_button("design-gate-cancel", "Cancel")
        .debug_selector(|| "design-gate-cancel".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            cx.default_global::<DesignInspectorUiState>().feedback_mode = None;
            cx.notify();
        }));
    Some(
        col(6.0)
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                label,
            ))
            .child(
                row(8.0)
                    .child(
                        components::input_shell()
                            .flex_1()
                            .child(div().flex_1().min_w_0().child(input)),
                    )
                    .child(cancel)
                    .child(submit),
            )
            .children(confirm),
    )
}

pub(super) fn render_gate_header(
    session: &DesktopSession,
    node_id: &str,
    shown: Option<&DisplayedDesign>,
    thread: &thread_designs::Listed,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let situation = situation_of(session, node_id);
    let newer = shown.is_some_and(|shown| review::newer_design(session, &shown.key).is_some());
    let (label, (fill, fg)) = if newer {
        ("New version to review", gate_state_colors(None))
    } else {
        pill(&situation, gate_state_of(session, node_id))
    };
    let title = steps::title_of(&session.snapshot, node_id);

    let mut meta = row(8.0).child(components::state_pill(label, fg, fill));
    if let Some(DisplayedDesign { artifact, .. }) = shown {
        let digest = canonical_expected_sha256(&artifact.content_digest).to_owned();
        meta = meta.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                format!("Version {}", artifact.revision),
            )
            .id("design-revision")
            .tooltip(components::text_tooltip(digest)),
        );
    }
    let message = situation.message.clone().map(|message| {
        components::text(theme::size::CHROME_SMALL + bump, theme::BODY, message)
            .debug_selector(|| "design-gate-message".to_owned())
    });
    let actions = render_actions(session, node_id, shown, &situation, cx);
    let title = components::title(theme::size::NODE_TITLE + bump, title).truncate();
    col(10.0)
        .flex_none()
        .px(px(16.0))
        .py(px(12.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            row(12.0)
                .flex_wrap()
                .justify_between()
                .child(col(6.0).child(title).child(meta))
                .child(actions),
        )
        .children(message)
        .children(shown.and_then(|shown| render_newer_notice(session, shown, bump, cx)))
        .children(attach::render_panel(node_id, thread, bump, cx))
        .children(render_feedback_bar(session, node_id, bump, cx))
        .children(render_status_line(bump, cx))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_labels_cover_every_state() {
        use v1::DesignGateState as S;
        for (state, label) in [
            (None, "Waiting for approval"),
            (Some(S::Pending), "Waiting for approval"),
            (Some(S::Approved), "Approved"),
            (Some(S::Revise), "Changes requested"),
            (Some(S::Waived), "Review skipped"),
        ] {
            assert_eq!(gate_state_label(state), label);
        }
    }
}
