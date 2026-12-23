//! Models: each role's route order and rules, and the approval rules per model.

use super::*;
use crate::session::SettingsAnchor;
use crate::views::settings::approvals;
use crate::views::settings::page::first_time;
use crate::views::settings::parts::{anchor_target, page_title};

/// Shows the role, and the approval rule, that a deep link names.
fn follow_anchor(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let (role, model) = match &session.settings_anchor {
        Some(SettingsAnchor::Role(role)) => (role, None),
        Some(SettingsAnchor::RoleModel { role, model }) => (role, Some(model)),
        _ => return,
    };
    let seq = session.settings_visit_seq();
    if !first_time(session.entity_id, seq, "models-role", cx) {
        return;
    }
    match roles::ROLES
        .into_iter()
        .find(|known| known.eq_ignore_ascii_case(role.trim()))
    {
        Some(known) => ui_state().lock().selected_role = known.to_owned(),
        None => tracing::warn!(role, "a link to Models names a role without route rules"),
    }
    if let Some(model) = model {
        approvals::open_rule(session, role, model, cx);
    }
}

pub(in crate::views) fn render_models(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    follow_anchor(session, cx);
    let rules = roles::render_roles(session, bump, cx);
    let approvals = approvals::render_approvals(session, bump, cx);
    let (rules, approvals) = match &session.settings_anchor {
        Some(anchor @ SettingsAnchor::Role(_)) => {
            (anchor_target(session, anchor, rules, cx), approvals)
        }
        Some(anchor @ SettingsAnchor::RoleModel { .. }) => {
            (rules, anchor_target(session, anchor, approvals, cx))
        }
        _ => (rules, approvals),
    };
    col()
        .gap(px(24.0))
        .child(page_title("Models", None, None, bump))
        .child(rules)
        .child(approvals)
}
