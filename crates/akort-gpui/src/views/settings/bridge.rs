//! Browser extension pairing card; bearer tokens stay in the host file.

use super::remote::credential_header;
use super::widgets::{
    code_row, col, disclosure, field, notice, row, rows_card, setting_row, value_row,
};
use super::*;
use crate::components::Tone;

pub(super) fn render_bridge_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let ui = cx.default_global::<SettingsUiState>().clone();
    let shared_tabs = session.snapshot.tab_bindings.len();
    let (label, tone) = match &ui.bridge_state {
        BridgeTokenUiState::Idle => ("Not paired here", Tone::Neutral),
        BridgeTokenUiState::Minting { .. } => ("Pairing", Tone::Info),
        BridgeTokenUiState::Minted(_) => ("Ready to pair", Tone::Positive),
        BridgeTokenUiState::Revoked { .. } => ("Access removed", Tone::Neutral),
        BridgeTokenUiState::Error(_) => ("Failed", Tone::Danger),
    };
    let header = credential_header(
        "Browser pairing",
        "Lets the Akort extension share browser tabs with your agents.",
        components::state_pill(label, tone.fg(), tone.fill()),
        bump,
    );

    let ttl = components::segmented(BRIDGE_TTL_PRESETS.into_iter().map(|(ttl, label)| {
        components::segment(
            SharedString::from(format!("settings-bridge-ttl-{label}")),
            label,
            ui.bridge_ttl_secs == ttl,
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.default_global::<SettingsUiState>().bridge_ttl_secs = ttl;
            cx.notify();
        }))
    }));

    let mut rows = vec![
        header.into_any_element(),
        value_row("Tabs shared now", shared_tabs.to_string(), bump).into_any_element(),
        setting_row("Access expires after", None, ttl, bump).into_any_element(),
        setting_row(
            "Pairing token",
            Some("Saved in a private file on the host, never shown here.".into()),
            render_actions(session, &ui, cx),
            bump,
        )
        .into_any_element(),
    ];
    if let Some(outcome) = render_outcome(&ui.bridge_state, bump) {
        rows.push(col().p(px(12.0)).child(outcome).into_any_element());
    }
    rows.push(
        disclosure("settings-bridge-advanced", "Advanced", bump, cx, |cx| {
            let profile = bridge_profile_input(cx);
            let mut body = col().child(field("Browser profile", profile, bump));
            if let BridgeTokenUiState::Minted(display) = &ui.bridge_state {
                body = body.child(
                    col()
                        .child(code_row("Token id", display.token_id.clone(), bump))
                        .child(code_row("Token file", display.token_path.clone(), bump))
                        .child(code_row("Profile", display.profile_id.clone(), bump)),
                );
            }
            body
        })
        .into_any_element(),
    );
    rows_card(rows)
}

fn render_actions(
    session: &DesktopSession,
    ui: &SettingsUiState,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let coord = &session.coordination_account;
    let sign_in_is_primary = coord.enabled && !coord.signed_in;
    let mut actions = row().gap(px(8.0));
    if let BridgeTokenUiState::Minted(display) = &ui.bridge_state {
        let token_id = display.token_id.clone();
        actions = actions.child(
            components::danger_button("settings-bridge-revoke", "Remove access").on_click(
                cx.listener(move |s, _: &ClickEvent, _, cx| {
                    trigger_revoke_bridge_token(s, &token_id, cx);
                }),
            ),
        );
    }
    if matches!(ui.bridge_state, BridgeTokenUiState::Minting { .. }) {
        return actions.child(components::disabled_cta(
            "settings-bridge-mint",
            "Creating…",
            "Waiting for the host to create the token",
        ));
    }
    let button = match (&ui.bridge_state, sign_in_is_primary) {
        (BridgeTokenUiState::Minted(_), _) => {
            components::secondary_button("settings-bridge-mint", "Replace token")
        }
        (_, true) => components::secondary_button("settings-bridge-mint", "Create token"),
        (_, false) => components::primary_button("settings-bridge-mint", "Create token"),
    };
    actions.child(button.on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
        let ui = cx.default_global::<SettingsUiState>();
        let (profile, ttl) = (ui.bridge_profile_draft.clone(), ui.bridge_ttl_secs);
        trigger_mint_bridge_token(s, &profile, ttl, cx);
    })))
}

fn render_outcome(state: &BridgeTokenUiState, bump: f32) -> Option<Div> {
    Some(match state {
        BridgeTokenUiState::Idle => return None,
        BridgeTokenUiState::Minting { profile_id, .. } => notice(
            Tone::Info,
            format!("Creating a token for the {profile_id} profile…"),
            bump,
        ),
        BridgeTokenUiState::Minted(display) => notice(
            Tone::Positive,
            format!("Token ready. Expires {}.", display.expires_at_label),
            bump,
        ),
        BridgeTokenUiState::Revoked { token_id } => notice(
            Tone::Neutral,
            format!("Token {token_id} no longer works. Create a new one to pair again."),
            bump,
        ),
        BridgeTokenUiState::Error(err) => notice(Tone::Danger, err.clone(), bump),
    })
}
