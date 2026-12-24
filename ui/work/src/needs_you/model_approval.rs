//! Approval card for a scarce model, with its policy shortcuts.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement,
};

use super::card::{RequestCard, SourceInfo, body_text, confirm_button, detail_block};
use super::selection::CardMark;
use super::{format_model_approval_labels, request_id};
use crate::v1;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::theme;
use akort_ui_session::request_text::display_effort;
use akort_ui_session::session::{DesktopSession, SettingsAnchor, SettingsPage};

/// The rule the request was judged by, in Models.
pub(super) fn open_approval_rule(
    session: &mut DesktopSession,
    role: String,
    model: String,
    cx: &mut Context<DesktopSession>,
) {
    let anchor = SettingsAnchor::RoleModel { role, model };
    session.open_settings_at(SettingsPage::Models, anchor, cx);
}

fn route_details(
    labels: &super::ModelApprovalLabels,
    req_id: &str,
    bump: f32,
) -> Option<AnyElement> {
    let route = labels.route_spec.trim();
    let account = labels.account_id.trim();
    if route.is_empty() && account.is_empty() {
        return None;
    }
    let mut block = detail_block()
        .id(SharedString::from(format!(
            "model-approval-detail-{req_id}"
        )))
        .tooltip(components::text_tooltip(format!(
            "Account generation {} · policy revision {}",
            labels.account_generation, labels.policy_revision
        )));
    if !route.is_empty() {
        block = block.child(components::mono(
            theme::size::MONO_LOG + bump,
            theme::BODY,
            route.to_owned(),
        ));
    }
    if !account.is_empty() {
        block = block.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            format!("Account {account}"),
        ));
    }
    Some(block.into_any_element())
}

pub(super) fn model_approval_card(
    session: &DesktopSession,
    req: &v1::OwnerRequest,
    source: SourceInfo,
    body: &v1::ModelApprovalBody,
    mark: CardMark,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> RequestCard {
    let req_id = request_id(req);
    let labels = format_model_approval_labels(body);
    let role_key = body.role_key.clone();
    let model_key = body
        .binding
        .as_ref()
        .map(|binding| binding.selected_model.clone())
        .unwrap_or_default();

    let allow_id = format!("model-approval-allow-{req_id}");
    let allow = match body.binding.clone() {
        None => components::disabled_cta(
            SharedString::from(allow_id),
            labels.allow_label.clone(),
            "This request doesn't say which route to authorize.",
        )
        .into_any_element(),
        Some(binding) => {
            let approve_id = req_id.clone();
            confirm_button(allow_id, labels.allow_label.clone(), mark)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.approve_model(&approve_id, binding.clone(), cx);
                }))
                .into_any_element()
        }
    };
    let deny_id = req_id.clone();
    let fallback = components::secondary_button(
        SharedString::from(format!("model-approval-fallback-{req_id}")),
        labels.fallback_label.clone(),
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.deny_model(&deny_id, cx)));

    let policy = session.model_approval_policy(&role_key, &model_key);
    let policy_revision = policy
        .map(|p| p.policy_revision)
        .filter(|revision| *revision > 0)
        .unwrap_or(labels.policy_revision);
    let min_remaining_quota_pct = policy.and_then(|p| p.min_remaining_quota_pct);
    let auto_id = SharedString::from(format!("model-approval-auto-allow-{req_id}"));
    let auto_allow = if policy.is_none_or(|p| p.require_owner_approval) {
        let (role_key, model_key) = (role_key.clone(), model_key.clone());
        components::ghost_button(auto_id, "Always allow")
            .tooltip(components::text_tooltip(
                "Stop asking for this role and model",
            ))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.set_model_approval_policy(
                    v1::ModelApprovalPolicy {
                        role_key: role_key.clone(),
                        model_key: model_key.clone(),
                        require_owner_approval: false,
                        min_remaining_quota_pct,
                        policy_revision,
                    },
                    cx,
                );
            }))
            .into_any_element()
    } else {
        components::disabled_cta(
            auto_id,
            "Always allow",
            "Approval is already off for this role and model.",
        )
        .into_any_element()
    };
    let rule = (role_key.clone(), model_key.clone());
    let edit_policy = components::ghost_button(
        SharedString::from(format!("model-approval-edit-policy-{req_id}")),
        "Edit policy",
    )
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        open_approval_rule(s, rule.0.clone(), rule.1.clone(), cx);
    }));

    let model = if model_key.trim().is_empty() {
        "this model"
    } else {
        model_key.trim()
    };
    let role = if role_key.trim().is_empty() {
        "this role"
    } else {
        role_key.trim()
    };
    let mut facts = Vec::new();
    if let Some(binding) = body.binding.as_ref() {
        facts.push(display_effort(&binding.reasoning_effort).map_or_else(
            || "Default effort".to_owned(),
            |effort| format!("Effort {effort}"),
        ));
    }
    if !body.primary_model.trim().is_empty() {
        facts.push(format!("Standard model is {}", body.primary_model.trim()));
    }
    let mut parts = Vec::new();
    if !facts.is_empty() {
        parts.push(body_text(facts.join(" · "), bump));
    }
    parts.extend(route_details(&labels, &req_id, bump));

    RequestCard {
        source,
        source_id: format!("model-approval-source-{req_id}"),
        kind: "Model approval",
        tone: Tone::Neutral,
        blocking: req.blocking,
        mark,
        title: format!("Use {model} for {role}?"),
        body: parts,
        actions: vec![
            edit_policy.into_any_element(),
            auto_allow,
            fallback.into_any_element(),
            allow,
        ],
    }
}
