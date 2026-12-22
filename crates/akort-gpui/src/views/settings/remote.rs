//! Account & remote: sync account, ways to connect, GitHub and the browser extension.

use super::widgets::{
    col, disclosure, field, notice, row, rows_card, section, setting_row, switch, title_block,
};
use super::*;
use gpui::InteractiveElement as _;

use crate::components::Tone;
use crate::views::environments::SYNC_UNAVAILABLE;

pub(super) fn render_remote_tab(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    col()
        .gap(px(24.0))
        .child(section("SYNC", render_sync_card(session, bump, cx)))
        .child(section("CONNECT A MACHINE", render_connect_card(bump, cx)))
        .child(section(
            "GITHUB",
            forge::render_forge_card(session, bump, cx),
        ))
        .child(section(
            "BROWSER EXTENSION",
            bridge::render_bridge_card(session, bump, cx),
        ))
}

fn toggle_sync(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let next = !s.coordination_account.enabled;
    s.coordination_account.enabled = next;
    if !next {
        s.coordination_account.signed_in = false;
        s.coordination_account.sync_error = None;
    }
    let (title, detail) = if next {
        ("Sync turned on", "Sign in, or enter your own server URL.")
    } else {
        ("Sync turned off", "Your workspace stays on this machine.")
    };
    s.push_info_toast(title, Some(detail.into()), cx);
}

fn auth_action(coord: &CoordinationAccountState, cx: &mut Context<DesktopSession>) -> AnyElement {
    if !coord.enabled {
        components::disabled_cta(
            "settings-coord-signin-disabled",
            "Sign in",
            "Turn on device sync to sign in.",
        )
        .into_any_element()
    } else if coord.signed_in {
        components::secondary_button("settings-coord-signout", "Sign out")
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                s.coordination_account.signed_in = false;
                s.coordination_account.user_email = None;
                s.coordination_account.user_initials = None;
                s.coordination_account.sync_error = None;
                s.push_info_toast("Signed out", None, cx);
            }))
            .into_any_element()
    } else {
        components::primary_button("settings-coord-signin", "Sign in")
            .debug_selector(|| "settings-coord-signin".to_owned())
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| push_signin_notice(s, cx)))
            .into_any_element()
    }
}

fn push_signin_notice(s: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let (title, detail) = coord_signin_notice(&s.coordination_account);
    s.push_info_toast(title, Some(detail.into()), cx);
}

fn render_sync_card(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    if !session.is_shadow() {
        let pill = components::state_pill(
            "Not available yet",
            Tone::Neutral.fg(),
            Tone::Neutral.fill(),
        );
        let row = setting_row(
            "Sync across devices",
            Some(SYNC_UNAVAILABLE.into()),
            pill,
            bump,
        )
        .debug_selector(|| "settings-coord-unavailable".to_owned());
        return rows_card([row.into_any_element()]);
    }
    let coord = &session.coordination_account;
    let url_input = coord_url_input(session, cx);
    let status = if !coord.enabled {
        "Not signed in. Your workspace stays on this machine.".to_owned()
    } else if coord.sync_error.is_some() {
        "Sync needs attention".to_owned()
    } else if coord.signed_in {
        coord.user_email.as_deref().map_or_else(
            || "Signed in".to_owned(),
            |who| format!("Signed in as {who}"),
        )
    } else {
        "Not signed in yet".to_owned()
    };

    let mut rows = vec![
        setting_row(
            "Sync across devices",
            Some(
                "Find your other machines automatically. Everything is end-to-end encrypted."
                    .into(),
            ),
            switch("settings-coord-toggle", coord.enabled)
                .debug_selector(|| "settings-coord-toggle".to_owned())
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| toggle_sync(s, cx))),
            bump,
        )
        .into_any_element(),
        setting_row("Account", Some(status.into()), auth_action(coord, cx), bump)
            .into_any_element(),
    ];
    if let Some(err) = coord.sync_error.clone() {
        rows.push(
            col()
                .p(px(12.0))
                .child(notice(Tone::Danger, err, bump).child(
                    components::secondary_button("settings-coord-retry", "Retry").on_click(
                        cx.listener(|s, _: &ClickEvent, _, cx| push_signin_notice(s, cx)),
                    ),
                ))
                .into_any_element(),
        );
    }
    rows.push(
        disclosure(
            "settings-coord-advanced",
            "Use your own server",
            bump,
            cx,
            |_| col().child(field("Server URL", url_input, bump)),
        )
        .into_any_element(),
    );
    rows_card(rows)
}

fn render_connect_card(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let mode_row = |id: &'static str,
                    title: &'static str,
                    pill: Div,
                    detail: &'static str,
                    mode: RemoteConnectMode,
                    cx: &mut Context<DesktopSession>| {
        row()
            .justify_between()
            .gap(px(16.0))
            .px(px(16.0))
            .py(px(12.0))
            .child(
                col()
                    .flex_1()
                    .gap(px(3.0))
                    .child(
                        row()
                            .gap(px(8.0))
                            .child(components::title(theme::size::NODE_TITLE + bump, title))
                            .child(pill),
                    )
                    .child(components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        detail,
                    )),
            )
            .child(
                components::secondary_button(id, "Set up")
                    .debug_selector(move || id.to_owned())
                    .flex_none()
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.remote_connect_mode = mode;
                        s.open_management(Some(ManagementView::Environments(EnvTab::Connect)), cx);
                    })),
            )
            .into_any_element()
    };
    let tailscale = mode_row(
        "settings-goto-tailscale",
        "Tailscale and a pairing code",
        components::state_pill("Recommended", Tone::Positive.fg(), Tone::Positive.fill()),
        "Machines talk directly over your private network. No account needed.",
        RemoteConnectMode::TailscalePairing,
        cx,
    );
    let direct = mode_row(
        "settings-goto-direct",
        "Public IP address",
        components::state_pill("Less secure", Tone::Warn.fg(), Tone::Warn.fill()),
        "For servers you already protect with a certificate and a firewall allowlist.",
        RemoteConnectMode::DirectPublicIp,
        cx,
    );
    rows_card([tailscale, direct])
}

/// Header row of a credential card: title, explanation and one state pill.
pub(super) fn credential_header(
    title: &'static str,
    detail: &'static str,
    pill: Div,
    bump: f32,
) -> Div {
    row()
        .justify_between()
        .gap(px(16.0))
        .px(px(16.0))
        .py(px(12.0))
        .child(title_block(title, Some(detail.into()), bump))
        .child(pill)
}
