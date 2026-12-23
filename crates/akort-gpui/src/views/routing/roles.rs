//! The Models table: one row per role, one role open at a time, roles without rules folded into one row.

mod lookup;

use gpui::prelude::FluentBuilder as _;

pub(super) use lookup::RuleLookup;

use super::models_text::{ROLES, join_fitting, role_chain_text, role_name, route_model_label};
use super::*;
use crate::session::SettingsAnchor;
use crate::views::settings::approval_rule::{RuleView, approval_rule};
use crate::views::settings::parts::anchor_target;

pub const MODELS_COLUMNS: [&str; 3] = ["Role", "Route chain", "Asks you first"];

const ROW_PADDING: f32 = 16.0;
const COLUMN_GAP: f32 = 12.0;
const CHEVRON_W: f32 = 14.0;

/// Column widths of the table; `None` puts a role's values under its name.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Columns {
    role: f32,
    chain: f32,
    asks: f32,
}

fn columns(width: f32) -> Option<Columns> {
    let (role, asks) = match width {
        w if w >= 720.0 => (200.0, 194.0),
        w if w >= 480.0 => (140.0, 130.0),
        _ => return None,
    };
    let chain = width - 2.0 * ROW_PADDING - role - asks - CHEVRON_W - 3.0 * COLUMN_GAP;
    Some(Columns { role, chain, asks })
}

/// The text of one role's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsRow {
    pub role_key: String,
    pub name: String,
    /// Has a stored model order or approval rule.
    pub has_rules: bool,
    pub chain: String,
    /// Every model in order, also those `chain` counts as "+N".
    pub full_chain: String,
    pub asks: String,
    /// Which model asks when, if one can.
    pub asks_detail: Option<String>,
    pub unsaved: bool,
}

/// What a page of `width` shows for every role, in its order.
pub fn models_rows(session: &DesktopSession, width: f32, cx: &mut App) -> Vec<ModelsRow> {
    role_keys(session, cx)
        .into_iter()
        .map(|role| models_row(session, &role, width, cx))
        .collect()
}

fn role_scope(policy: &v1::FallbackPolicy) -> Option<&str> {
    match policy.scope.as_ref() {
        Some(v1::fallback_policy::Scope::RoleKey(role)) => Some(role),
        _ => None,
    }
}

/// The host's roles, then every other role that has rules, unsaved changes or a link to it.
fn role_keys(session: &DesktopSession, cx: &App) -> Vec<String> {
    let mut keys: Vec<String> = ROLES.iter().map(|(key, _)| (*key).to_owned()).collect();
    let policies = session.snapshot.policies.values();
    let stored = policies.filter_map(role_scope).map(str::to_owned);
    let edited = models_state::peek(session.entity_id, cx)
        .into_iter()
        .flat_map(|ui| &ui.drafts)
        .filter(|(_, draft)| draft.dirty)
        .map(|(role, _)| role.clone());
    let linked = match &session.settings_anchor {
        Some(SettingsAnchor::Role(role) | SettingsAnchor::RoleModel { role, .. }) => {
            Some(models_text::role_key(role))
        }
        _ => None,
    };
    let mut more: Vec<String> = stored
        .chain(edited)
        .chain(approvals::roles_with_rules(session, cx))
        .chain(linked)
        .filter(|role| !role.is_empty() && !keys.contains(role))
        .collect();
    more.sort();
    more.dedup();
    keys.extend(more);
    keys
}

fn models_row(session: &DesktopSession, role: &str, width: f32, cx: &mut App) -> ModelsRow {
    let draft = role_draft::hydrated_draft(session, role, cx);
    let columns = columns(width);
    let under_name = width - 2.0 * ROW_PADDING - CHEVRON_W - COLUMN_GAP;
    let chain_w = columns.map_or(under_name, |columns| columns.chain);
    let asks_w = columns.map_or(under_name, |columns| columns.asks);
    let names: Vec<String> = draft
        .chain
        .iter()
        .map(|route| route_model_label(&session.snapshot, route))
        .collect();
    let full_chain = names.join(" → ");
    let chain = match route_list(session, role, cx) {
        RouteList::Loading => "Loading".to_owned(),
        RouteList::Failed => "Did not load".to_owned(),
        RouteList::Loaded if names.is_empty() => "No models set".to_owned(),
        RouteList::Loaded => role_chain_text(&names, chain_w),
    };
    let others = approvals::other_rules(session, role, &draft.models(), None, cx);
    let (asks, asks_detail) = asks_text(session, role, &draft.models(), &others, asks_w, cx);
    ModelsRow {
        role_key: role.to_owned(),
        name: role_name(role),
        has_rules: find_policy_for_role(&session.snapshot, role).is_some() || !others.is_empty(),
        chain,
        full_chain,
        asks,
        asks_detail,
        unsaved: role_draft::is_unsaved(session.entity_id, role, cx),
    }
}

/// "No" only when every rule is known and none can ask.
fn asks_text(
    session: &DesktopSession,
    role: &str,
    chain: &[String],
    others: &[String],
    width: f32,
    cx: &App,
) -> (String, Option<String>) {
    if route_list(session, role, cx) != RouteList::Loaded {
        return (String::new(), None);
    }
    let models = if chain.is_empty() { others } else { chain };
    if models.is_empty() {
        return (String::new(), None);
    }
    let mut always = Vec::new();
    let mut detail = Vec::new();
    for model in models {
        let values = match approval_rule(session, role, model, cx) {
            RuleView::Loading => return ("Loading".to_owned(), None),
            RuleView::Failed => return ("Did not load".to_owned(), None),
            RuleView::Known { values, .. } => values,
        };
        let label = models_text::rule_model_label(&session.snapshot, model);
        if values.ask_first {
            detail.push(format!("{label}: always"));
            always.push(label);
        } else if let Some(pct) = values.keep_free_pct {
            detail.push(format!("{label}: below {pct}% quota left"));
        }
    }
    let asks = if !always.is_empty() {
        join_fitting(&always, ", ", width, theme::size::NODE_TITLE)
    } else if detail.is_empty() {
        "No".to_owned()
    } else {
        "When quota is low".to_owned()
    };
    (asks, (!detail.is_empty()).then(|| detail.join(". ")))
}

/// Asks the host for what the rows need, and again for a role's rules whenever the page is opened.
pub(super) fn load_rows(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    use crate::views::settings::page::first_time;
    let seq = session.settings_visit_seq();
    lookup::find_stored_rules(session, cx);
    let open = models_ui(session.entity_id, cx).open_role.clone();
    for role in role_keys(session, cx) {
        if let Some(policy) = find_policy_for_role(&session.snapshot, &role) {
            ensure_fallback_entries_fetched(session, policy, cx);
        }
        if route_list(session, &role, cx) != RouteList::Loaded {
            continue;
        }
        let chain = role_draft::hydrated_draft(session, &role, cx).models();
        let visit = SharedString::from(format!("models-rules-{role}"));
        let again = !chain.is_empty() && first_time(session.entity_id, seq, visit, cx);
        approvals::load_rules(session, &role, chain.clone(), again, cx);
        if open.as_ref() == Some(&role) {
            load_open_role(session, &role, &chain, cx);
        }
    }
}

/// An open role also shows rules for models outside its order, and only the host knows which exist.
fn load_open_role(
    session: &DesktopSession,
    role: &str,
    chain: &[String],
    cx: &mut Context<DesktopSession>,
) {
    let linked = match &session.settings_anchor {
        Some(SettingsAnchor::RoleModel { role: to, model })
            if models_text::role_key(to) == role =>
        {
            Some(model.trim().to_owned()).filter(|model| !model.is_empty())
        }
        _ => None,
    };
    let mut models: Vec<String> = session
        .snapshot
        .models
        .values()
        .map(|model| model.model_key.clone())
        .chain(linked)
        .filter(|model| !model.is_empty() && !chain.contains(model))
        .collect();
    models.sort();
    models.dedup();
    approvals::load_rules(session, role, models, false, cx);
}

/// Opens `role` and closes the one that was open, or closes `role`.
fn toggle_role(session: &DesktopSession, role: &str, cx: &mut Context<DesktopSession>) {
    let ui = models_ui(cx.entity_id(), cx);
    if ui.open_role.as_deref() == Some(role) {
        ui.open_role = None;
        cx.notify();
        return;
    }
    ui.open_role = Some(role.to_owned());
    let chain = role_draft::hydrated_draft(session, role, cx).models();
    approvals::load_rules(session, role, chain, true, cx);
    cx.notify();
}

fn chevron(open: bool) -> gpui::Svg {
    let name = if open { "chevron-up" } else { "chevron-down" };
    components::icon(name, CHEVRON_W, theme::TERTIARY)
}

pub(super) fn render_table(
    session: &DesktopSession,
    width: f32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let (listed, unset): (Vec<_>, Vec<_>) = models_rows(session, width, cx)
        .into_iter()
        .partition(|row| row.has_rules);
    let mut rows: Vec<AnyElement> = Vec::new();
    if let Some(columns) = columns(width) {
        rows.push(render_heads(columns, bump).into_any_element());
    }
    for role in listed {
        rows.push(render_role(session, role, width, bump, cx));
    }
    if !unset.is_empty() {
        rows.push(render_unset(&unset, bump, cx));
        if models_ui(session.entity_id, cx).unset_open {
            for role in unset {
                rows.push(render_role(session, role, width, bump, cx));
            }
        }
    }
    rows_card(rows)
        .flex_none()
        .debug_selector(|| "models-table".to_owned())
}

fn render_heads(columns: Columns, bump: f32) -> Div {
    let head = |label: &'static str| {
        components::text(theme::size::SECTION + bump, theme::TERTIARY, label)
            .flex_none()
            .truncate()
    };
    let [role, chain, asks] = MODELS_COLUMNS.map(head);
    row()
        .gap(px(COLUMN_GAP))
        .h(px(32.0))
        .px(px(ROW_PADDING))
        .child(role.w(px(columns.role)))
        .child(chain.flex_1().min_w_0())
        .child(asks.w(px(columns.asks + COLUMN_GAP + CHEVRON_W)))
}

/// The folded roles, by name, so nothing about them is hidden.
fn render_unset(unset: &[ModelsRow], bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let open = models_ui(cx.entity_id(), cx).unset_open;
    let title = match unset.len() {
        1 => "1 role without rules".to_owned(),
        n => format!("{n} roles without rules"),
    };
    let names = unset
        .iter()
        .map(|role| role.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let unsaved = !open && unset.iter().any(|role| role.unsaved);
    row()
        .id("models-unset")
        .debug_selector(|| "models-unset".to_owned())
        .justify_between()
        .gap(px(COLUMN_GAP))
        .min_h(px(56.0))
        .px(px(ROW_PADDING))
        .py(px(8.0))
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED))
        .child(title_block(title, Some(names.into()), bump))
        .children(unsaved.then(|| unsaved_mark(bump)))
        .child(chevron(open))
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let ui = models_ui(cx.entity_id(), cx);
            ui.unset_open = !ui.unset_open;
            cx.notify();
        }))
        .into_any_element()
}

fn unsaved_mark(bump: f32) -> Div {
    components::text(
        theme::size::CHROME_SMALL + bump,
        theme::NEEDS_YOU_DOT,
        "Unsaved",
    )
    .flex_none()
}

fn render_role(
    session: &DesktopSession,
    role: ModelsRow,
    width: f32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let open = models_ui(session.entity_id, cx).open_role.as_deref() == Some(&role.role_key);
    let role_key = role.role_key.clone();
    let head = render_role_head(role, open, columns(width), bump, cx);
    let head = match &session.settings_anchor {
        Some(anchor @ SettingsAnchor::Role(linked))
            if models_text::role_key(linked) == role_key =>
        {
            anchor_target(session, anchor, head, cx).into_any_element()
        }
        _ => head,
    };
    if !open {
        return head;
    }
    let body = render_open_role(session, &role_key, width, bump, cx);
    col()
        .bg(theme::RAISED)
        .debug_selector(move || format!("models-open-{role_key}"))
        .child(head)
        .child(body)
        .into_any_element()
}

fn render_role_head(
    role: ModelsRow,
    open: bool,
    columns: Option<Columns>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ModelsRow {
        role_key,
        name,
        chain,
        full_chain,
        asks,
        asks_detail,
        unsaved,
        ..
    } = role;
    let value = |id: String, text: String, quiet: bool, tip: Option<String>| {
        let color = if quiet { theme::MUTED } else { theme::BODY };
        let selector = id.clone();
        components::text(theme::size::NODE_TITLE + bump, color, text)
            .truncate()
            .id(SharedString::from(id))
            .debug_selector(move || selector)
            .when_some(tip, |this, tip| this.tooltip(components::text_tooltip(tip)))
    };
    let chain = value(
        format!("models-chain-{role_key}"),
        chain,
        full_chain.is_empty(),
        Some(full_chain).filter(|text| !text.is_empty()),
    );
    let quiet = asks_detail.is_none();
    let asks_label = asks.clone();
    let asks = value(format!("models-asks-{role_key}"), asks, quiet, asks_detail);
    let title = row()
        .gap(px(10.0))
        .child(components::icon(
            theme::role_icon_name(&role_key),
            14.0,
            theme::BODY,
        ))
        .child(components::title(theme::size::NODE_TITLE + bump, name).truncate())
        .children((unsaved && !open).then(|| unsaved_mark(bump)));
    let selector = format!("models-role-{role_key}");
    let line = row()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector)
        .gap(px(COLUMN_GAP))
        .min_h(px(36.0))
        .px(px(ROW_PADDING))
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            toggle_role(s, &role_key, cx);
        }));
    let line = match columns {
        Some(columns) => line
            .child(title.flex_none().w(px(columns.role)))
            .child(chain.flex_1().min_w_0())
            .child(asks.flex_none().w(px(columns.asks))),
        None => line.py(px(8.0)).child(
            col()
                .flex_1()
                .gap(px(3.0))
                .child(title)
                .child(chain)
                .children((!asks_label.is_empty()).then(|| {
                    row()
                        .gap(px(6.0))
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            "Asks you first:",
                        ))
                        .child(asks)
                })),
        ),
    };
    line.child(chevron(open)).into_any_element()
}

fn render_open_role(
    session: &DesktopSession,
    role_key: &str,
    width: f32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let draft = role_draft::hydrated_draft(session, role_key, cx);
    let unset = draft.base.is_none() && draft.chain.is_empty();
    let routes = role_chain::render_routes(session, role_key, &draft, width, bump, cx);
    let rules =
        (!unset).then(|| models_rules::render_rules(session, role_key, &draft, width, bump, cx));
    let others = role_chain::render_other_rules(session, role_key, &draft, width, bump, cx);
    let footer = role_save::render_footer(session, role_key, &draft, bump, cx);
    col()
        .gap(px(12.0))
        .px(px(ROW_PADDING))
        .pt(px(12.0))
        .pb(px(16.0))
        .children(unset.then(|| {
            components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Agents in this role run on the model they are started with. Add a model to set its order.",
            )
        }))
        .child(routes)
        .children(rules)
        .children(others)
        .children(footer)
}
