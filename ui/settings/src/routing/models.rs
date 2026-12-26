//! Models: what the open thread runs on, each role's models, switching rules and approvals, and the workflow stages.

use super::*;
use crate::settings::page::{content_width, first_time};
use crate::settings::parts::page_title;
use akort_ui_session::session::{SettingsAnchor, resolve_agent_route_view};

const SWITCH_NOTE: &str = "Switching account keeps the full conversation; switching model or provider hands over a summary.";

/// Opens the role that a deep link names, once per visit.
fn follow_anchor(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let Some(SettingsAnchor::Role(role) | SettingsAnchor::RoleModel { role, .. }) =
        &session.settings_anchor
    else {
        return;
    };
    let seq = session.settings_visit_seq();
    if !first_time(session.entity_id, seq, "models-role", cx) {
        return;
    }
    let role = models_text::role_key(role);
    if role.is_empty() {
        tracing::warn!("a link to Models names no role");
        return;
    }
    let ui = models_ui(session.entity_id, cx);
    ui.unset_open |= find_policy_for_role(&session.snapshot, &role).is_none();
    ui.open_role = Some(role);
}

/// The model and account the open thread's coordinator runs on.
pub(super) fn thread_route(session: &DesktopSession) -> String {
    const UNKNOWN: &str = "No route reported yet";
    let Some(agent_id) = session.coordinator_agent_id() else {
        return UNKNOWN.to_owned();
    };
    let route = resolve_agent_route_view(&session.snapshot, &agent_id);
    if route.model_key.is_empty() {
        return UNKNOWN.to_owned();
    }
    let account = session.snapshot.accounts.get(&route.account_key);
    match account.map(|account| account.label.trim()) {
        Some(label) if !label.is_empty() => format!("{}, {label} account", route.display_pill),
        _ => route.display_pill,
    }
}

fn render_thread(session: &DesktopSession, bump: f32) -> Option<Div> {
    let mission = session.active_mission()?;
    let title = match mission.title.trim() {
        "" => "Untitled thread",
        title => title,
    };
    let route = components::text(
        theme::size::NODE_TITLE + bump,
        theme::INK,
        thread_route(session),
    );
    Some(
        components::card()
            .flex_none()
            .debug_selector(|| "models-thread".to_owned())
            .child(setting_row(
                format!("{title} runs on"),
                Some("Change this thread with Ctrl+M.".into()),
                route,
                bump,
            )),
    )
}

pub(crate) fn render_models(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    follow_anchor(session, cx);
    roles::load_rows(session, cx);
    let table = roles::render_table(session, content_width(layout), bump, cx);
    let stages = workflow_stages::render_stages(session, bump, cx);
    col()
        .gap(px(20.0))
        .child(page_title(
            "Models",
            Some("Pick the model each role uses, and what to use when it is unavailable.".into()),
            None,
            bump,
        ))
        .children(render_thread(session, bump))
        .child(table)
        .child(
            row()
                .items_start()
                .gap(px(8.0))
                .debug_selector(|| "models-switch-note".to_owned())
                .child(components::icon("info", 12.0, theme::TERTIARY).mt(px(3.0)))
                .child(
                    components::metadata(theme::size::CHROME_SMALL + bump, SWITCH_NOTE)
                        .flex_1()
                        .min_w_0(),
                ),
        )
        .child(stages)
}
