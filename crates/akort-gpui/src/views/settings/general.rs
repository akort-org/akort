//! The sections of App: layout, connected workspace and updates.

use super::parts::anchor_target;
use super::widgets::{row, rows_card, section, setting_row, switch, value_row};
use super::*;

pub(super) fn render_sections(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let at = SettingsAnchor::Section;
    let layout = section("LAYOUT", render_layout_card(session, bump, cx));
    let updates = section("UPDATES", updates::render_updates_card(session, bump, cx));
    widgets::col()
        .gap(px(24.0))
        .child(anchor_target(session, &at("layout"), layout, cx))
        .child(section(
            "WORKSPACE",
            render_workspace_card(session, bump, cx),
        ))
        .child(anchor_target(session, &at("updates"), updates, cx))
}

fn render_layout_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let top_pct = (session.portrait_fraction * 100.0).round() as u32;
    let bottom_pct = 100u32.saturating_sub(top_pct);
    let sidebar = setting_row(
        "Show sidebar labels",
        Some("Turn off to shrink the sidebar to icons while a thread is open.".into()),
        switch("settings-toggle-sidebar", !session.sidebar_collapsed)
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_sidebar(cx))),
        bump,
    );
    let reset = setting_row(
        "Portrait split",
        Some(
            format!("{top_pct}% panel, {bottom_pct}% chat. Drag the divider to change it.").into(),
        ),
        components::secondary_button("settings-reset-layout", "Reset layout")
            .tooltip(components::text_tooltip(
                "Restores the sidebar and the portrait split",
            ))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                s.sidebar_collapsed = false;
                s.set_portrait_fraction(PORTRAIT_TOP_FRACTION, cx);
                s.push_info_toast(
                    "Layout reset",
                    Some("Sidebar and portrait split restored.".into()),
                    cx,
                );
            })),
        bump,
    );
    let zoom = setting_row(
        "Interface zoom",
        Some("Zoom out, reset, zoom in.".into()),
        row()
            .gap(px(6.0))
            .children(["-", "0", "="].map(|key| components::keycap(shortcuts::chord(key)))),
        bump,
    );
    rows_card([sidebar, reset, zoom].map(IntoElement::into_any_element))
}

fn render_workspace_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let env_id = &session.snapshot.environment_id;
    let env_entry = session.snapshot.environments.get(env_id);
    let env_name = env_entry.map_or_else(
        || {
            if env_id == ENV_LOCAL {
                "This machine".to_owned()
            } else {
                env_id.clone()
            }
        },
        |e| e.name.clone(),
    );
    let is_local = env_id == ENV_LOCAL;
    let connection = match env_entry {
        Some(e) if e.stale_since.is_some() => "Offline".to_owned(),
        Some(e) => match e.latency_ms {
            Some(0) => "Connected, under 1 ms away".to_owned(),
            Some(ms) => format!("Connected, {ms} ms away"),
            None if is_local => "Running locally".to_owned(),
            None => "Connection speed unknown".to_owned(),
        },
        None if is_local => "Running locally".to_owned(),
        None => "Offline".to_owned(),
    };
    let account_count = session.snapshot.accounts.len();

    let mut rows = vec![
        setting_row(
            env_name,
            Some(connection.into()),
            components::secondary_button("settings-open-envs", "Manage machines").on_click(
                cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_settings(SettingsPage::Machines, cx);
                }),
            ),
            bump,
        )
        .into_any_element(),
        setting_row(
            "Provider accounts",
            Some(
                match account_count {
                    0 => "No accounts connected yet".to_owned(),
                    1 => "1 account connected".to_owned(),
                    n => format!("{n} accounts connected"),
                }
                .into(),
            ),
            components::secondary_button("settings-open-routing", "Manage accounts").on_click(
                cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.open_settings(SettingsPage::Accounts, cx);
                }),
            ),
            bump,
        )
        .into_any_element(),
    ];
    if let Some((label, value)) = backend_info_row(session.dev_mode, &session.backend_label) {
        rows.push(value_row(label, value, bump).into_any_element());
        rows.push(value_row("Environment id", env_id.clone(), bump).into_any_element());
        rows.push(
            value_row("Active thread id", session.active_mission_id.clone(), bump)
                .into_any_element(),
        );
        rows.push(
            value_row(
                "Loaded state",
                format!(
                    "{} threads, {} agents, {} pop-out windows",
                    session.snapshot.missions.len(),
                    session.snapshot.agents.len(),
                    session.window_registry.len()
                ),
                bump,
            )
            .into_any_element(),
        );
    }
    rows_card(rows)
}
