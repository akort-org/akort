//! Three ways to connect a machine: Tailscale, a sync server, or a public address.

use super::*;
use crate::components::Tone;
use crate::views::settings::nav::{content_width, open_settings_tab};
use crate::views::settings::widgets::{field, list_row, notice, switch, title_block};

const COLUMN_W: f32 = 1040.0;
const TWO_COLUMN_MIN: f32 = 720.0;

pub(super) fn render_connect_panel(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let columns = if content_width(layout) >= TWO_COLUMN_MIN {
        2
    } else {
        1
    };
    let content = col()
        .gap(px(16.0))
        .child(title_block(
            "Connect a machine",
            Some("Run threads on another computer and reach them from here.".into()),
            bump,
        ))
        .child(
            div()
                .grid()
                .grid_cols(columns)
                .gap(px(16.0))
                .child(render_tailscale(session, bump, cx))
                .child(render_sync(session, bump, cx)),
        )
        .child(render_direct(session, bump, cx));
    page_scroll("env-connect-scroll", COLUMN_W, content).into_any_element()
}

fn method_header(
    icon_name: &'static str,
    title: &'static str,
    pill: &'static str,
    tone: Tone,
    detail: &'static str,
    bump: f32,
) -> Div {
    col()
        .gap(px(8.0))
        .child(
            row()
                .gap(px(10.0))
                .child(components::icon(icon_name, 16.0, theme::MUTED))
                .child(
                    components::title(theme::size::NODE_TITLE + bump, title)
                        .flex_1()
                        .min_w_0()
                        .truncate(),
                )
                .child(components::state_pill(pill, tone.fg(), tone.fill())),
        )
        .child(components::metadata(theme::size::CHROME_SMALL + bump, detail).line_height(px(18.0)))
}

fn render_tailscale(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let ip_input = bound_input(TS_IP_INPUT_KEY, "100.64.0.12", true, cx, |st, next| {
        st.ts_ip = next;
    });
    let code_input = bound_input(TS_CODE_INPUT_KEY, "AKRT-4920-8812", true, cx, |st, next| {
        st.ts_code = next;
    });
    let peer = {
        let st = ui_state(cx);
        tailscale_peer_state(&session.snapshot, &st.ts_ip, &st.ts_code)
    };
    let (fingerprint, badge) = tailscale_fingerprint_copy(&peer);
    let check = components::sub_card()
        .flex_row()
        .items_center()
        .gap(px(12.0))
        .px(px(12.0))
        .py(px(10.0))
        .child(title_block("Device check", Some(fingerprint.into()), bump))
        .children(badge.map(|(label, color)| {
            components::text(theme::size::CHROME_SMALL + bump, color, label).flex_none()
        }));
    let mut actions = row()
        .flex_wrap()
        .gap(px(8.0))
        .child(components::disabled_cta(
            "env-ts-connect-disabled",
            "Connect",
            LINK_UNAVAILABLE,
        ));
    if peer.is_paired() {
        actions = actions
            .child(components::disabled_cta(
                "env-ts-reconnect-disabled",
                "Reconnect",
                LINK_UNAVAILABLE,
            ))
            .child(components::disabled_cta(
                "env-ts-revoke-disabled",
                "Remove access",
                LINK_UNAVAILABLE,
            ));
    }
    components::card()
        .gap(px(16.0))
        .p(px(16.0))
        .child(method_header(
            "shield-check",
            "Tailscale",
            "Recommended",
            Tone::Positive,
            "Your machines talk directly over your private network. No account needed.",
            bump,
        ))
        .child(field("Tailscale IP address", ip_input, bump).flex_none())
        .child(field("One-time pairing code", code_input, bump).flex_none())
        .child(check)
        .child(actions)
}

fn render_sync(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let coord = &session.coordination_account;
    let live = !session.is_shadow();
    let card = components::card().gap(px(16.0)).p(px(16.0)).child(method_header(
        "network",
        "Sync server",
        if live { "Not available yet" } else { "Encrypted" },
        Tone::Neutral,
        "Finds your machines for you. Use ours or host your own; only your devices can read the data.",
        bump,
    ));
    if live {
        return card.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                SYNC_UNAVAILABLE,
            )
            .debug_selector(|| "env-coord-unavailable".to_owned()),
        );
    }
    if !coord.enabled || !coord.signed_in {
        let (id, copy, label) = if coord.enabled {
            (
                "env-coord-signin",
                "Sync is on. Sign in to see your machines.",
                "Sign in",
            )
        } else {
            (
                "env-coord-enable",
                "Sync is off, so everything stays on this machine.",
                "Set up sync",
            )
        };
        return card
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                copy,
            ))
            .child(
                row().child(
                    components::secondary_button(id, label)
                        .debug_selector(move || id.to_owned())
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            open_settings_tab(s, SettingsTab::Remote, cx);
                        })),
                ),
            );
    }
    let envs = live_environments(session, "");
    let mut list = col().gap(px(2.0)).child(components::metadata(
        theme::size::CHROME_SMALL + bump,
        format!("{} synced machines on {}", envs.len(), coord.server_url),
    ));
    for env in envs {
        let env_id = env_id_of(env).to_owned();
        list = list.child(
            list_row(
                SharedString::from(format!("env-coord-device-{env_id}")),
                false,
            )
            .child(
                components::text(
                    theme::size::NODE_TITLE + bump,
                    theme::BODY,
                    env.name.clone(),
                )
                .flex_1()
                .min_w_0()
                .truncate(),
            )
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                env_summary(session, env),
            ))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                machines::open_machine(s, &env_id, cx);
            })),
        );
    }
    card.child(list)
}

fn render_direct(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let expanded = session.remote_connect_mode == RemoteConnectMode::DirectPublicIp;
    let st = ui_state(cx);
    let (tls, firewall) = (st.direct_tls_verified, st.direct_firewall_configured);
    let toggle = row()
        .id("env-direct-ip-disclosure")
        .debug_selector(|| "env-direct-ip-disclosure".to_owned())
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(14.0))
        .rounded(px(theme::radius::CARD - 1.0))
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED))
        .child(components::icon(
            if expanded {
                "chevron-down"
            } else {
                "chevron-right"
            },
            14.0,
            theme::MUTED,
        ))
        .child(title_block(
            "Public IP address",
            Some("For servers you already protect with a certificate and a firewall.".into()),
            bump,
        ))
        .child(components::state_pill(
            "Less secure",
            Tone::Warn.fg(),
            Tone::Warn.fill(),
        ))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            s.remote_connect_mode = match s.remote_connect_mode {
                RemoteConnectMode::DirectPublicIp => RemoteConnectMode::default(),
                _ => RemoteConnectMode::DirectPublicIp,
            };
            cx.notify();
        }));
    let card = components::card().child(toggle);
    if !expanded {
        return card;
    }
    let host_input = bound_input(
        DIRECT_HOST_INPUT_KEY,
        "203.0.113.10:7443",
        true,
        cx,
        |st, next| st.direct_host = next,
    );
    let check = |id: &'static str,
                 label: &'static str,
                 checked: bool,
                 pick: fn(&mut EnvUiState) -> &mut bool| {
        row()
            .gap(px(12.0))
            .child(components::text(theme::size::CHROME + bump, theme::BODY, label).flex_1())
            .child(
                switch(id, checked)
                    .debug_selector(move || id.to_owned())
                    .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                        let value = pick(ui_state(cx));
                        *value = !*value;
                        cx.notify();
                    })),
            )
    };
    let tls_row = check(
        "env-direct-check-tls",
        "The TLS certificate is verified",
        tls,
        |st| &mut st.direct_tls_verified,
    );
    let firewall_row = check(
        "env-direct-check-firewall",
        "The firewall only allows my addresses",
        firewall,
        |st| &mut st.direct_firewall_configured,
    );
    card.child(components::hairline_h()).child(
        col()
            .gap(px(14.0))
            .p(px(16.0))
            .child(notice(
                Tone::Warn,
                "Anyone on the internet can try to reach a public address. Prefer Tailscale unless you manage the certificate and firewall yourself.",
                bump,
            ))
            .child(field("Address and port", host_input, bump).flex_none())
            .child(tls_row)
            .child(firewall_row)
            .child(
                row().child(
                    components::disabled_cta(
                        "env-direct-connect-disabled",
                        "Connect",
                        direct_connect_disabled_reason(tls, firewall),
                    )
                    .debug_selector(|| "env-direct-connect-disabled".to_owned()),
                ),
            ),
    )
}
