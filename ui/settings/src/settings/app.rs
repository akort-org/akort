//! App: layout, updates and the technical settings behind them.

use super::parts::{anchor_target, page_title};
use super::widgets::{col, rows_card, section, setting_row, switch, switch_locked};
use super::*;
use akort_ui_kit::theme::{ThemeId, Token};
use akort_ui_session::session::{BackgroundHost, BackgroundMode, TrayIcon};
use gpui::{Stateful, prelude::FluentBuilder as _};

pub(crate) fn render_app(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let bump = layout.type_bump;
    let at = SettingsAnchor::Section;
    let appearance = section(
        "APPEARANCE",
        div()
            .grid()
            .grid_cols(2)
            .gap(px(10.0))
            .children(ThemeId::ALL.map(|id| theme_card(id, bump, cx))),
    );
    let display = section("LAYOUT", render_layout_card(session, bump, cx));
    let background = session
        .background
        .map(|mode| section("BACKGROUND", render_background_card(mode, bump, cx)));
    let safety = session.worker_containment.map(|containment| {
        let card = worker_safety::render_worker_safety_card(session, containment, bump, cx);
        section("AGENT SAFETY", card)
    });
    let updates = section("UPDATES", updates::render_updates_card(session, bump, cx));
    let advanced = section(
        "ADVANCED",
        app_advanced::render_advanced_card(session, bump, cx),
    );
    col()
        .gap(px(24.0))
        .child(page_title("App", None, None, bump))
        .child(anchor_target(session, &at("appearance"), appearance, cx))
        .child(anchor_target(session, &at("layout"), display, cx))
        .children(background.map(|section| anchor_target(session, &at("background"), section, cx)))
        .children(safety.map(|section| anchor_target(session, &at("agent-safety"), section, cx)))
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

pub(super) const KEEP_RUNNING: &str = "Keep running in background";

pub(super) fn background_text(mode: BackgroundMode) -> &'static str {
    match (mode.host, mode.keep_running) {
        (BackgroundHost::External, _) => {
            "This Akort service was started outside the app, so closing the window leaves it running."
        }
        (_, false) => "Closing the last window stops Akort and its agents.",
        (
            BackgroundHost::Managed {
                tray: TrayIcon::Unavailable,
            },
            true,
        ) => {
            "Agents keep working after you close the window. This desktop shows no tray icons, so start Akort again to reopen it."
        }
        (BackgroundHost::Unknown | BackgroundHost::Managed { .. }, true) => {
            "Agents keep working after you close the window. Reopen or quit Akort from its icon in the system tray."
        }
    }
}

fn render_background_card(
    mode: BackgroundMode,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    const ID: &str = "settings-keep-running";
    let on = mode.outlives_window();
    let control = if mode.is_editable() {
        switch(ID, on).on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.set_keep_running(!on, cx);
        }))
    } else {
        let reason = match mode.host {
            BackgroundHost::External => "This Akort service was started outside the app.",
            _ => "Waiting for the Akort service to say how it was started.",
        };
        switch_locked(ID, on, reason)
    };
    let row = setting_row(
        KEEP_RUNNING,
        Some(background_text(mode).into()),
        control.debug_selector(|| ID.to_owned()),
        bump,
    );
    rows_card([row.into_any_element()])
}

/// A selectable theme with a miniature of its own surfaces, whichever theme is active.
fn theme_card(id: ThemeId, bump: f32, cx: &mut Context<DesktopSession>) -> Stateful<Div> {
    let selected = theme::active() == id;
    let colors = id.palette();
    let bar = |width: f32, color: u32| {
        div()
            .w(px(width))
            .h(px(4.0))
            .rounded_full()
            .bg(Token(color))
    };
    let preview = div()
        .flex()
        .flex_row()
        .h(px(56.0))
        .rounded(px(6.0))
        .overflow_hidden()
        .bg(Token(colors.bg))
        .border_1()
        .border_color(Token(colors.card_edge))
        .child(div().w(px(30.0)).h_full().bg(Token(colors.nav)))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .justify_center()
                .gap(px(5.0))
                .m(px(6.0))
                .px(px(8.0))
                .rounded(px(5.0))
                .bg(Token(colors.panel))
                .child(bar(56.0, theme::BODY.hex()))
                .child(bar(78.0, colors.surface_active))
                .child(bar(30.0, colors.primary)),
        );

    div()
        .id(SharedString::from(format!("settings-theme-{}", id.key())))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .min_w_0()
        .p(px(8.0))
        .rounded(px(10.0))
        .bg(theme::PANEL)
        .border_2()
        .border_color(if selected {
            theme::ACCENT
        } else {
            theme::CARD_EDGE
        })
        .when(!selected, |card| {
            card.hover(|s| s.border_color(theme::HOVER_EDGE))
        })
        .cursor_pointer()
        .child(preview)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::title(theme::size::CHROME + bump, id.label()))
                .when(selected, |row| {
                    row.child(components::icon("check", 12.0, theme::ACCENT))
                }),
        )
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            id.description(),
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.set_theme(id, cx)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_background_row_says_what_closing_the_window_does() {
        let managed = |tray| BackgroundHost::Managed { tray };
        let text = |host, keep_running| background_text(BackgroundMode { keep_running, host });
        let on = "Agents keep working after you close the window. Reopen or quit Akort from its icon in the system tray.";
        let off = "Closing the last window stops Akort and its agents.";
        for host in [
            BackgroundHost::Unknown,
            managed(TrayIcon::Pending),
            managed(TrayIcon::Visible),
        ] {
            assert_eq!(text(host, true), on, "{host:?}");
            assert_eq!(text(host, false), off, "{host:?}");
        }
        assert_eq!(
            text(managed(TrayIcon::Unavailable), true),
            "Agents keep working after you close the window. This desktop shows no tray icons, so start Akort again to reopen it."
        );
        assert_eq!(text(managed(TrayIcon::Unavailable), false), off);
        for keep_running in [true, false] {
            assert_eq!(
                text(BackgroundHost::External, keep_running),
                "This Akort service was started outside the app, so closing the window leaves it running."
            );
        }
    }
}
