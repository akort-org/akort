//! The review header: which design, its decision state, and the owner's actions.

use super::*;

const NO_DESIGN: &str = "Attach a design first";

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

pub(super) fn feedback_input(cx: &mut Context<DesktopSession>) -> gpui::Entity<TextInput> {
    let placeholder = match cx.default_global::<DesignInspectorUiState>().feedback_mode {
        Some(GateFeedbackMode::Revise) => "Describe the change",
        _ => "Give a reason",
    };
    ensure_design_input(GATE_INPUT_KEY, placeholder, false, cx)
}

/// A change request is about `shown`, unless text for an earlier revision is still in the field.
fn open_feedback(
    mode: GateFeedbackMode,
    shown: Option<&ArtifactCacheKey>,
    cx: &mut Context<DesktopSession>,
) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.feedback_mode = Some(mode);
    ui.last_status = None;
    if mode == GateFeedbackMode::Revise {
        let has_text = !feedback_input(cx).read(cx).text().trim().is_empty();
        let ui = cx.default_global::<DesignInspectorUiState>();
        if !has_text || ui.feedback_artifact.is_none() {
            ui.feedback_artifact = shown.cloned();
        }
    }
    cx.notify();
}

/// `design-…` action button, or its disabled twin when `blocked` gives a reason.
fn action_button(
    id: &'static str,
    label: &'static str,
    blocked: Option<&'static str>,
    enabled: impl FnOnce(&'static str, &'static str) -> gpui::Stateful<gpui::Div>,
    on_click: impl Fn(&mut DesktopSession, &gpui::Window, &mut Context<DesktopSession>) + 'static,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    match blocked {
        Some(reason) => components::disabled_cta(id, label, reason),
        None => enabled(id, label)
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| on_click(s, window, cx))),
    }
    .debug_selector(move || id.to_owned())
}

fn approve_button(
    shown: Option<&ArtifactCacheKey>,
    blocked: Option<&'static str>,
    primary: bool,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let shown = shown.cloned();
    let look = if primary {
        components::primary_button
    } else {
        components::secondary_button
    };
    action_button(
        "design-approve",
        "Approve",
        blocked,
        look,
        move |s, window, cx| {
            let window = window.window_handle().window_id();
            let result = match &shown {
                Some(shown) => trigger_approve(s, shown, window, cx),
                None => Err(NO_DESIGN),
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

fn render_actions(
    session: &DesktopSession,
    node_id: &str,
    shown: Option<&ArtifactCacheKey>,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let state = gate_state_of(session, node_id);
    let waived = state == Some(v1::DesignGateState::Waived);
    let approved = state == Some(v1::DesignGateState::Approved);
    let busy_elsewhere = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        ui.feedback_mode.is_some() || ui.pin_mode
    };
    let sending = decision::sending_block(node_id, cx);
    let unreviewed = match shown {
        Some(shown) => review::review_block(session, shown, cx),
        None => Some(NO_DESIGN),
    };
    let unapprovable = match shown {
        Some(shown) => approve_block(session, shown, cx),
        None => Some(NO_DESIGN),
    };
    let outdated = unreviewed.filter(|reason| *reason == review::OUTDATED);
    let approve_blocked = sending.or(outdated).or(if waived {
        Some("Undo the skipped review to approve")
    } else if approved {
        Some("This design is already approved")
    } else {
        unapprovable
    });
    let feedback = |id, label, mode, blocked, look: fn(&'static str, &'static str) -> _| {
        let shown = shown.cloned();
        let open =
            move |_: &mut DesktopSession, _: &gpui::Window, cx: &mut Context<DesktopSession>| {
                open_feedback(mode, shown.as_ref(), cx);
            };
        (id, label, blocked, look, open)
    };
    let buttons = if waived {
        vec![feedback(
            "design-revoke-waiver",
            "Review after all",
            GateFeedbackMode::RevokeWaiver,
            sending,
            components::secondary_button,
        )]
    } else {
        vec![
            feedback(
                "design-waive",
                "Skip review",
                GateFeedbackMode::Waive,
                sending,
                components::ghost_button,
            ),
            feedback(
                "design-revise",
                "Request changes",
                GateFeedbackMode::Revise,
                sending.or(unreviewed),
                components::secondary_button,
            ),
        ]
    };
    let mut actions = row(6.0).flex_none();
    for (id, label, blocked, look, open) in buttons {
        actions = actions.child(action_button(id, label, blocked, look, open, cx));
    }
    let refresh_id = node_id.to_owned();
    if let Some(retry) = decision::retry_of(node_id, cx) {
        let button = receipt::retry_button("design-decision-retry", retry, cx);
        actions = actions.child(button.debug_selector(|| "design-decision-retry".to_owned()));
    }
    actions
        .child(approve_button(shown, approve_blocked, !busy_elsewhere, cx))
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
    let submit_node = node_id.to_owned();
    let submit_input = input.clone();
    let is_revise = mode == GateFeedbackMode::Revise;
    let outdated = is_revise
        .then(|| review::feedback_block(session, cx))
        .flatten();
    let blocked = decision::sending_block(node_id, cx).or(outdated);
    let submit = action_button(
        "design-gate-submit",
        action_label,
        blocked,
        components::primary_button,
        move |s, _, cx| {
            let text = submit_input.read(cx).text().to_owned();
            let result = match mode {
                GateFeedbackMode::Revise => trigger_revise(s, &text, cx),
                GateFeedbackMode::Waive => trigger_waive(s, &submit_node, &text, cx),
                GateFeedbackMode::RevokeWaiver => trigger_revoke_waiver(s, &submit_node, &text, cx),
            };
            if let Err(message) = result {
                cx.default_global::<DesignInspectorUiState>().last_status =
                    Some(message.to_owned());
                cx.notify();
            }
        },
        cx,
    );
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
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let state = gate_state_of(session, node_id);
    let newer = shown.is_some_and(|shown| review::newer_design(session, &shown.key).is_some());
    let (label, (fill, fg)) = if newer {
        ("New version to review", gate_state_colors(None))
    } else {
        (gate_state_label(state), gate_state_colors(state))
    };
    let nodes = design_nodes(session);
    let title = nodes
        .iter()
        .find(|(id, _)| id == node_id)
        .map_or_else(|| node_id.to_owned(), |(_, title)| title.clone());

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
    let actions = render_actions(session, node_id, shown.map(|shown| &shown.key), cx);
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
        .children(shown.and_then(|shown| render_newer_notice(session, shown, bump, cx)))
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
