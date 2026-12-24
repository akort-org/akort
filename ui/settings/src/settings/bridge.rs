//! Browser extension pairing card; bearer tokens stay in the host file.

use std::collections::HashMap;

use super::parts::{disclosure_row, select};
use super::tools_rows::{copy_row, disclosure_body};
use super::widgets::{col, field, notice, row, rows_card, setting_row};
use super::*;
use akort_ui_kit::components::Tone;
use akort_ui_session::request_text::active_browser_tab_bindings;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeTokenDisplay {
    pub token_id: String,
    pub token_path: String,
    pub expires_at_label: String,
    pub profile_id: String,
}

/// Last state the host confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum BridgeTokenState {
    #[default]
    Idle,
    Minted(BridgeTokenDisplay),
    Revoked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeOperation {
    Minting { profile_id: String },
    Revoking,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BridgeTokenUi {
    pub confirmed: BridgeTokenState,
    pub pending: Option<BridgeOperation>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
struct BridgeUi {
    profile_draft: String,
    ttl_secs: Option<u32>,
    op_seq: u64,
    token: BridgeTokenUi,
}

impl Default for BridgeUi {
    fn default() -> Self {
        Self {
            profile_draft: "default".to_owned(),
            ttl_secs: None,
            op_seq: 0,
            token: BridgeTokenUi::default(),
        }
    }
}

impl BridgeUi {
    /// Claims the card for one operation; `None` while another is still running.
    fn begin(&mut self, operation: BridgeOperation) -> Option<u64> {
        if self.token.pending.is_some() {
            return None;
        }
        self.op_seq = self.op_seq.wrapping_add(1);
        self.token.pending = Some(operation);
        self.token.error = None;
        Some(self.op_seq)
    }

    /// Settles operation `seq`; a failure keeps the last confirmed token on screen.
    fn finish(&mut self, seq: u64, result: Result<BridgeTokenState, String>) -> bool {
        if self.op_seq != seq {
            return false;
        }
        self.token.pending = None;
        match result {
            Ok(confirmed) => self.token.confirmed = confirmed,
            Err(message) => self.token.error = Some(message),
        }
        true
    }
}

#[derive(Default)]
struct BridgeUis(HashMap<EntityId, BridgeUi>);

impl Global for BridgeUis {}

fn bridge_ui(session_id: EntityId, cx: &mut App) -> &mut BridgeUi {
    cx.default_global::<BridgeUis>()
        .0
        .entry(session_id)
        .or_default()
}

pub fn format_bridge_token_response(
    profile_id: &str,
    response: &v1::MintBridgeTokenResponse,
) -> Result<BridgeTokenDisplay, String> {
    if let Some(receipt) = response.receipt.as_ref() {
        match classify_receipt("Access was not created", receipt) {
            ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {}
            ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                return Err(message);
            }
        }
    }
    let token_id = response.token_id.trim();
    let token_path = response.token_path.trim();
    if token_id.is_empty() || token_path.is_empty() {
        return Err("Access was not created: the host did not return the token file.".to_owned());
    }
    let expires_at_label = response
        .expires_at
        .as_ref()
        .map(|ts| format_utc_timestamp(ts.seconds, ts.nanos))
        .unwrap_or_else(|| "at an unknown time".to_owned());
    Ok(BridgeTokenDisplay {
        token_id: token_id.to_owned(),
        token_path: token_path.to_owned(),
        expires_at_label,
        profile_id: profile_id.trim().to_owned(),
    })
}

pub fn bridge_token_ui_state(session_id: EntityId, cx: &App) -> BridgeTokenUi {
    cx.try_global::<BridgeUis>()
        .and_then(|uis| uis.0.get(&session_id))
        .map(|ui| ui.token.clone())
        .unwrap_or_default()
}

pub fn reset_bridge_token_ui_state(session_id: EntityId, cx: &mut App) {
    let ui = bridge_ui(session_id, cx);
    *ui = BridgeUi {
        op_seq: ui.op_seq.wrapping_add(1),
        ..BridgeUi::default()
    };
}

#[cfg(test)]
pub(super) fn confirm_token_for_test(
    session_id: EntityId,
    token: BridgeTokenDisplay,
    cx: &mut App,
) {
    bridge_ui(session_id, cx).token.confirmed = BridgeTokenState::Minted(token);
}

pub fn trigger_mint_bridge_token(
    session: &DesktopSession,
    profile_id: &str,
    ttl_secs: Option<u32>,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let profile = profile_id.trim().to_owned();
    let Some(seq) = bridge_ui(session_id, cx).begin(BridgeOperation::Minting {
        profile_id: profile.clone(),
    }) else {
        return;
    };
    let rpc = session.mint_bridge_token(&profile, ttl_secs);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |_, cx| {
            let result = match outcome {
                Ok(Ok(response)) => {
                    format_bridge_token_response(&profile, &response).map(BridgeTokenState::Minted)
                }
                Ok(Err(err)) => Err(format!("Access was not created: {err}")),
                Err(join) => Err(format!("Access was not created: {join}")),
            };
            if bridge_ui(session_id, cx).finish(seq, result) {
                cx.notify();
            }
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
    let session_id = cx.entity_id();
    let Some(seq) = bridge_ui(session_id, cx).begin(BridgeOperation::Revoking) else {
        return;
    };
    let rpc = session.store.revoke_bridge_token(token_id.trim());
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            let result = match outcome {
                Ok(Ok(receipt)) => match classify_receipt("Access was not removed", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        Ok(BridgeTokenState::Revoked)
                    }
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        Err(message)
                    }
                },
                Ok(Err(err)) => Err(format!("Access was not removed: {err}")),
                Err(join) => Err(format!("Access was not removed: {join}")),
            };
            let revoked = result.is_ok();
            if bridge_ui(session_id, cx).finish(seq, result) {
                if revoked {
                    session.refresh_tab_bindings(cx);
                }
                cx.notify();
            }
        })
        .ok();
    })
    .detach();
    cx.notify();
}

fn bridge_profile_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let session_id = cx.entity_id();
    let mut cfg = TextInputConfig::single_line("Profile ID (e.g. default)");
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(&format!("settings-bridge-profile-{session_id}"), cfg, cx);
    if needs_subscription(&input, cx) {
        let initial = bridge_ui(session_id, cx).profile_draft.clone();
        input.update(cx, |field, cx| field.sync_external(&initial, cx));
        cx.subscribe(&input, move |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                bridge_ui(session_id, cx).profile_draft = next.clone();
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn pairing_state(token: &BridgeTokenUi) -> (&'static str, Tone) {
    match (&token.pending, &token.confirmed) {
        (Some(BridgeOperation::Minting { .. }), _) => ("Creating access", Tone::Info),
        (Some(BridgeOperation::Revoking), _) => ("Removing access", Tone::Info),
        (None, _) if token.error.is_some() => ("Failed", Tone::Danger),
        (None, BridgeTokenState::Minted(_)) => ("Ready to pair", Tone::Positive),
        (None, BridgeTokenState::Idle) => ("Not paired here", Tone::Neutral),
        (None, BridgeTokenState::Revoked) => ("Access removed", Tone::Neutral),
    }
}

impl BridgeUi {
    fn expiry_label(&self) -> &'static str {
        BRIDGE_TTL_PRESETS
            .into_iter()
            .find(|(ttl, _)| *ttl == self.ttl_secs)
            .map_or("Custom", |(_, label)| label)
    }

    fn profile_label(&self) -> String {
        match self.profile_draft.trim() {
            "" => "No profile".to_owned(),
            profile => format!("Profile: {profile}"),
        }
    }
}

/// The card's values, for Settings search.
pub(super) struct BridgeFacts {
    pub(super) pairing: &'static str,
    pub(super) expires_after: &'static str,
    pub(super) profile: String,
}

pub(super) fn bridge_facts(session_id: EntityId, cx: &mut App) -> BridgeFacts {
    let ui = bridge_ui(session_id, cx);
    BridgeFacts {
        pairing: pairing_state(&ui.token).0,
        expires_after: ui.expiry_label(),
        profile: ui.profile_label(),
    }
}

pub(super) fn render_bridge_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let ui = bridge_ui(cx.entity_id(), cx).clone();
    let shared_tabs = active_browser_tab_bindings(&session.snapshot).len();
    let shared_tabs = components::text(
        theme::size::CHROME + bump,
        theme::BODY,
        shared_tabs.to_string(),
    );
    let (label, tone) = pairing_state(&ui.token);
    let status = setting_row(
        "Browser pairing",
        Some("Lets the Akort extension share browser tabs with your agents.".into()),
        components::state_pill(label, tone.fg(), tone.fill())
            .debug_selector(move || format!("settings-bridge-status:{label}")),
        bump,
    );
    let expires = select(
        session,
        "settings-bridge-ttl",
        ui.expiry_label(),
        BRIDGE_TTL_PRESETS.map(|(ttl, label)| (label.into(), ttl)),
        |_, ttl, cx| bridge_ui(cx.entity_id(), cx).ttl_secs = ttl,
        bump,
        cx,
    );
    let mut rows = vec![
        status.into_any_element(),
        setting_row("Tabs shared now", None, shared_tabs, bump).into_any_element(),
        setting_row(
            "Access expires after",
            Some("Used the next time you create access.".into()),
            expires,
            bump,
        )
        .into_any_element(),
        setting_row(
            "Extension access",
            Some("Kept in a private file on the host, never shown here.".into()),
            render_actions(&ui, cx),
            bump,
        )
        .into_any_element(),
    ];
    if let Some(outcome) = render_outcome(&ui.token, bump) {
        rows.push(col().p(px(12.0)).child(outcome).into_any_element());
    }
    rows.push(render_advanced(&ui, bump, cx).into_any_element());
    rows_card(rows)
}

fn render_advanced(ui: &BridgeUi, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let value = ui.profile_label();
    disclosure_row(
        "settings-bridge-advanced",
        "Advanced",
        None,
        value,
        bump,
        cx,
        |cx| {
            let input = bridge_profile_input(cx);
            let body = disclosure_body().child(field("Browser profile", input, bump));
            let BridgeTokenState::Minted(display) = &ui.token.confirmed else {
                return body;
            };
            let rows = [
                (
                    "settings-bridge-copy-file",
                    "Token file",
                    display.token_path.clone(),
                ),
                (
                    "settings-bridge-copy-profile",
                    "Profile with access",
                    display.profile_id.clone(),
                ),
                (
                    "settings-bridge-copy-id",
                    "Token id",
                    display.token_id.clone(),
                ),
            ];
            body.child(
                col().children(rows.map(|(id, label, value)| copy_row(id, label, value, bump, cx))),
            )
        },
    )
}

fn render_actions(ui: &BridgeUi, cx: &mut Context<DesktopSession>) -> Div {
    let minted = match &ui.token.confirmed {
        BridgeTokenState::Minted(display) => Some(display.token_id.clone()),
        _ => None,
    };
    let (revoke_label, mint_label, reason) = match &ui.token.pending {
        Some(BridgeOperation::Revoking) => (
            "Removing…",
            "Replace access",
            Some("Waiting for the host to remove access"),
        ),
        Some(BridgeOperation::Minting { .. }) => (
            "Remove access",
            "Creating…",
            Some("Waiting for the host to create access"),
        ),
        None if minted.is_some() => ("Remove access", "Replace access", None),
        None => ("Remove access", "Create access", None),
    };
    let mut actions = row().gap(px(8.0));
    if let Some(token_id) = minted.clone() {
        let revoke = match reason {
            Some(reason) => {
                components::disabled_cta("settings-bridge-revoke", revoke_label, reason)
            }
            None => components::danger_button("settings-bridge-revoke", revoke_label).on_click(
                cx.listener(move |s, _: &ClickEvent, _, cx| {
                    trigger_revoke_bridge_token(s, &token_id, cx);
                }),
            ),
        };
        actions = actions.child(revoke.debug_selector(|| "settings-bridge-revoke".to_owned()));
    }
    let mint = match reason {
        Some(reason) => components::disabled_cta("settings-bridge-mint", mint_label, reason),
        None => {
            let button = if minted.is_some() {
                components::secondary_button("settings-bridge-mint", mint_label)
            } else {
                components::primary_button("settings-bridge-mint", mint_label)
            };
            button.on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                let ui = bridge_ui(cx.entity_id(), cx);
                let (profile, ttl) = (ui.profile_draft.clone(), ui.ttl_secs);
                trigger_mint_bridge_token(s, &profile, ttl, cx);
            }))
        }
    };
    actions.child(mint.debug_selector(|| "settings-bridge-mint".to_owned()))
}

fn render_outcome(token: &BridgeTokenUi, bump: f32) -> Option<Div> {
    let confirmed = match (&token.pending, &token.confirmed) {
        (Some(BridgeOperation::Minting { profile_id }), _) => Some(notice(
            Tone::Info,
            format!("Creating access for the {profile_id} profile…"),
            bump,
        )),
        (Some(BridgeOperation::Revoking), _) => {
            Some(notice(Tone::Info, "Removing the extension's access…", bump))
        }
        (None, BridgeTokenState::Idle) => None,
        (None, BridgeTokenState::Minted(display)) => Some(notice(
            Tone::Positive,
            format!("Access created. Expires {}.", display.expires_at_label),
            bump,
        )),
        (None, BridgeTokenState::Revoked) => Some(notice(
            Tone::Neutral,
            "The extension can no longer reach your agents. Create access to pair again.",
            bump,
        )),
    };
    let failed = token
        .error
        .as_ref()
        .map(|error| notice(Tone::Danger, error.clone(), bump));
    (confirmed.is_some() || failed.is_some())
        .then(|| col().gap(px(8.0)).children(failed).children(confirmed))
}
