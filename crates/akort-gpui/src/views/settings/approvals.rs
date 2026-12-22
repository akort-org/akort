//! Default route, handoff behaviour and model approval policies.

use super::approval_rule::{dispatch_model_policy_update, model_key_input, model_role_input};
use super::widgets::{col, field, notice, row, rows_card, section, setting_row, switch, value_row};
use super::*;
use crate::components::Tone;

pub(super) fn render_approvals_tab(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let route_card = rows_card(
        [
            value_row(
                "New threads start on",
                active_default_route_summary(session),
                bump,
            ),
            value_row("Switching provider", "Hands over a summary", bump),
            value_row("Switching account", "Keeps the full conversation", bump),
            value_row("Switches happen", "After the current turn", bump),
        ]
        .map(IntoElement::into_any_element),
    );
    col()
        .gap(px(24.0))
        .child(section("DEFAULT ROUTE AND HANDOFF", route_card))
        .child(section(
            "MODEL APPROVALS",
            col()
                .gap(px(12.0))
                .child(render_policy_list(session, bump, cx))
                .child(render_editor(bump, cx)),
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
    let (edit_role, edit_model) = (role.clone(), model.clone());
    let edit = components::ghost_button(
        SharedString::from(format!("model-policy-edit-{role}-{model}")),
        "Edit",
    )
    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
        let ui = cx.default_global::<SettingsUiState>();
        ui.model_role_draft = edit_role.clone();
        ui.model_model_draft = edit_model.clone();
        ui.model_require_approval = require;
        ui.model_min_quota_pct = quota;
        ui.model_policy_error = None;
        ui.model_policy_notice = None;
        let role_input = model_role_input(cx);
        role_input.update(cx, |field, cx| field.sync_external(&edit_role, cx));
        let model_input = model_key_input(cx);
        model_input.update(cx, |field, cx| field.sync_external(&edit_model, cx));
        cx.notify();
    }));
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

fn render_editor(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let role_input = model_role_input(cx);
    let model_input = model_key_input(cx);
    let ui = cx.default_global::<SettingsUiState>().clone();

    let quota = components::segmented(QUOTA_PRESETS.into_iter().map(|pct| {
        let wanted = (pct != 0).then_some(pct);
        let label = if pct == 0 {
            "Off".to_owned()
        } else {
            format!("{pct}%")
        };
        components::segment(
            SharedString::from(format!("model-policy-quota-{pct}")),
            label,
            ui.model_min_quota_pct == wanted,
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.default_global::<SettingsUiState>().model_min_quota_pct = wanted;
            cx.notify();
        }))
    }));
    let require = switch("model-policy-require-toggle", ui.model_require_approval).on_click(
        cx.listener(|_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<SettingsUiState>();
            ui.model_require_approval = !ui.model_require_approval;
            cx.notify();
        }),
    );
    let save = components::primary_button("model-policy-save", "Save rule")
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| save_policy_draft(s, cx)));
    let strict = components::secondary_button("model-policy-reset-form", "Use strict default")
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            let _ = reset_model_policy_editor_to_strict(s, cx);
        }));
    let refresh = components::ghost_button("model-policy-refresh", "Load current rule")
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| refresh_policy_draft(s, cx)));

    let mut footer = col()
        .gap(px(12.0))
        .p(px(16.0))
        .child(row().gap(px(8.0)).child(save).child(strict).child(refresh));
    if let Some(error) = ui.model_policy_error {
        footer = footer.child(notice(Tone::Danger, error, bump));
    }
    if let Some(done) = ui.model_policy_notice {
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
                require,
                bump,
            ),
            setting_row("Keep this much quota free", None, quota, bump),
            footer,
        ]
        .map(IntoElement::into_any_element),
    )
}

fn save_policy_draft(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<SettingsUiState>().clone();
    let role = ui.model_role_draft.trim().to_owned();
    let model = ui.model_model_draft.trim().to_owned();
    let loaded = s
        .model_approval_policy(&role, &model)
        .map_or(0, |p| p.policy_revision);
    let draft = ModelPolicyDraft {
        role_key: role,
        model_key: model,
        require_owner_approval: ui.model_require_approval,
        min_remaining_quota_pct: ui.model_min_quota_pct,
        policy_revision: loaded.max(1),
    };
    match build_model_approval_policy(&draft) {
        Ok(policy) => {
            let name = format!("{} on {}", policy.role_key, policy.model_key);
            let pending = format!("Saving the rule for {name}…");
            let done = format!("Saved the rule for {name}");
            dispatch_model_policy_update(s, policy, pending, done, cx);
        }
        Err(error) => {
            let ui = cx.default_global::<SettingsUiState>();
            ui.model_policy_notice = None;
            ui.model_policy_error = Some(error);
            cx.notify();
        }
    }
}

fn refresh_policy_draft(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<SettingsUiState>();
    let role = ui.model_role_draft.trim().to_owned();
    let model = ui.model_model_draft.trim().to_owned();
    ui.model_policy_notice = None;
    if role.is_empty() || model.is_empty() {
        ui.model_policy_error = Some("Enter a role and a model first".to_owned());
        cx.notify();
    } else {
        ui.model_policy_error = None;
        cx.notify();
        s.refresh_model_approval_policy(&role, &model, cx);
    }
}
