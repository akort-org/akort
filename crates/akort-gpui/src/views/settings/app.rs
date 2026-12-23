//! App: layout, updates and the technical settings behind them.

use super::parts::{anchor_target, page_title};
use super::widgets::{col, rows_card, section, setting_row, switch};
use super::*;

pub(in crate::views) fn render_app(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let at = SettingsAnchor::Section;
    let display = section("LAYOUT", render_layout_card(session, bump, cx));
    let updates = section("UPDATES", updates::render_updates_card(session, bump, cx));
    let advanced = section(
        "ADVANCED",
        app_advanced::render_advanced_card(session, bump, cx),
    );
    col()
        .gap(px(24.0))
        .child(page_title("App", None, None, bump))
        .child(anchor_target(session, &at("layout"), display, cx))
        .child(anchor_target(session, &at("updates"), updates, cx))
        .child(anchor_target(session, &at("advanced"), advanced, cx))
}

/// "55% panel, 45% chat".
pub(super) fn split_text(session: &DesktopSession) -> String {
    let top_pct = (session.portrait_fraction * 100.0).round() as u32;
    let bottom_pct = 100u32.saturating_sub(top_pct);
    format!("{top_pct}% panel, {bottom_pct}% chat")
}

fn render_layout_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let split = split_text(session);
    let sidebar = setting_row(
        "Show sidebar labels",
        Some("Turn off to shrink the sidebar to icons while a thread is open.".into()),
        switch("settings-toggle-sidebar", !session.sidebar_collapsed)
            .debug_selector(|| "settings-toggle-sidebar".to_owned())
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.toggle_sidebar(cx))),
        bump,
    );
    let split = setting_row(
        "Portrait split",
        Some(format!("{split}. Drag the divider to change it.").into()),
        components::secondary_button("settings-reset-layout", "Reset layout")
            .debug_selector(|| "settings-reset-layout".to_owned())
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
    rows_card([sidebar, split].map(IntoElement::into_any_element))
}
