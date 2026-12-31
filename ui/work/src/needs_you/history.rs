//! Resolved model approvals and the policies that no longer ask.

use gpui::{
    AnyElement, ClickEvent, Context, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, px,
};

use super::card::{history_row, row, section_heading};
use super::model_approval::open_approval_rule;
use super::{
    MAX_VISIBLE_REVERSE_ITEMS, NeedsYouUiState, format_model_approval_labels, request_id,
    resolved_model_approvals, visible_slice_len,
};
use crate::v1;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

fn outcome(resolution: &v1::RequestResolution) -> (&'static str, Tone) {
    use v1::ApprovalDecision::{AllowOnce, AllowScope, Deny};
    match resolution.answer.as_ref().and_then(|a| a.answer.as_ref()) {
        Some(v1::request_answer::Answer::Approval(raw))
            if *raw == AllowOnce as i32 || *raw == AllowScope as i32 =>
        {
            ("Approved", Tone::Positive)
        }
        Some(v1::request_answer::Answer::Approval(raw)) if *raw == Deny as i32 => {
            ("Used standard model", Tone::Neutral)
        }
        _ => ("Resolved", Tone::Neutral),
    }
}

fn edit_policy_button(
    id: String,
    role: &str,
    model: &str,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (role, model) = (role.to_owned(), model.to_owned());
    components::ghost_button(SharedString::from(id), "Edit policy")
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            open_approval_rule(s, role.clone(), model.clone(), cx);
        }))
        .into_any_element()
}

fn require_approval_button(
    id: String,
    policy: v1::ModelApprovalPolicy,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    components::secondary_button(SharedString::from(id), "Require approval")
        .flex_none()
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.set_model_approval_policy(policy.clone(), cx);
        }))
        .into_any_element()
}

/// "Show all" control for a capped list; `None` when everything already fits.
pub(super) fn cap_toggle(
    id: &'static str,
    total: usize,
    expanded: bool,
    toggle: fn(&mut NeedsYouUiState),
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let label = if expanded {
        "Show fewer".to_owned()
    } else {
        format!("Show all ({total})")
    };
    (total > MAX_VISIBLE_REVERSE_ITEMS).then(|| {
        row()
            .child(components::ghost_button(id, label).on_click(cx.listener(
                move |_, _: &ClickEvent, _, cx| {
                    toggle(cx.default_global::<NeedsYouUiState>());
                    cx.notify();
                },
            )))
            .into_any_element()
    })
}

fn row_text(title: String, meta: AnyElement, bump: f32) -> (AnyElement, AnyElement) {
    let title = components::text(theme::size::NODE_TITLE + bump, theme::INK, title);
    (title.into_any_element(), meta)
}

pub(super) fn render_model_history(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let scope = session.needs_scope();
    let resolved: Vec<_> = resolved_model_approvals(&session.snapshot)
        .into_iter()
        .filter(|(req, _, _)| session.request_in_scope(req, &scope))
        .collect();
    let relaxed: Vec<&v1::ModelApprovalPolicy> = session
        .model_approval_policies()
        .into_iter()
        .filter(|policy| !policy.require_owner_approval)
        .collect();
    if resolved.is_empty() && relaxed.is_empty() {
        return None;
    }
    let (show_recent, show_relaxed) = cx
        .try_global::<NeedsYouUiState>()
        .map(|ui| (ui.show_all_recent_decisions, ui.show_all_relaxed_policies))
        .unwrap_or_default();
    let mut section = gpui::div().flex().flex_col().gap(px(8.0)).pt(px(8.0));

    if !resolved.is_empty() {
        let total = resolved.len();
        let shown = visible_slice_len(total, show_recent, MAX_VISIBLE_REVERSE_ITEMS);
        let mut list = components::card();
        for (idx, (req, body, resolution)) in resolved.into_iter().take(shown).enumerate() {
            let id = request_id(req);
            let labels = format_model_approval_labels(body);
            let title = match labels.allow_label.as_str() {
                "Allow model" => format!("{} for {}", labels.fallback_label, body.role_key),
                label => format!("{label} · {}", labels.fallback_label),
            };
            let model_key = body
                .binding
                .as_ref()
                .map(|b| b.selected_model.clone())
                .unwrap_or_default();
            let current = session.model_approval_policy(&body.role_key, &model_key);
            let (label, tone) = outcome(resolution);
            let mut controls = vec![
                components::state_pill(label, tone.fg(), tone.fill()).into_any_element(),
                edit_policy_button(
                    format!("recent-model-edit-{id}"),
                    &body.role_key,
                    &model_key,
                    cx,
                ),
            ];
            if let Some(policy) = current.filter(|p| !p.require_owner_approval) {
                let policy_revision = if policy.policy_revision > 0 {
                    policy.policy_revision
                } else {
                    labels.policy_revision.max(1)
                };
                controls.push(require_approval_button(
                    format!("recent-model-require-{id}"),
                    v1::ModelApprovalPolicy {
                        role_key: body.role_key.clone(),
                        model_key,
                        require_owner_approval: true,
                        min_remaining_quota_pct: policy.min_remaining_quota_pct,
                        policy_revision,
                    },
                    cx,
                ));
            }
            let meta = components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                labels.route_spec.clone(),
            );
            let (title, meta) = row_text(title, meta.into_any_element(), bump);
            if idx > 0 {
                list = list.child(components::hairline_h());
            }
            list = list.child(history_row(title, meta, controls));
        }
        section = section
            .child(section_heading("Recent model approvals", total))
            .child(list)
            .children(cap_toggle(
                "reverse-recent-toggle",
                total,
                show_recent,
                |ui| ui.show_all_recent_decisions = !ui.show_all_recent_decisions,
                cx,
            ));
    }

    if !relaxed.is_empty() {
        let total = relaxed.len();
        let shown = visible_slice_len(total, show_relaxed, MAX_VISIBLE_REVERSE_ITEMS);
        let mut list = components::card();
        for (idx, policy) in relaxed.into_iter().take(shown).enumerate() {
            let key = format!("{}-{}", policy.role_key, policy.model_key);
            let controls = vec![
                edit_policy_button(
                    format!("relaxed-policy-edit-{key}"),
                    &policy.role_key,
                    &policy.model_key,
                    cx,
                ),
                require_approval_button(
                    format!("relaxed-policy-require-{key}"),
                    v1::ModelApprovalPolicy {
                        role_key: policy.role_key.clone(),
                        model_key: policy.model_key.clone(),
                        require_owner_approval: true,
                        min_remaining_quota_pct: policy.min_remaining_quota_pct,
                        policy_revision: policy.policy_revision.max(1),
                    },
                    cx,
                ),
            ];
            let meta = components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Allowed without asking you",
            );
            let (title, meta) = row_text(
                format!("{} · {}", policy.role_key, policy.model_key),
                meta.into_any_element(),
                bump,
            );
            if idx > 0 {
                list = list.child(components::hairline_h());
            }
            list = list.child(history_row(title, meta, controls));
        }
        section = section
            .child(section_heading("Always allowed", total))
            .child(list)
            .children(cap_toggle(
                "reverse-relaxed-toggle",
                total,
                show_relaxed,
                |ui| ui.show_all_relaxed_policies = !ui.show_all_relaxed_policies,
                cx,
            ));
    }
    Some(section.into_any_element())
}
