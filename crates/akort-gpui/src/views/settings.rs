//! Settings: the page host, its shared parts, and the App, Tools and Keyboard pages.

mod app;
mod approval_rule;
pub(in crate::views) mod approvals;
mod bridge;
mod forge;
mod forge_ref;
mod general;
mod keyboard;
pub(in crate::views) mod page;
pub(in crate::views) mod parts;
mod remote;
#[cfg(test)]
mod safety_tests;
pub(in crate::views) mod search;
#[cfg(test)]
pub(in crate::views) mod test_support;
mod tools;
mod update_policy;
mod update_summary;
mod updates;
pub(in crate::views) mod widgets;

pub use approval_rule::{
    ModelPolicyDraft, build_model_approval_policy, model_policy_editor_feedback,
    reset_model_policy_editor_to_strict, set_model_policy_editor_draft_for_test,
    strict_default_model_policy,
};
pub use bridge::{
    BridgeOperation, BridgeTokenDisplay, BridgeTokenState, BridgeTokenUi, bridge_token_ui_state,
    format_bridge_token_response, reset_bridge_token_ui_state, trigger_mint_bridge_token,
    trigger_revoke_bridge_token,
};
pub use forge_ref::{
    FORGE_VAULT_MANAGED_BADGE, ForgeCredentialDisplay, ForgeCredentialSourceView,
    ForgeCredentialStatusView, forge_ref_cli_command, forge_ref_helper_error,
    format_forge_cli_command, parse_forge_credential_ref, redact_forge_display,
};
pub(in crate::views) use remote::render_sync_card;
pub use update_policy::{
    UpdatePolicyEdit, UpdatePolicyPatch, build_updated_policy, trigger_update_policy_edit,
    update_policy_edit,
};
pub use update_summary::{UpdateBannerSummary, update_banner_summary};

use std::collections::HashSet;

use akort_client::shadow::atlas::ENV_LOCAL;
use chrono::DateTime;
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Entity, EntityId, Global,
    InteractiveElement, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, div, px,
};

use crate::components;
use crate::layout::{LayoutRects, PORTRAIT_TOP_FRACTION};
use crate::session::{
    CoordinationAccountState, DesktopSession, ReceiptOutcome, SettingsAnchor, SettingsPage,
    classify_receipt, resolve_agent_route_view,
};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme;
use crate::v1;
use crate::views::shortcuts;

const SETTINGS_COORD_URL_KEY: &str = "settings-coord-url";
const SETTINGS_FORGE_REF_KEY: &str = "settings-forge-ref";

const DEFAULT_DRAIN_GRACE_SECS: u32 = 60;
const QUOTA_PRESETS: [u32; 5] = [0, 10, 20, 35, 50];
const DRAIN_GRACE_PRESETS: [u32; 3] = [30, 60, 120];
const BRIDGE_TTL_PRESETS: [(Option<u32>, &str); 5] = [
    (None, "Default"),
    (Some(3_600), "1 hour"),
    (Some(86_400), "1 day"),
    (Some(7 * 86_400), "7 days"),
    (Some(30 * 86_400), "30 days"),
];

fn format_utc_timestamp(seconds: i64, nanos: i32) -> String {
    DateTime::from_timestamp(seconds, nanos.max(0) as u32)
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "Unknown".to_owned())
}

#[derive(Debug, Clone, Default)]
struct SettingsUiState {
    forge_ref_draft: String,
    forge_command: Option<String>,
    forge_error: Option<String>,
    subscribed_inputs: HashSet<EntityId>,
    open_details: HashSet<SharedString>,
}

impl Global for SettingsUiState {}

fn forge_ref_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("env:GH_TOKEN or file:/abs/path");
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(SETTINGS_FORGE_REF_KEY, cfg, cx);
    if needs_subscription(&input, cx) {
        let initial = cx
            .try_global::<SettingsUiState>()
            .map(|ui| ui.forge_ref_draft.clone())
            .unwrap_or_default();
        input.update(cx, |field, cx| field.sync_external(&initial, cx));
        cx.subscribe(&input, |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                cx.default_global::<SettingsUiState>().forge_ref_draft = next.clone();
                cx.notify();
            }
        })
        .detach();
    }
    input
}

/// True the first time `input` is seen, so its change handler is attached once.
pub(in crate::views) fn needs_subscription(input: &Entity<TextInput>, cx: &mut App) -> bool {
    cx.default_global::<SettingsUiState>()
        .subscribed_inputs
        .insert(input.entity_id())
}

fn coord_url_input(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("https://sync.akort.dev");
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(SETTINGS_COORD_URL_KEY, cfg, cx);
    if needs_subscription(&input, cx) {
        let initial = session.coordination_account.server_url.clone();
        input.update(cx, |field, cx| field.sync_external(&initial, cx));
        cx.subscribe(&input, |session, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                session.coordination_account.server_url = next.clone();
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn backend_info_row(dev_mode: bool, backend_label: &str) -> Option<(&'static str, String)> {
    if dev_mode {
        Some(("Backend (dev)", backend_label.to_owned()))
    } else {
        None
    }
}

fn coord_signin_notice(_coord: &CoordinationAccountState) -> (&'static str, &'static str) {
    (
        "Sign-in requires server handshake",
        "Enter a reachable Coordination Server URL — sign-in completes via server auth handshake",
    )
}

fn active_thread_route(session: &DesktopSession) -> String {
    if let Some(root_id) = session.coordinator_agent_id() {
        let view = resolve_agent_route_view(&session.snapshot, &root_id);
        if !view.display_full.is_empty() {
            return view.display_full;
        }
    }
    "No route reported yet".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_jargon_hidden_unless_dev_mode() {
        assert_eq!(backend_info_row(false, "Shadow gRPC"), None);
        assert_eq!(
            backend_info_row(true, "Shadow gRPC"),
            Some(("Backend (dev)", "Shadow gRPC".to_owned()))
        );
    }

    #[test]
    fn coord_signin_does_not_fabricate_signed_in_identity() {
        let state = CoordinationAccountState {
            enabled: true,
            ..CoordinationAccountState::default()
        };
        let (title, detail) = coord_signin_notice(&state);
        assert!(!state.signed_in);
        assert!(state.user_email.is_none());
        assert!(state.user_initials.is_none());
        assert_eq!(
            detail,
            "Enter a reachable Coordination Server URL — sign-in completes via server auth handshake"
        );
        assert!(!title.contains("Signed in"));
    }
}
