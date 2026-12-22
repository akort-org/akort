//! The review header: which design, its decision state, and the owner's actions.

use super::*;

fn gate_state_of(session: &DesktopSession, node_id: &str) -> Option<v1::DesignGateState> {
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

/// Every plan node with a design, titled for people.
fn design_nodes(session: &DesktopSession) -> Vec<(String, String)> {
    let snapshot = &session.snapshot;
    let artifact_nodes = snapshot
        .design_artifacts
        .values()
        .map(|artifact| &artifact.node_id)
        .filter(|id| !id.is_empty());
    let mut nodes: Vec<(String, String)> = Vec::new();
    for id in snapshot.design_gates.keys().chain(artifact_nodes) {
        if nodes.iter().any(|(known, _)| known == id) {
            continue;
        }
        let title = snapshot.plan_nodes.get(id).and_then(|n| n.title.clone());
        nodes.push((id.clone(), title.unwrap_or_else(|| id.clone())));
    }
    nodes.truncate(8);
    nodes
}

fn set_feedback(mode: Option<GateFeedbackMode>, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.feedback_mode = mode;
    if mode.is_some() {
        ui.last_status = None;
    }
    cx.notify();
}

fn approve_button(
    node_id: &str,
    blocked: Option<&'static str>,
    primary: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let id = "design-approve";
    if let Some(reason) = blocked {
        return components::disabled_cta(id, "Approve", reason)
            .debug_selector(|| id.to_owned())
            .into_any_element();
    }
    let node_id = node_id.to_owned();
    let button = if primary {
        components::primary_button(id, "Approve")
    } else {
        components::secondary_button(id, "Approve")
    };
    button
        .debug_selector(|| id.to_owned())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let status = match trigger_approve(s, &node_id, cx) {
                Ok(()) => "Design approved",
                Err(message) => message,
            };
            cx.default_global::<DesignInspectorUiState>().last_status = Some(status.to_owned());
            cx.notify();
        }))
        .into_any_element()
}

fn render_actions(
    session: &DesktopSession,
    node_id: &str,
    has_artifact: bool,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let state = gate_state_of(session, node_id);
    let waived = state == Some(v1::DesignGateState::Waived);
    let approved = state == Some(v1::DesignGateState::Approved);
    let busy_elsewhere = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.feedback_mode.is_some() || ui.pin_mode
    };
    let blocked = if waived {
        Some("Undo the skipped review to approve")
    } else if approved {
        Some("This design is already approved")
    } else if !has_artifact {
        Some("Attach a design first")
    } else {
        None
    };
    let refresh_id = node_id.to_owned();
    let feedback = |id: &'static str, button: gpui::Stateful<gpui::Div>, mode| {
        button
            .debug_selector(move || id.to_owned())
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| set_feedback(Some(mode), cx)))
    };
    let mut actions = row(6.0).flex_none();
    if waived {
        let id = "design-revoke-waiver";
        actions = actions.child(feedback(
            id,
            components::secondary_button(id, "Review after all"),
            GateFeedbackMode::RevokeWaiver,
        ));
    } else {
        actions = actions
            .child(feedback(
                "design-waive",
                components::ghost_button("design-waive", "Skip review"),
                GateFeedbackMode::Waive,
            ))
            .child(feedback(
                "design-revise",
                components::secondary_button("design-revise", "Request changes"),
                GateFeedbackMode::Revise,
            ));
    }
    actions
        .child(approve_button(node_id, blocked, !busy_elsewhere, cx))
        .child(
            components::icon_button("design-refresh", "rotate-cw", false)
                .debug_selector(|| "design-refresh".to_owned())
                .tooltip(components::text_tooltip("Refresh"))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.refresh_design_gate(&refresh_id, cx);
                    retry_artifact_fetch(s, &refresh_id, cx);
                })),
        )
}

fn render_feedback_bar(
    node_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<gpui::Div> {
    let (mode, mode_changed) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        let mode = ui.feedback_mode;
        let changed = ui.last_feedback_mode != mode;
        ui.last_feedback_mode = mode;
        (mode?, changed)
    };
    let (label, placeholder, action_label) = match mode {
        GateFeedbackMode::Revise => ("What should change?", "Describe the change", "Send"),
        GateFeedbackMode::Waive => ("Why skip the review?", "Give a reason", "Skip review"),
        GateFeedbackMode::RevokeWaiver => (
            "Why review it after all?",
            "Give a reason",
            "Bring review back",
        ),
    };
    let input = ensure_design_input(GATE_INPUT_KEY, placeholder, false, cx);
    if mode_changed {
        input.update(cx, |input, cx| {
            input.set_config(TextInputConfig::single_line(placeholder), cx);
        });
    }
    let submit_node = node_id.to_owned();
    let submit_input = input.clone();
    let submit = components::primary_button("design-gate-submit", action_label)
        .debug_selector(|| "design-gate-submit".to_owned())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let text = submit_input.read(cx).text().to_owned();
            let result = match mode {
                GateFeedbackMode::Revise => trigger_revise(s, &submit_node, &text, cx),
                GateFeedbackMode::Waive => trigger_waive(s, &submit_node, &text, cx),
                GateFeedbackMode::RevokeWaiver => trigger_revoke_waiver(s, &submit_node, &text, cx),
            };
            let ui = cx.default_global::<DesignInspectorUiState>();
            match result {
                Ok(()) => {
                    ui.feedback_mode = None;
                    ui.last_status = Some(match mode {
                        GateFeedbackMode::Revise => "Change request sent".to_owned(),
                        GateFeedbackMode::Waive => "Review skipped".to_owned(),
                        GateFeedbackMode::RevokeWaiver => "Review is needed again".to_owned(),
                    });
                    submit_input.update(cx, |input, cx| input.clear(cx));
                }
                Err(message) => {
                    ui.last_status = Some(message.to_owned());
                }
            }
            cx.notify();
        }));
    let cancel = components::ghost_button("design-gate-cancel", "Cancel")
        .debug_selector(|| "design-gate-cancel".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| set_feedback(None, cx)));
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
            ),
    )
}

pub(super) fn render_gate_header(
    session: &DesktopSession,
    node_id: &str,
    artifact: Option<&v1::DesignArtifact>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let state = gate_state_of(session, node_id);
    let (fill, fg) = gate_state_colors(state);
    let nodes = design_nodes(session);
    let title = nodes
        .iter()
        .find(|(id, _)| id == node_id)
        .map_or_else(|| node_id.to_owned(), |(_, title)| title.clone());

    let mut meta = row(8.0).child(components::state_pill(gate_state_label(state), fg, fill));
    if let Some(artifact) = artifact {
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
    let actions = render_actions(session, node_id, artifact.is_some(), cx);
    let mut block = col(10.0)
        .flex_none()
        .px(px(16.0))
        .py(px(12.0))
        .border_b_1()
        .border_color(theme::HAIRLINE);
    if nodes.len() > 1 {
        let chips: Vec<_> = nodes
            .into_iter()
            .map(|(id, title)| {
                let active = id == node_id;
                components::pill_chip(title, active)
                    .id(SharedString::from(format!("design-node-{id}")))
                    .cursor_pointer()
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        select_node(Some(id.clone()), cx);
                    }))
            })
            .collect();
        block = block.child(row(6.0).flex_wrap().children(chips));
    }
    block = block.child(
        row(12.0)
            .flex_wrap()
            .justify_between()
            .child(
                col(6.0)
                    .child(components::title(theme::size::NODE_TITLE + bump, title).truncate())
                    .child(meta),
            )
            .child(actions),
    );
    block
        .children(render_feedback_bar(node_id, bump, cx))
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
