//! The reasoning effort of each route in a role's order.

use super::models_menu::{MenuItem, menu};
use super::models_text::route_title;
use super::role_chain::edit_chain;
use super::*;
use akort_ui_session::effort;

/// The route as the daemon looks up its model: without a host it is this machine.
fn on_its_host(route: &ChainDraft) -> v1::RouteTarget {
    let mut target = chain_draft_to_route(route);
    if target.environment_id == ENV_LOCAL {
        target.environment_id.clear();
    }
    target
}

fn is_same_route(a: &ChainDraft, b: &ChainDraft) -> bool {
    a.environment_id == b.environment_id
        && a.harness_key == b.harness_key
        && a.model_key == b.model_key
        && a.pool_key == b.pool_key
}

/// Whether another entry is this route with `key`; saving would merge the two.
fn is_taken(draft: &PolicyDraft, idx: usize, key: Option<&str>) -> bool {
    draft.chain.iter().enumerate().any(|(at, other)| {
        at != idx && is_same_route(other, &draft.chain[idx]) && other.effort_key.as_deref() == key
    })
}

pub(super) fn try_set_effort(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
    key: Option<String>,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft)
        || idx >= draft.chain.len()
        || draft.chain[idx].effort_key == key
        || is_taken(draft, idx, key.as_deref())
    {
        return false;
    }
    draft.chain[idx].effort_key = key;
    draft.mark_chain_edited();
    true
}

/// Why an edited order cannot be saved: a route names an effort its model does not publish.
pub(super) fn unsupported_effort(snapshot: &StoreSnapshot, draft: &PolicyDraft) -> Option<String> {
    let route = draft
        .chain
        .iter()
        .filter(|_| draft.chain_dirty)
        .find(|route| effort::refusal(snapshot, &on_its_host(route)).is_some())?;
    let title = route_title(snapshot, route);
    Some(format!(
        "{title} does not support the chosen effort. Choose another effort before saving"
    ))
}

/// The effort of route `idx`, drawn only when its model publishes some or one is stored.
pub(super) fn render_effort(
    session: &DesktopSession,
    role_key: &str,
    draft: &PolicyDraft,
    idx: usize,
    blocked: Option<&'static str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let route = &draft.chain[idx];
    let selected = route.effort_key.as_deref();
    let choices = effort::choices_for(&session.snapshot, Some(&on_its_host(route)), selected);
    let chosen = effort::selected_choice(&choices, selected)?;
    let id = SharedString::from(format!("models-route-effort-{idx}"));
    let selector = id.clone();
    let color = if !chosen.is_supported {
        theme::DANGER
    } else if blocked.is_some() {
        theme::DISABLED
    } else {
        theme::BODY
    };
    let trigger = row()
        .id(gpui::ElementId::from(id.clone()))
        .debug_selector(move || selector.to_string())
        .flex_none()
        .gap(px(4.0))
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(theme::radius::BTN))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            color,
            format!("Effort: {}", chosen.label),
        ))
        .child(components::icon("chevron-down", 12.0, theme::TERTIARY));
    if let Some(reason) = blocked {
        return Some(
            trigger
                .cursor_not_allowed()
                .tooltip(components::text_tooltip(reason))
                .into_any_element(),
        );
    }
    let items = choices
        .iter()
        .filter(|choice| choice.is_supported && !is_taken(draft, idx, choice.key.as_deref()))
        .map(|choice| {
            let item = MenuItem {
                label: choice.label.clone().into(),
                detail: None,
                active: *choice == *chosen,
            };
            (item, choice.key.clone())
        })
        .collect();
    let role_key = role_key.to_owned();
    let trigger = trigger.cursor_pointer().hover(|s| s.bg(theme::RAISED));
    Some(
        menu(
            session,
            id,
            trigger,
            items,
            move |s, key: Option<String>, cx| {
                edit_chain(
                    s,
                    &role_key,
                    |snapshot, role, draft| try_set_effort(snapshot, role, draft, idx, key),
                    cx,
                );
            },
            bump,
            cx,
        )
        .into_any_element(),
    )
}

#[cfg(test)]
mod tests;
