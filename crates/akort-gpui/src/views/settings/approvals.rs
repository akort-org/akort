//! The open thread's route, handoff behaviour and model approval policies.

pub(in crate::views) use super::approval_rule::open_rule;
use super::approval_rule::{
    edit_listed_rule, edit_rule_values, load_typed_rule, model_key_input, model_role_input,
    rule_editor, save_rule,
};
use super::widgets::{
    col, field, notice, row, rows_card, section, setting_row, switch, switch_locked, value_row,
};
use super::*;
use crate::components::Tone;

pub(in crate::views) fn render_approvals(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let thread_route = session.active_mission().map(|mission| {
        value_row(
            format!("{} runs on", mission.title.trim()),
            active_thread_route(session),
            bump,
        )
    });
    let route_card = rows_card(
        thread_route
            .into_iter()
            .chain([
                value_row("Switching provider", "Hands over a summary", bump),
                value_row("Switching account", "Keeps the full conversation", bump),
                value_row("Switches happen", "After the current turn", bump),
            ])
            .map(IntoElement::into_any_element),
    );
    col()
        .gap(px(24.0))
        .child(section("ROUTE AND HANDOFF", route_card))
        .child(section(
            "MODEL APPROVALS",
            col()
                .gap(px(12.0))
                .child(render_policy_list(session, bump, cx))
                .child(render_editor(session, bump, cx)),
        ))
}

fn quota_label(pct: Option<u32>) -> String {
    match pct {
        Some(pct) => format!("Needs at least {pct}% quota left"),
        None => "No quota limit".to_owned(),
    }
}

fn render_policy_list(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let policies = session.model_approval_policies();
    if policies.is_empty() {
        return components::card().child(components::empty_state(
            "shield-check",
            "No approval rules yet",
            "Add a rule below to be asked before an agent uses a specific model.",
        ));
    }
    let rows: Vec<AnyElement> = policies
        .into_iter()
        .map(|policy| render_policy_row(policy, session.dev_mode, bump, cx).into_any_element())
        .collect();
    rows_card(rows)
}

fn render_policy_row(
    policy: &v1::ModelApprovalPolicy,
    dev_mode: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (role, model) = (policy.role_key.clone(), policy.model_key.clone());
    let revision = policy.policy_revision.max(1);
    let require = policy.require_owner_approval;
    let quota = policy.min_remaining_quota_pct;
    let toggled = v1::ModelApprovalPolicy {
        require_owner_approval: !require,
        policy_revision: revision,
        ..policy.clone()
    };
    let strict = strict_default_model_policy(&role, &model, revision);

    let toggle = switch(
        SharedString::from(format!("model-policy-toggle-{role}-{model}")),
        require,
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.set_model_approval_policy(toggled.clone(), cx);
    }));
    let reset = components::ghost_button(
        SharedString::from(format!("model-policy-reset-{role}-{model}")),
        "Use strict",
    )
    .tooltip(components::text_tooltip(
        "Go back to always asking for approval",
    ))
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        s.set_model_approval_policy(strict.clone(), cx);
    }));
    let listed = policy.clone();
    let edit = components::ghost_button(
        SharedString::from(format!("model-policy-edit-{role}-{model}")),
        "Edit",
    )
    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| edit_listed_rule(&listed, cx)));
    let mut detail = quota_label(quota);
    if dev_mode {
        detail = format!("{detail} · rev {}", policy.policy_revision);
    }
    setting_row(
        format!("{role} on {model}"),
        Some(detail.into()),
        row()
            .gap(px(6.0))
            .child(edit)
            .child(reset)
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Ask first",
            ))
            .child(toggle),
        bump,
    )
}

fn render_editor(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let role_input = model_role_input(cx);
    let model_input = model_key_input(cx);
    let editor = rule_editor(cx.entity_id(), cx).clone();
    let blocked = editor.blocked(session);

    let quota = components::segmented(QUOTA_PRESETS.into_iter().map(|pct| {
        let wanted = (pct != 0).then_some(pct);
        let label = if pct == 0 {
            "Off".to_owned()
        } else {
            format!("{pct}%")
        };
        let segment = components::segment(
            SharedString::from(format!("model-policy-quota-{pct}")),
            label,
            editor.min_quota_pct() == wanted,
        );
        match blocked {
            Some(reason) => segment
                .text_color(theme::DISABLED)
                .cursor_not_allowed()
                .tooltip(components::text_tooltip(reason)),
            None => segment.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                edit_rule_values(s, None, Some(wanted), cx);
            })),
        }
    }));
    let require = editor.require_approval();
    let require_switch = match blocked {
        Some(reason) => switch_locked("model-policy-require-toggle", require, reason),
        None => switch("model-policy-require-toggle", require).on_click(cx.listener(
            move |s, _: &ClickEvent, _, cx| edit_rule_values(s, Some(!require), None, cx),
        )),
    }
    .debug_selector(|| "model-policy-require-toggle".to_owned());
    let save = match blocked {
        Some(reason) => components::disabled_cta("model-policy-save", "Save rule", reason),
        None => components::primary_button("model-policy-save", "Save rule")
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| save_rule(s, cx))),
    }
    .debug_selector(|| "model-policy-save".to_owned());
    let strict = match editor.strict_blocked(session) {
        Some(reason) => {
            components::disabled_cta("model-policy-reset-form", "Use strict default", reason)
        }
        None => components::secondary_button("model-policy-reset-form", "Use strict default")
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                let _ = reset_model_policy_editor_to_strict(s, cx);
            })),
    };
    let load = match editor.load_blocked() {
        Some(reason) => {
            components::disabled_cta("model-policy-refresh", "Load current rule", reason)
        }
        None => components::secondary_button("model-policy-refresh", "Load current rule")
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| load_typed_rule(s, cx))),
    }
    .debug_selector(|| "model-policy-refresh".to_owned());

    let mut footer = col()
        .gap(px(12.0))
        .p(px(16.0))
        .child(row().gap(px(8.0)).child(save).child(load).child(strict));
    if let Some(reason) = blocked {
        footer = footer.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            reason,
        ));
    }
    if let Some(error) = editor.error {
        footer = footer.child(notice(Tone::Danger, error, bump));
    }
    if let Some(done) = editor.notice {
        footer = footer.child(notice(Tone::Positive, done, bump));
    }
    rows_card(
        [
            col()
                .gap(px(12.0))
                .p(px(16.0))
                .child(components::title(
                    theme::size::NODE_TITLE + bump,
                    "Add or change a rule",
                ))
                .child(
                    row()
                        .gap(px(12.0))
                        .child(field("Role", role_input, bump))
                        .child(field("Model", model_input, bump)),
                ),
            setting_row(
                "Ask me first",
                Some("The agent waits for your approval before it uses this model.".into()),
                require_switch,
                bump,
            ),
            setting_row("Keep this much quota free", None, quota, bump),
            footer,
        ]
        .map(IntoElement::into_any_element),
    )
}
