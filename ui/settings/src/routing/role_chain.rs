//! The ordered routes of an open role: numbered rows, their approval rules, and "Add model".

use super::models_menu::{MenuItem, menu};
use super::models_text::{route_detail, route_title, rule_model_label};
use super::*;
use crate::settings::approvals::{RuleSlot, rule_controls, rule_menu};
use crate::settings::parts::anchor_target;
use akort_ui_session::session::SettingsAnchor;

const MAX_ROUTES: usize = 6;
/// Below this content width a route's controls go under its name.
pub(super) const ONE_LINE_MIN_W: f32 = 720.0;

type ChainEdit = fn(&StoreSnapshot, &str, &mut PolicyDraft, usize) -> bool;

/// Runs a chain edit on the role's draft; edits that the stored order rules out change nothing.
pub(super) fn edit_chain(
    session: &DesktopSession,
    role_key: &str,
    edit: impl FnOnce(&StoreSnapshot, &str, &mut PolicyDraft) -> bool,
    cx: &mut Context<DesktopSession>,
) {
    let ui = models_ui(cx.entity_id(), cx);
    let Some(draft) = ui.drafts.get_mut(role_key) else {
        tracing::warn!(role_key, "an edit to a role that is not shown was ignored");
        return;
    };
    if edit(&session.snapshot, role_key, draft) {
        cx.notify();
    }
}

fn chain_action(
    (name, icon_name, tip): (&'static str, &'static str, &'static str),
    edit: ChainEdit,
    idx: usize,
    role_key: &str,
    blocked: Option<&'static str>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let id = SharedString::from(format!("models-route-{name}-{idx}"));
    if let Some(reason) = blocked {
        return frame::disabled_icon_button(id, icon_name, reason).into_any_element();
    }
    let role_key = role_key.to_owned();
    let selector = id.clone();
    components::icon_button(id, icon_name, false)
        .debug_selector(move || selector.to_string())
        .tooltip(components::text_tooltip(tip))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            edit_chain(
                s,
                &role_key,
                |snapshot, role, draft| edit(snapshot, role, draft, idx),
                cx,
            );
        }))
        .into_any_element()
}

/// A role with stored rules always keeps one route; the host refuses rules without any.
fn is_only_stored_route(draft: &PolicyDraft) -> bool {
    draft.base.is_some() && draft.chain.len() <= 1
}

/// One row: what it is on the left, its rule and actions on the right or, when narrow, below.
fn rule_row(
    number: Option<usize>,
    (title, detail): (String, String),
    controls: Option<Div>,
    actions: Vec<AnyElement>,
    one_line: bool,
    bump: f32,
) -> Div {
    let line = row()
        .gap(px(12.0))
        .children(number.map(|number| {
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::MUTED,
                number.to_string(),
            )
            .flex_none()
            .w(px(12.0))
        }))
        .child(title_block(title, Some(detail.into()), bump));
    let actions = row().flex_none().children(actions);
    let frame = col().min_h(px(48.0)).px(px(12.0)).py(px(6.0));
    if one_line {
        return frame.justify_center().child(
            line.children(controls.map(|controls| controls.mr(px(8.0))))
                .child(actions),
        );
    }
    let indent = if number.is_some() { 24.0 } else { 0.0 };
    frame
        .gap(px(6.0))
        .child(line.child(actions))
        .children(controls.map(|controls| controls.ml(px(indent)).flex_wrap()))
}

pub(super) fn render_routes(
    session: &DesktopSession,
    role_key: &str,
    draft: &PolicyDraft,
    width: f32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let quiet = |text: &'static str| {
        row()
            .min_h(px(48.0))
            .px(px(12.0))
            .child(components::metadata(theme::size::CHROME + bump, text))
    };
    match route_list(session, role_key, cx) {
        RouteList::Loading => {
            return rows_card([quiet("Loading the models of this role")
                .debug_selector(|| "models-routes-loading".to_owned())
                .into_any_element()]);
        }
        RouteList::Failed => {
            let key = role_key.to_owned();
            let retry = components::ghost_button("models-routes-retry", "Try again")
                .debug_selector(|| "models-routes-retry".to_owned())
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    role_entries::retry_route_list(s, &key, cx);
                }));
            return rows_card([quiet("The models of this role did not load")
                .gap(px(8.0))
                .child(retry)
                .into_any_element()]);
        }
        RouteList::Loaded => {}
    }
    let blocked = (!chain_edits_ready(&session.snapshot, role_key, draft))
        .then_some(role_save::ROLE_RULES_CHANGED);
    let linked = match &session.settings_anchor {
        Some(anchor @ SettingsAnchor::RoleModel { role, model })
            if models_text::role_key(role) == role_key =>
        {
            draft
                .chain
                .iter()
                .position(|route| route.model_key == model.trim())
                .map(|at| (at, anchor))
        }
        _ => None,
    };
    let last = draft.chain.len().saturating_sub(1);
    let mut rows: Vec<AnyElement> = Vec::with_capacity(draft.chain.len() + 1);
    for (idx, route) in draft.chain.iter().enumerate() {
        let rule = RuleSlot {
            role: role_key.to_owned(),
            model: route.model_key.clone(),
            slot: format!("route-{idx}"),
        };
        let has_rule = !route.model_key.is_empty();
        let controls = has_rule.then(|| rule_controls(session, &rule, bump, cx));
        let only = is_only_stored_route(draft).then_some("A role needs at least one model");
        let first = (idx == 0).then_some("Already the first model");
        let end = (idx == last).then_some("Already the last model");
        let mut actions: Vec<AnyElement> =
            role_effort::render_effort(session, role_key, draft, idx, blocked, bump, cx)
                .into_iter()
                .collect();
        actions.extend([
            chain_action(
                ("up", "arrow-up", "Move up"),
                try_move_fallback_up,
                idx,
                role_key,
                blocked.or(first),
                cx,
            ),
            chain_action(
                ("down", "arrow-down", "Move down"),
                try_move_fallback_down,
                idx,
                role_key,
                blocked.or(end),
                cx,
            ),
            chain_action(
                ("remove", "x", "Remove model"),
                try_remove_fallback_entry,
                idx,
                role_key,
                blocked.or(only),
                cx,
            ),
        ]);
        if has_rule {
            actions.extend(rule_menu(session, &rule, bump, cx).map(IntoElement::into_any_element));
        }
        let text = (
            route_title(&session.snapshot, route),
            route_detail(&session.snapshot, route),
        );
        let line = rule_row(
            Some(idx + 1),
            text,
            controls,
            actions,
            width >= ONE_LINE_MIN_W,
            bump,
        )
        .debug_selector(move || format!("models-route-{idx}"));
        rows.push(match linked {
            Some((at, anchor)) if at == idx => {
                anchor_target(session, anchor, line, cx).into_any_element()
            }
            _ => line.into_any_element(),
        });
    }
    rows.push(render_add_model(
        session, role_key, draft, blocked, bump, cx,
    ));
    rows_card(rows)
}

fn render_add_model(
    session: &DesktopSession,
    role_key: &str,
    draft: &PolicyDraft,
    blocked: Option<&'static str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let choices = available_routes(&session.snapshot, draft);
    let blocked = blocked
        .or((draft.chain.len() >= MAX_ROUTES).then_some("A role can have up to 6 models"))
        .or(choices
            .is_empty()
            .then_some("No other models are available to add"));
    let color = if blocked.is_some() {
        theme::DISABLED
    } else {
        theme::BODY
    };
    let trigger = row()
        .id("models-add")
        .debug_selector(|| "models-add".to_owned())
        .gap(px(8.0))
        .h(px(40.0))
        .px(px(12.0))
        .child(components::icon("plus", 12.0, color))
        .child(components::text(
            theme::size::CHROME + bump,
            color,
            "Add model",
        ));
    if let Some(reason) = blocked {
        return trigger
            .cursor_not_allowed()
            .tooltip(components::text_tooltip(reason))
            .into_any_element();
    }
    let items = choices
        .into_iter()
        .map(|route| {
            let item = MenuItem {
                label: route_title(&session.snapshot, &route).into(),
                detail: Some(route_detail(&session.snapshot, &route).into()),
                active: false,
            };
            (item, route)
        })
        .collect();
    let role_key = role_key.to_owned();
    menu(
        session,
        "models-add",
        trigger.cursor_pointer().hover(|s| s.bg(theme::RAISED)),
        items,
        move |s, route, cx| {
            edit_chain(
                s,
                &role_key,
                |snapshot, role, draft| try_add_fallback_entry(snapshot, role, draft, route),
                cx,
            );
        },
        bump,
        cx,
    )
    .into_any_element()
}

/// Rules of the role for models that are not in its order.
pub(super) fn render_other_rules(
    session: &DesktopSession,
    role_key: &str,
    draft: &PolicyDraft,
    width: f32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    // Until the order is loaded nobody can tell which rules are outside it.
    if route_list(session, role_key, cx) != RouteList::Loaded {
        return None;
    }
    let chain = draft.models();
    let anchor = match &session.settings_anchor {
        Some(anchor @ SettingsAnchor::RoleModel { role, model })
            if models_text::role_key(role) == role_key && !model.trim().is_empty() =>
        {
            Some((anchor, model.trim()))
        }
        _ => None,
    };
    let linked = anchor.map(|(_, model)| model);
    let others = approvals::other_rules(session, role_key, &chain, linked, cx);
    let unread: Vec<String> = approvals::unread_rules(session.entity_id, role_key, cx)
        .into_iter()
        .filter(|model| !chain.contains(model) && !others.contains(model))
        .collect();
    let mut rows: Vec<AnyElement> = Vec::new();
    for (idx, model) in others.into_iter().enumerate() {
        let is_linked = linked == Some(model.as_str());
        let title = rule_model_label(&session.snapshot, &model);
        let rule = RuleSlot {
            role: role_key.to_owned(),
            model,
            slot: format!("other-{idx}"),
        };
        let controls = rule_controls(session, &rule, bump, cx);
        let more = rule_menu(session, &rule, bump, cx).map(IntoElement::into_any_element);
        let line = rule_row(
            None,
            (title, "Applies when an agent is switched to it".to_owned()),
            Some(controls),
            more.into_iter().collect(),
            width >= ONE_LINE_MIN_W,
            bump,
        )
        .debug_selector(move || format!("models-other-{idx}"));
        rows.push(match anchor {
            Some((anchor, _)) if is_linked => {
                anchor_target(session, anchor, line, cx).into_any_element()
            }
            _ => line.into_any_element(),
        });
    }
    if !unread.is_empty() {
        let role = role_key.to_owned();
        let retry = components::ghost_button("models-other-retry", "Try again")
            .debug_selector(|| "models-other-retry".to_owned())
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                approvals::load_rules(s, &role, unread.clone(), true, cx);
                cx.notify();
            }));
        rows.push(
            row()
                .gap(px(8.0))
                .min_h(px(48.0))
                .px(px(12.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Some approval rules did not load",
                ))
                .child(retry)
                .into_any_element(),
        );
    }
    (!rows.is_empty()).then(|| {
        col()
            .gap(px(8.0))
            .debug_selector(|| "models-other-rules".to_owned())
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Other approval rules",
            ))
            .child(rows_card(rows))
    })
}

/// Every route the host could run now and the draft does not have yet.
pub(super) fn available_routes(snapshot: &StoreSnapshot, draft: &PolicyDraft) -> Vec<ChainDraft> {
    let connected = |harness_key: &str| {
        snapshot
            .harnesses
            .get(harness_key)
            .is_some_and(|h| h.connection == Some(v1::HarnessConnection::Connected as i32))
    };
    let mut models: Vec<&v1::Model> = snapshot
        .models
        .values()
        .filter(|model| connected(&model.harness_key))
        .collect();
    models.sort_by(|a, b| (&a.harness_key, &a.model_key).cmp(&(&b.harness_key, &b.model_key)));
    let mut routes = Vec::new();
    for model in models {
        let environment_id = [&model.host_environment_id, &snapshot.environment_id]
            .into_iter()
            .find(|id| !id.is_empty())
            .map_or_else(|| ENV_LOCAL.to_owned(), String::clone);
        let remote =
            !snapshot.environment_id.is_empty() && environment_id != snapshot.environment_id;
        let execution_mode = if remote {
            v1::RouteExecutionMode::RemoteInferenceLocalExecution
        } else {
            v1::RouteExecutionMode::LocalExecution
        };
        let pools = snapshot.pools.values();
        for pool in pools.filter(|pool| pool.harness_key == model.harness_key) {
            let taken = draft.chain.iter().any(|route| {
                route.harness_key == model.harness_key
                    && route.model_key == model.model_key
                    && route.pool_key == pool.pool_key
                    && route.environment_id == environment_id
            });
            if !taken {
                routes.push(ChainDraft {
                    harness_key: model.harness_key.clone(),
                    model_key: model.model_key.clone(),
                    pool_key: pool.pool_key.clone(),
                    environment_id: environment_id.clone(),
                    effort_key: None,
                    execution_mode,
                    trigger_override: None,
                });
            }
        }
    }
    routes
}

pub(super) fn try_add_fallback_entry(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    route: ChainDraft,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft) || draft.chain.len() >= MAX_ROUTES {
        return false;
    }
    draft.chain.push(route);
    draft.mark_chain_edited();
    true
}

pub(super) fn try_move_fallback_up(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft) || idx == 0 || idx >= draft.chain.len() {
        return false;
    }
    draft.chain.swap(idx, idx - 1);
    draft.mark_chain_edited();
    true
}

pub(super) fn try_move_fallback_down(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft) || idx + 1 >= draft.chain.len() {
        return false;
    }
    draft.chain.swap(idx, idx + 1);
    draft.mark_chain_edited();
    true
}

pub(super) fn try_remove_fallback_entry(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft)
        || is_only_stored_route(draft)
        || idx >= draft.chain.len()
    {
        return false;
    }
    draft.chain.remove(idx);
    draft.mark_chain_edited();
    true
}
