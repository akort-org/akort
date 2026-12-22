//! Browser extension pairing card; bearer tokens stay in the host file.

use super::remote::credential_header;
use super::widgets::{
    code_row, col, disclosure, field, notice, row, rows_card, setting_row, value_row,
};
use super::*;
use crate::components::Tone;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeTokenDisplay {
    pub token_id: String,
    pub token_path: String,
    pub expires_at_label: String,
    pub profile_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BridgeTokenUiState {
    #[default]
    Idle,
    Minting {
        request_seq: u64,
        profile_id: String,
    },
    Minted(BridgeTokenDisplay),
    Revoked {
        token_id: String,
    },
    Error(String),
}

pub fn format_bridge_token_response(
    profile_id: &str,
    response: &v1::MintBridgeTokenResponse,
) -> Result<BridgeTokenDisplay, String> {
    if let Some(receipt) = response.receipt.as_ref() {
        match classify_receipt("mint bridge token", receipt) {
            ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {}
            ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                return Err(message);
            }
        }
    }
    let token_id = response.token_id.trim();
    let token_path = response.token_path.trim();
    if token_id.is_empty() || token_path.is_empty() {
        return Err("mint bridge token: daemon returned incomplete token metadata".to_owned());
    }
    let expires_at_label = response
        .expires_at
        .as_ref()
        .map(|ts| format_utc_timestamp(ts.seconds, ts.nanos))
        .unwrap_or_else(|| "Unknown".to_owned());
    Ok(BridgeTokenDisplay {
        token_id: token_id.to_owned(),
        token_path: token_path.to_owned(),
        expires_at_label,
        profile_id: profile_id.trim().to_owned(),
    })
}

pub fn bridge_token_ui_state(cx: &App) -> BridgeTokenUiState {
    cx.try_global::<SettingsUiState>()
        .map(|ui| ui.bridge_state.clone())
        .unwrap_or_default()
}

pub fn reset_bridge_token_ui_state(cx: &mut App) {
    let ui = cx.default_global::<SettingsUiState>();
    ui.bridge_req_seq = ui.bridge_req_seq.wrapping_add(1);
    ui.bridge_state = BridgeTokenUiState::Idle;
    ui.bridge_profile_draft = "default".to_owned();
    ui.bridge_ttl_secs = None;
}

pub fn trigger_mint_bridge_token(
    session: &DesktopSession,
    profile_id: &str,
    ttl_secs: Option<u32>,
    cx: &mut Context<DesktopSession>,
) {
    let profile = profile_id.trim().to_owned();
    let seq = {
        let ui = cx.default_global::<SettingsUiState>();
        ui.bridge_req_seq = ui.bridge_req_seq.wrapping_add(1);
        let seq = ui.bridge_req_seq;
        ui.bridge_state = BridgeTokenUiState::Minting {
            request_seq: seq,
            profile_id: profile.clone(),
        };
        seq
    };
    let rpc = session.mint_bridge_token(&profile, ttl_secs);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |_, cx| {
            let ui = cx.default_global::<SettingsUiState>();
            if ui.bridge_req_seq != seq {
                return;
            }
            match outcome {
                Ok(Ok(response)) => match format_bridge_token_response(&profile, &response) {
                    Ok(display) => ui.bridge_state = BridgeTokenUiState::Minted(display),
                    Err(err) => ui.bridge_state = BridgeTokenUiState::Error(err),
                },
                Ok(Err(err)) => {
                    ui.bridge_state = BridgeTokenUiState::Error(format!("mint bridge token: {err}"))
                }
                Err(join) => {
                    ui.bridge_state =
                        BridgeTokenUiState::Error(format!("mint bridge token: {join}"))
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

pub fn trigger_revoke_bridge_token(
    session: &mut DesktopSession,
    token_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    let token_id_owned = token_id.trim().to_owned();
    let seq = {
        let ui = cx.default_global::<SettingsUiState>();
        ui.bridge_req_seq = ui.bridge_req_seq.wrapping_add(1);
        ui.bridge_req_seq
    };
    let rpc = session.store.revoke_bridge_token(&token_id_owned);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            let stale = cx.default_global::<SettingsUiState>().bridge_req_seq != seq;
            if stale {
                return;
            }
            match outcome {
                Ok(Ok(receipt)) => match classify_receipt("revoke bridge token", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        cx.default_global::<SettingsUiState>().bridge_state =
                            BridgeTokenUiState::Revoked {
                                token_id: token_id_owned,
                            };
                        session.refresh_tab_bindings(cx);
                    }
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        cx.default_global::<SettingsUiState>().bridge_state =
                            BridgeTokenUiState::Error(message);
                    }
                },
                Ok(Err(err)) => {
                    cx.default_global::<SettingsUiState>().bridge_state =
                        BridgeTokenUiState::Error(format!("revoke bridge token: {err}"));
                }
                Err(join) => {
                    cx.default_global::<SettingsUiState>().bridge_state =
                        BridgeTokenUiState::Error(format!("revoke bridge token: {join}"));
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

fn bridge_profile_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("Profile ID (e.g. default)");
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(SETTINGS_BRIDGE_PROFILE_KEY, cfg, cx);
    let id = input.entity_id();
    let is_new = subscribed_inputs().lock().insert(id);
    if is_new {
        let initial = cx
            .try_global::<SettingsUiState>()
            .map(|ui| ui.bridge_profile_draft.clone())
            .unwrap_or_else(|| "default".to_owned());
        input.update(cx, |field, cx| field.sync_external(&initial, cx));
        cx.subscribe(&input, |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                cx.default_global::<SettingsUiState>().bridge_profile_draft = next.clone();
                cx.notify();
            }
        })
        .detach();
    }
    input
}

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
