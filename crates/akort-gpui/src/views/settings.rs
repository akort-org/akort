//! Tabbed Settings surface: General, Remote & Account, Routing & Models, and Keyboard.

use std::collections::HashSet;
use std::sync::OnceLock;

use akort_client::shadow::atlas::ENV_LOCAL;
use chrono::DateTime;
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Entity, EntityId, FontWeight, Global,
    InteractiveElement, IntoElement, ParentElement, SharedString, Stateful,
    StatefulInteractiveElement, Styled, div, prelude::FluentBuilder as _, px,
};
use parking_lot::Mutex;

use crate::components;
use crate::layout::{LayoutRects, PORTRAIT_TOP_FRACTION};
use crate::session::{
    CoordinationAccountState, DesktopSession, EnvTab, ManagementView, ReceiptOutcome,
    RemoteConnectMode, RoutingTab, SettingsTab, classify_receipt, resolve_agent_route_view,
};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme::{self, ThemeId, Token};
use crate::v1;
use crate::views::shortcuts;

const SETTINGS_COORD_URL_KEY: &str = "settings-coord-url";
const SETTINGS_FORGE_REF_KEY: &str = "settings-forge-ref";
const SETTINGS_BRIDGE_PROFILE_KEY: &str = "settings-bridge-profile";
const SETTINGS_MODEL_ROLE_KEY: &str = "settings-model-role-key";
const SETTINGS_MODEL_MODEL_KEY: &str = "settings-model-model-key";

const DEFAULT_DRAIN_GRACE_SECS: u32 = 60;
const QUOTA_PRESETS: [u32; 5] = [0, 10, 20, 35, 50];
const DRAIN_GRACE_PRESETS: [u32; 3] = [30, 60, 120];
const BRIDGE_TTL_PRESETS: [(Option<u32>, &str); 5] = [
    (None, "Default (30d)"),
    (Some(3_600), "1h"),
    (Some(86_400), "24h"),
    (Some(7 * 86_400), "7d"),
    (Some(30 * 86_400), "30d"),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdatePolicyPatch {
    pub auto_check: Option<bool>,
    pub auto_stage: Option<bool>,
    pub channel: Option<v1::UpdateChannel>,
    pub drain_grace_secs: Option<u32>,
}

fn default_update_policy() -> v1::UpdatePolicy {
    v1::UpdatePolicy {
        auto_check: true,
        auto_stage: true,
        channel: Some(v1::UpdateChannel::Stable as i32),
        drain_grace_secs: DEFAULT_DRAIN_GRACE_SECS,
        manifest_url: None,
    }
}

pub fn build_updated_policy(
    current: Option<&v1::UpdatePolicy>,
    patch: UpdatePolicyPatch,
) -> v1::UpdatePolicy {
    let mut policy = current.cloned().unwrap_or_else(default_update_policy);
    if let Some(auto_check) = patch.auto_check {
        policy.auto_check = auto_check;
    }
    if let Some(auto_stage) = patch.auto_stage {
        policy.auto_stage = auto_stage;
    }
    if let Some(channel) = patch.channel {
        policy.channel = Some(channel as i32);
    }
    if let Some(grace) = patch.drain_grace_secs {
        policy.drain_grace_secs = grace;
    }
    policy.manifest_url = current.and_then(|current| current.manifest_url.clone());
    policy
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateBannerSummary {
    pub badge: String,
    pub headline: String,
    pub detail: String,
    pub progress_pct: Option<f32>,
    pub is_ready: bool,
    pub is_error: bool,
}

fn update_progress_pct(status: &v1::UpdateStatus) -> Option<f32> {
    let progress = status.progress.as_ref()?;
    if progress.total_bytes == 0 {
        return None;
    }
    let pct = (progress.downloaded_bytes as f64 / progress.total_bytes as f64 * 100.0)
        .clamp(0.0, 100.0) as f32;
    Some(pct)
}

pub fn update_banner_summary(status: Option<&v1::UpdateStatus>) -> UpdateBannerSummary {
    let Some(status) = status else {
        return UpdateBannerSummary {
            badge: "Status not loaded".to_owned(),
            headline: "Update status not loaded — click Refresh to read daemon policy".to_owned(),
            detail:
                "Daemon update policy, channel and drain grace are unknown until status is loaded."
                    .to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        };
    };
    let available_version = status
        .available
        .as_ref()
        .map(|c| c.version.clone())
        .filter(|v| !v.is_empty());
    let staged_version = status
        .staged
        .as_ref()
        .map(|c| c.version.clone())
        .filter(|v| !v.is_empty());
    let phase = status
        .phase
        .and_then(|raw| v1::UpdatePhase::try_from(raw).ok())
        .unwrap_or(v1::UpdatePhase::Idle);
    match phase {
        v1::UpdatePhase::Idle => UpdateBannerSummary {
            badge: "Up to date".to_owned(),
            headline: format!("Up to date · v{}", status.current_version),
            detail: "No update is currently staged.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::Checking => UpdateBannerSummary {
            badge: "Checking".to_owned(),
            headline: "Checking for updates".to_owned(),
            detail: "Contacting the release manifest.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::Available => {
            let version = available_version.clone().unwrap_or_default();
            UpdateBannerSummary {
                badge: "Update available".to_owned(),
                headline: if version.is_empty() {
                    "Update available".to_owned()
                } else {
                    format!("Update available · v{version}")
                },
                detail: "Stage the update to verify and download it before applying.".to_owned(),
                progress_pct: None,
                is_ready: false,
                is_error: false,
            }
        }
        v1::UpdatePhase::Staging => UpdateBannerSummary {
            badge: "Staging".to_owned(),
            headline: "Downloading and verifying update".to_owned(),
            detail: match status.progress.as_ref() {
                Some(progress) if progress.total_bytes > 0 => format!(
                    "Downloaded {} of {} bytes",
                    progress.downloaded_bytes, progress.total_bytes
                ),
                _ => "Preparing the staged artifact.".to_owned(),
            },
            progress_pct: update_progress_pct(status),
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::Staged => {
            let version = staged_version
                .clone()
                .or(available_version)
                .unwrap_or_default();
            UpdateBannerSummary {
                badge: "Update ready".to_owned(),
                headline: if version.is_empty() {
                    "Update ready".to_owned()
                } else {
                    format!("Update ready · v{version}")
                },
                detail: "Choose Desktop, Daemon (wait turns), or Hibernate & Apply.".to_owned(),
                progress_pct: update_progress_pct(status),
                is_ready: true,
                is_error: false,
            }
        }
        v1::UpdatePhase::Draining => UpdateBannerSummary {
            badge: "Draining".to_owned(),
            headline: "Draining active turns before applying update".to_owned(),
            detail: "New launches are held until the drain window completes.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::Applying => UpdateBannerSummary {
            badge: "Applying".to_owned(),
            headline: "Applying update".to_owned(),
            detail: "The host will restart and resume interrupted work.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: false,
        },
        v1::UpdatePhase::RolledBack => UpdateBannerSummary {
            badge: "Rolled back".to_owned(),
            headline: "Update rolled back".to_owned(),
            detail: "The previous version was restored after a failed activation.".to_owned(),
            progress_pct: None,
            is_ready: false,
            is_error: true,
        },
        v1::UpdatePhase::Failed => UpdateBannerSummary {
            badge: "Failed".to_owned(),
            headline: "Update failed".to_owned(),
            detail: status
                .last_error
                .clone()
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| "The last update attempt failed.".to_owned()),
            progress_pct: None,
            is_ready: false,
            is_error: true,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeCredentialSourceView {
    Env(String),
    File(String),
    Vault,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgeCredentialStatusView {
    NotProvisioned,
    Provisioned {
        forge: String,
        source: ForgeCredentialSourceView,
    },
    VaultUnavailable,
    VaultError(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeCredentialDisplay {
    pub badge: &'static str,
    pub provenance: String,
    pub cli_hint: String,
    pub is_provisioned: bool,
}

fn is_valid_forge_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_valid_forge_secret_path(path: &str) -> bool {
    path.starts_with('/') && !path.chars().any(char::is_control)
}

pub fn parse_forge_credential_ref(raw: &str) -> Result<ForgeCredentialSourceView, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(
            "Forge credential reference must be env:NAME or file:/absolute/path".to_owned(),
        );
    }
    if let Some(name) = trimmed.strip_prefix("env:") {
        if is_valid_forge_env_name(name) {
            return Ok(ForgeCredentialSourceView::Env(name.to_owned()));
        }
        return Err("Environment reference must use an identifier like env:GH_TOKEN".to_owned());
    }
    if let Some(path) = trimmed.strip_prefix("file:") {
        if is_valid_forge_secret_path(path) {
            return Ok(ForgeCredentialSourceView::File(path.to_owned()));
        }
        return Err(
            "File reference must use an absolute path like file:/run/secrets/gh".to_owned(),
        );
    }
    Err(
        "Forge credential reference must be env:NAME or file:/absolute/path (never a raw token)"
            .to_owned(),
    )
}

pub fn redact_forge_display(status: &ForgeCredentialStatusView) -> ForgeCredentialDisplay {
    match status {
        ForgeCredentialStatusView::NotProvisioned => ForgeCredentialDisplay {
            badge: "Not provisioned",
            provenance: "No forge credential reference configured".to_owned(),
            cli_hint: "Configure env:GH_TOKEN or file:/absolute/path for GitHub PR sync."
                .to_owned(),
            is_provisioned: false,
        },
        ForgeCredentialStatusView::Provisioned { forge, source } => {
            let provenance = match source {
                ForgeCredentialSourceView::Env(name) => format!("env:{name}"),
                ForgeCredentialSourceView::File(path) => format!("file:{path}"),
                ForgeCredentialSourceView::Vault => "Vault".to_owned(),
            };
            ForgeCredentialDisplay {
                badge: "Provisioned",
                provenance,
                cli_hint: format!(
                    "{forge} PR sync uses this reference; the secret value is never displayed."
                ),
                is_provisioned: true,
            }
        }
        ForgeCredentialStatusView::VaultUnavailable => ForgeCredentialDisplay {
            badge: "Vault unavailable",
            provenance: "Host credential vault is unavailable".to_owned(),
            cli_hint: "Start or unlock the host credential vault before provisioning forge sync."
                .to_owned(),
            is_provisioned: false,
        },
        ForgeCredentialStatusView::VaultError(_) => ForgeCredentialDisplay {
            badge: "Vault error",
            provenance: "Credential vault read failed".to_owned(),
            cli_hint: "Forge credential unavailable; reconfigure the source reference or retry."
                .to_owned(),
            is_provisioned: false,
        },
    }
}

pub const FORGE_VAULT_MANAGED_BADGE: &str = "Managed by akortd vault";

fn shell_quote_arg(arg: &str) -> String {
    let is_safe = !arg.is_empty()
        && arg.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'/' | b'_' | b'.' | b'-' | b':' | b'=' | b'+' | b'@' | b','
                )
        });
    if is_safe {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

pub fn format_forge_cli_command(source: &ForgeCredentialSourceView) -> Option<String> {
    match source {
        ForgeCredentialSourceView::Env(name) if is_valid_forge_env_name(name) => Some(format!(
            "akortd --forge-token {}",
            shell_quote_arg(&format!("github=env:{name}"))
        )),
        ForgeCredentialSourceView::File(path) if is_valid_forge_secret_path(path) => Some(format!(
            "akortd --forge-token {}",
            shell_quote_arg(&format!("github=file:{path}"))
        )),
        ForgeCredentialSourceView::Vault => None,
        _ => None,
    }
}

pub fn forge_ref_helper_error(raw: &str) -> Option<String> {
    parse_forge_credential_ref(raw).err()
}

pub fn forge_ref_cli_command(raw: &str) -> Result<String, String> {
    let source = parse_forge_credential_ref(raw)?;
    format_forge_cli_command(&source).ok_or_else(|| {
        "Forge credential reference must be env:NAME or file:/absolute/path (never a raw token)"
            .to_owned()
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPolicyDraft {
    pub role_key: String,
    pub model_key: String,
    pub require_owner_approval: bool,
    pub min_remaining_quota_pct: Option<u32>,
    pub policy_revision: u64,
}

pub fn build_model_approval_policy(
    draft: &ModelPolicyDraft,
) -> Result<v1::ModelApprovalPolicy, String> {
    let role_key = draft.role_key.trim();
    let model_key = draft.model_key.trim();
    if role_key.is_empty() || model_key.is_empty() {
        return Err("Role key and model key are required".to_owned());
    }
    if let Some(pct) = draft.min_remaining_quota_pct
        && pct > 100
    {
        return Err("Minimum remaining quota must be between 0% and 100%".to_owned());
    }
    Ok(v1::ModelApprovalPolicy {
        role_key: role_key.to_owned(),
        model_key: model_key.to_owned(),
        require_owner_approval: draft.require_owner_approval,
        min_remaining_quota_pct: draft.min_remaining_quota_pct,
        policy_revision: draft.policy_revision,
    })
}

pub fn strict_default_model_policy(
    role_key: &str,
    model_key: &str,
    policy_revision: u64,
) -> v1::ModelApprovalPolicy {
    v1::ModelApprovalPolicy {
        role_key: role_key.trim().to_owned(),
        model_key: model_key.trim().to_owned(),
        require_owner_approval: true,
        min_remaining_quota_pct: None,
        policy_revision,
    }
}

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

fn format_utc_timestamp(seconds: i64, nanos: i32) -> String {
    DateTime::from_timestamp(seconds, nanos.max(0) as u32)
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "Unknown".to_owned())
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

#[derive(Debug, Clone)]
struct SettingsUiState {
    forge_ref_draft: String,
    forge_command: Option<String>,
    forge_error: Option<String>,
    bridge_profile_draft: String,
    bridge_ttl_secs: Option<u32>,
    bridge_req_seq: u64,
    bridge_state: BridgeTokenUiState,
    model_role_draft: String,
    model_model_draft: String,
    model_require_approval: bool,
    model_min_quota_pct: Option<u32>,
    model_policy_req_seq: u64,
    model_policy_error: Option<String>,
    model_policy_notice: Option<String>,
}

impl Default for SettingsUiState {
    fn default() -> Self {
        Self {
            forge_ref_draft: String::new(),
            forge_command: None,
            forge_error: None,
            bridge_profile_draft: "default".to_owned(),
            bridge_ttl_secs: None,
            bridge_req_seq: 0,
            bridge_state: BridgeTokenUiState::Idle,
            model_role_draft: String::new(),
            model_model_draft: String::new(),
            model_require_approval: true,
            model_min_quota_pct: None,
            model_policy_req_seq: 0,
            model_policy_error: None,
            model_policy_notice: None,
        }
    }
}

impl Global for SettingsUiState {}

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

pub fn set_model_policy_editor_draft_for_test(
    role_key: &str,
    model_key: &str,
    require_owner_approval: bool,
    min_remaining_quota_pct: Option<u32>,
    cx: &mut App,
) {
    let ui = cx.default_global::<SettingsUiState>();
    ui.model_role_draft = role_key.to_owned();
    ui.model_model_draft = model_key.to_owned();
    ui.model_require_approval = require_owner_approval;
    ui.model_min_quota_pct = min_remaining_quota_pct;
    ui.model_policy_error = None;
    ui.model_policy_notice = None;
}

pub fn model_policy_editor_feedback(cx: &App) -> (Option<String>, Option<String>) {
    cx.try_global::<SettingsUiState>()
        .map(|ui| {
            (
                ui.model_policy_notice.clone(),
                ui.model_policy_error.clone(),
            )
        })
        .unwrap_or((None, None))
}

fn dispatch_model_policy_update(
    session: &mut DesktopSession,
    policy: v1::ModelApprovalPolicy,
    pending_notice: String,
    success_notice: String,
    cx: &mut Context<DesktopSession>,
) {
    let (role_key, model_key) = (policy.role_key.clone(), policy.model_key.clone());
    let seq = {
        let ui = cx.default_global::<SettingsUiState>();
        ui.model_policy_req_seq = ui.model_policy_req_seq.wrapping_add(1);
        let seq = ui.model_policy_req_seq;
        ui.model_policy_error = None;
        ui.model_policy_notice = Some(pending_notice);
        seq
    };
    let rpc = session.store.set_model_approval_policy(policy);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            if cx.default_global::<SettingsUiState>().model_policy_req_seq != seq {
                return;
            }
            match outcome {
                Ok(Ok(receipt)) => match classify_receipt("model approval policy", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        {
                            let ui = cx.default_global::<SettingsUiState>();
                            ui.model_policy_error = None;
                            ui.model_policy_notice = Some(success_notice);
                        }
                        session.last_error = None;
                        session.refresh_model_approval_policy(&role_key, &model_key, cx);
                    }
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        let ui = cx.default_global::<SettingsUiState>();
                        ui.model_policy_notice = None;
                        ui.model_policy_error = Some(message);
                    }
                },
                Ok(Err(error)) => {
                    let ui = cx.default_global::<SettingsUiState>();
                    ui.model_policy_notice = None;
                    ui.model_policy_error = Some(format!("model approval policy: {error}"));
                }
                Err(join) => {
                    let ui = cx.default_global::<SettingsUiState>();
                    ui.model_policy_notice = None;
                    ui.model_policy_error = Some(format!("model approval policy: {join}"));
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

pub fn reset_model_policy_editor_to_strict(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Result<v1::ModelApprovalPolicy, String> {
    let (role, model) = {
        let ui = cx.default_global::<SettingsUiState>();
        ui.model_require_approval = true;
        ui.model_min_quota_pct = None;
        (
            ui.model_role_draft.trim().to_owned(),
            ui.model_model_draft.trim().to_owned(),
        )
    };
    let loaded = session
        .model_approval_policy(&role, &model)
        .map(|p| p.policy_revision)
        .unwrap_or(0);
    let draft = ModelPolicyDraft {
        role_key: role,
        model_key: model,
        require_owner_approval: true,
        min_remaining_quota_pct: None,
        policy_revision: loaded.max(1),
    };
    match build_model_approval_policy(&draft) {
        Ok(policy) => {
            let pending = format!(
                "Resetting {} · {} to strict policy — awaiting daemon confirmation",
                policy.role_key, policy.model_key
            );
            let done = format!(
                "Reset {} · {} to strict policy",
                policy.role_key, policy.model_key
            );
            dispatch_model_policy_update(session, policy.clone(), pending, done, cx);
            Ok(policy)
        }
        Err(error) => {
            let ui = cx.default_global::<SettingsUiState>();
            ui.model_policy_notice = None;
            ui.model_policy_error = Some(error.clone());
            cx.notify();
            Err(error)
        }
    }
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

fn forge_ref_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("env:GH_TOKEN or file:/abs/path");
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(SETTINGS_FORGE_REF_KEY, cfg, cx);
    let id = input.entity_id();
    let is_new = subscribed_inputs().lock().insert(id);
    if is_new {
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

fn model_role_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("Role key (e.g. builder)");
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(SETTINGS_MODEL_ROLE_KEY, cfg, cx);
    let id = input.entity_id();
    let is_new = subscribed_inputs().lock().insert(id);
    if is_new {
        let initial = cx
            .try_global::<SettingsUiState>()
            .map(|ui| ui.model_role_draft.clone())
            .unwrap_or_default();
        input.update(cx, |field, cx| field.sync_external(&initial, cx));
        cx.subscribe(&input, |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                cx.default_global::<SettingsUiState>().model_role_draft = next.clone();
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn model_key_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("Model key (e.g. gpt-6.3-astra)");
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(SETTINGS_MODEL_MODEL_KEY, cfg, cx);
    let id = input.entity_id();
    let is_new = subscribed_inputs().lock().insert(id);
    if is_new {
        let initial = cx
            .try_global::<SettingsUiState>()
            .map(|ui| ui.model_model_draft.clone())
            .unwrap_or_default();
        input.update(cx, |field, cx| field.sync_external(&initial, cx));
        cx.subscribe(&input, |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                cx.default_global::<SettingsUiState>().model_model_draft = next.clone();
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn subscribed_inputs() -> &'static Mutex<HashSet<EntityId>> {
    static IDS: OnceLock<Mutex<HashSet<EntityId>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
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
    let id = input.entity_id();
    let is_new = subscribed_inputs().lock().insert(id);
    if is_new {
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

fn settings_tabs() -> [(SettingsTab, &'static str, &'static str); 4] {
    [
        (SettingsTab::General, "General", "settings"),
        (SettingsTab::Remote, "Remote & Account", "shield-check"),
        (
            SettingsTab::Routing,
            "Routing & Models",
            "sliders-horizontal",
        ),
        (SettingsTab::Keyboard, "Keyboard", "keyboard"),
    ]
}

fn composer_shortcut_rows() -> Vec<(&'static str, Vec<SharedString>)> {
    vec![
        ("Send / Queue", vec!["↵".into()]),
        ("Newline", vec!["⇧↵".into()]),
        ("Steer now", vec![shortcuts::chord("↵")]),
    ]
}

fn navigation_shortcut_rows() -> Vec<(&'static str, Vec<SharedString>)> {
    vec![
        ("New thread", vec![shortcuts::chord("N")]),
        (
            "Switch model / Context handoff",
            vec![shortcuts::chord("M")],
        ),
        ("Settings", vec![shortcuts::chord(",")]),
        ("Command palette", vec![shortcuts::chord("K")]),
        (
            "Toggle sidebar or portrait drawer",
            vec![shortcuts::chord("B")],
        ),
        ("Dismiss topmost overlay layer", vec!["Esc".into()]),
        ("Switch Control Panel tabs", vec![shortcuts::chord("1–6")]),
        ("Pop out active surface", vec![shortcuts::shift_chord("O")]),
        (
            "Reset / zoom in / zoom out",
            vec![
                shortcuts::chord("0"),
                shortcuts::chord("="),
                shortcuts::chord("-"),
            ],
        ),
    ]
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

fn active_default_route_summary(session: &DesktopSession) -> String {
    if let Some(root_id) = session.coordinator_agent_id() {
        let view = resolve_agent_route_view(&session.snapshot, &root_id);
        if !view.display_full.is_empty() {
            return view.display_full;
        }
    }
    "No default route configured".to_owned()
}

pub fn render_settings(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(crate::layout::PANEL_TOOLBAR_H))
        .px(px(14.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::icon("settings", 14.0, theme::MUTED))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, "Settings")
                        .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(
            components::secondary_button("settings-close", "Done")
                .h(px(24.0))
                .px(px(10.0))
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.set_settings_open(false, cx))),
        );

    let tab_strip = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .flex_none()
        .gap(px(4.0))
        .px(px(14.0))
        .py(px(8.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .children(settings_tabs().into_iter().map(|(tab, label, icon_name)| {
            let active = session.settings_tab == tab;
            let btn = div()
                .id(SharedString::from(format!("settings-tab-{label}")))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .h(px(28.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_size(theme::type_px(theme::size::CHROME, bump))
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if active { theme::INK } else { theme::MUTED })
                .child(components::icon(
                    icon_name,
                    12.5,
                    if active { theme::INK } else { theme::TERTIARY },
                ))
                .child(label)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.set_settings_tab(tab, cx);
                }));
            if active {
                btn.bg(theme::RAISED)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
            } else {
                btn.hover(|s| s.bg(theme::PANEL).text_color(theme::BODY))
            }
        }));

    let body_content = match session.settings_tab {
        SettingsTab::General => render_general_tab(session, bump, cx),
        SettingsTab::Remote => render_remote_tab(session, bump, cx),
        SettingsTab::Routing => render_routing_tab(session, bump, cx),
        SettingsTab::Keyboard => render_keyboard_tab(bump),
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(header)
        .child(tab_strip)
        .child(
            div()
                .id("settings-scroll")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .p(px(20.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .max_w(px(680.0))
                        .gap(px(20.0))
                        .child(body_content),
                ),
        )
        .into_any_element()
}

fn render_general_tab(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let top_pct = (session.portrait_fraction * 100.0).round() as u32;
    let bottom_pct = 100u32.saturating_sub(top_pct);

    let env_id = &session.snapshot.environment_id;
    let env_entry = session.snapshot.environments.get(env_id);
    let env_name = if env_id == ENV_LOCAL {
        env_entry.map_or_else(|| "This machine".to_owned(), |e| e.name.clone())
    } else {
        env_entry.map_or_else(|| env_id.clone(), |e| e.name.clone())
    };
    let latency = match env_entry {
        Some(e) if e.stale_since.is_some() => "Offline".to_owned(),
        Some(e) => match e.latency_ms {
            Some(0) => "<1 ms".to_owned(),
            Some(ms) => format!("{ms} ms"),
            None if env_id == ENV_LOCAL => "Local".to_owned(),
            None => "Unknown".to_owned(),
        },
        None if env_id == ENV_LOCAL => "Local".to_owned(),
        None => "Offline".to_owned(),
    };
    let thread_title = session
        .active_mission()
        .map_or(session.active_mission_id.as_str(), |m| m.title.as_str())
        .to_owned();
    let thread_count = session.snapshot.missions.len();
    let agent_count = session.snapshot.agents.len();
    let open_popouts = session.window_registry.len();

    let workspace_prefs = div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(components::section_label("WORKSPACE"))
        .child(
            div()
                .flex()
                .flex_col()
                .rounded(px(10.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .overflow_hidden()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .px(px(14.0))
                        .py(px(11.0))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .min_w_0()
                                .child(components::title(
                                    theme::size::CHROME + bump,
                                    "Workspace layout",
                                ))
                                .child(components::metadata(
                                    theme::size::CHROME_SMALL + bump,
                                    format!(
                                        "Sidebar: {} · Portrait split: {top_pct}% / {bottom_pct}%",
                                        if session.sidebar_collapsed {
                                            "Collapsed"
                                        } else {
                                            "Expanded"
                                        }
                                    ),
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_none()
                                .gap(px(8.0))
                                .child(
                                    components::secondary_button(
                                        "settings-toggle-sidebar",
                                        if session.sidebar_collapsed {
                                            "Expand rail"
                                        } else {
                                            "Collapse rail"
                                        },
                                    )
                                    .h(px(26.0))
                                    .px(px(10.0))
                                    .on_click(cx.listener(
                                        |s, _: &ClickEvent, _, cx| {
                                            s.toggle_sidebar(cx);
                                        },
                                    )),
                                )
                                .child(
                                    div()
                                        .id("settings-reset-layout")
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(5.0))
                                        .h(px(26.0))
                                        .px(px(10.0))
                                        .rounded(px(7.0))
                                        .bg(theme::RAISED)
                                        .border_1()
                                        .border_color(theme::CARD_EDGE)
                                        .hover(|s| {
                                            s.border_color(theme::HOVER_EDGE).text_color(theme::INK)
                                        })
                                        .font_family(theme::FONT_SANS)
                                        .text_size(theme::type_px(theme::size::CHROME, bump))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme::BODY)
                                        .cursor_pointer()
                                        .child(components::icon("rotate-ccw", 12.0, theme::MUTED))
                                        .child("Reset layout")
                                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                            s.sidebar_collapsed = false;
                                            s.set_portrait_fraction(PORTRAIT_TOP_FRACTION, cx);
                                            s.push_info_toast(
                                                "Layout reset",
                                                Some("Sidebar and portrait split restored.".into()),
                                                cx,
                                            );
                                        })),
                                ),
                        ),
                ),
        );

    let appearance_section = div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(components::section_label("APPEARANCE"))
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap(px(10.0))
                .children(ThemeId::ALL.map(|id| theme_card(id, bump, cx))),
        );

    let accessibility_section = div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(components::section_label("MOTION & ACCESSIBILITY"))
        .child(
            div()
                .flex()
                .flex_col()
                .rounded(px(10.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .overflow_hidden()
                .child(info_row(
                    "Reduced motion",
                    "Calm surfaces · no decorative loops",
                    bump,
                ))
                .child(components::hairline_h())
                .child(info_row(
                    "Status indicators",
                    "Icon + label + color (never color alone)",
                    bump,
                ))
                .child(components::hairline_h())
                .child(info_row(
                    "Interface zoom",
                    format!(
                        "{} reset · {} in · {} out",
                        shortcuts::chord("0"),
                        shortcuts::chord("="),
                        shortcuts::chord("-")
                    ),
                    bump,
                )),
        );

    let mut status_card = div()
        .flex()
        .flex_col()
        .rounded(px(10.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden();

    if let Some((label, value)) = backend_info_row(session.dev_mode, &session.backend_label) {
        status_card = status_card
            .child(info_row(label, value, bump))
            .child(components::hairline_h());
    }

    status_card = status_card
        .child(info_row(
            "Environment",
            format!("{env_name} ({env_id}) · {latency}"),
            bump,
        ))
        .child(components::hairline_h())
        .child(info_row(
            "Active thread",
            format!("{thread_title} ({})", session.active_mission_id),
            bump,
        ))
        .child(components::hairline_h())
        .child(info_row(
            "Loaded state",
            format!(
                "{thread_count} threads · {agent_count} agents · {open_popouts} pop-out windows"
            ),
            bump,
        ))
        .child(components::hairline_h())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(10.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Manage provider pools, accounts, and linked machines.",
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_none()
                        .gap(px(8.0))
                        .child(
                            components::secondary_button(
                                "settings-open-routing",
                                "Routing & Accounts",
                            )
                            .h(px(26.0))
                            .px(px(10.0))
                            .on_click(cx.listener(
                                |s, _: &ClickEvent, _, cx| {
                                    s.set_settings_open(false, cx);
                                    s.open_management(
                                        Some(ManagementView::Routing(RoutingTab::Pools)),
                                        cx,
                                    );
                                },
                            )),
                        )
                        .child(
                            components::secondary_button("settings-open-envs", "Environments")
                                .h(px(26.0))
                                .px(px(10.0))
                                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                    s.set_settings_open(false, cx);
                                    s.open_management(
                                        Some(ManagementView::Environments(EnvTab::Machines)),
                                        cx,
                                    );
                                })),
                        ),
                ),
        );

    let connection_section = div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon("wifi", 13.0, theme::TERTIARY))
                .child(components::section_label("ACTIVE WORKSPACE")),
        )
        .child(status_card);

    let updates_section = render_updates_section(session, bump, cx);

    div()
        .flex()
        .flex_col()
        .gap(px(20.0))
        .child(appearance_section)
        .child(workspace_prefs)
        .child(accessibility_section)
        .child(connection_section)
        .child(updates_section)
}

fn toggle_chip(label: impl Into<SharedString>, active: bool) -> Div {
    components::pill_chip(label, active)
}

fn render_updates_section(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let status = session.update_status();
    let summary = update_banner_summary(status);
    let policy = status.and_then(|s| s.policy.as_ref());
    let policy_loaded = policy.is_some();
    let auto_check = policy.is_none_or(|p| p.auto_check);
    let auto_stage = policy.is_none_or(|p| p.auto_stage);
    let channel = policy
        .and_then(|p| p.channel)
        .and_then(|raw| v1::UpdateChannel::try_from(raw).ok())
        .unwrap_or(v1::UpdateChannel::Stable);
    let drain_grace = policy.map_or(DEFAULT_DRAIN_GRACE_SECS, |p| p.drain_grace_secs);
    let phase = session.update_phase().unwrap_or(v1::UpdatePhase::Idle);
    let available_version = status
        .and_then(|s| s.available.as_ref())
        .map(|c| c.version.clone())
        .filter(|v| !v.is_empty());
    let staged_version = status
        .and_then(|s| s.staged.as_ref())
        .map(|c| c.version.clone())
        .filter(|v| !v.is_empty());
    let active_staged_version = staged_version.clone().or_else(|| available_version.clone());

    let version_line = match status {
        Some(s) if !s.current_version.is_empty() => {
            let sha = if s.current_source_sha.is_empty() {
                String::new()
            } else {
                format!(
                    " ({})",
                    s.current_source_sha.chars().take(8).collect::<String>()
                )
            };
            format!("v{}{sha}", s.current_version)
        }
        _ => "Unknown".to_owned(),
    };

    let banner_color = if summary.is_error {
        theme::DANGER
    } else if summary.is_ready {
        theme::ACCENT
    } else {
        theme::RECONNECT
    };
    let banner_bg = if summary.is_error {
        theme::STATUS_RED
    } else if summary.is_ready {
        theme::STATUS_PURPLE
    } else {
        theme::STATUS_WARN
    };
    let mut banner = div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .p(px(10.0))
        .rounded(px(7.0))
        .bg(banner_bg)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon(
                    if summary.is_error {
                        "circle-x"
                    } else {
                        "arrow-up"
                    },
                    13.0,
                    banner_color,
                ))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        banner_color,
                        summary.badge.clone(),
                    )
                    .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(
            components::text(
                theme::size::CHROME + bump,
                theme::INK,
                summary.headline.clone(),
            )
            .font_weight(FontWeight::SEMIBOLD),
        )
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            summary.detail.clone(),
        ));
    if let Some(pct) = summary.progress_pct {
        banner = banner
            .child(components::progress_bar(pct / 100.0, theme::ACCENT))
            .child(components::metadata(
                theme::size::MONO_COUNTER + bump,
                format!("{pct:.0}%"),
            ));
    }
    if let Some(err) = status
        .and_then(|s| s.last_error.as_deref())
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        banner = banner
            .child(components::hairline_h())
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::DANGER,
                err.to_owned(),
            ));
    }

    let policy_disabled_reason = "Refresh update status before editing daemon update policy";
    let auto_check_chip = if policy_loaded {
        toggle_chip(
            if auto_check {
                "Auto-check: On"
            } else {
                "Auto-check: Off"
            },
            auto_check,
        )
        .id("settings-update-auto-check")
        .cursor_pointer()
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let current = s.update_status().and_then(|st| st.policy.clone());
            let next = build_updated_policy(
                current.as_ref(),
                UpdatePolicyPatch {
                    auto_check: Some(!auto_check),
                    ..Default::default()
                },
            );
            s.set_update_policy(next, cx);
        }))
    } else {
        toggle_chip("Auto-check: —", false)
            .id("settings-update-auto-check")
            .text_color(theme::DISABLED)
            .cursor_not_allowed()
            .tooltip(components::text_tooltip(policy_disabled_reason))
    };
    let auto_stage_chip = if policy_loaded {
        toggle_chip(
            if auto_stage {
                "Auto-stage: On"
            } else {
                "Auto-stage: Off"
            },
            auto_stage,
        )
        .id("settings-update-auto-stage")
        .cursor_pointer()
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let current = s.update_status().and_then(|st| st.policy.clone());
            let next = build_updated_policy(
                current.as_ref(),
                UpdatePolicyPatch {
                    auto_stage: Some(!auto_stage),
                    ..Default::default()
                },
            );
            s.set_update_policy(next, cx);
        }))
    } else {
        toggle_chip("Auto-stage: —", false)
            .id("settings-update-auto-stage")
            .text_color(theme::DISABLED)
            .cursor_not_allowed()
            .tooltip(components::text_tooltip(policy_disabled_reason))
    };

    let channel_chips = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .children(
            [v1::UpdateChannel::Stable, v1::UpdateChannel::Beta]
                .into_iter()
                .map(|ch| {
                    let active = policy_loaded && channel == ch;
                    let label = match ch {
                        v1::UpdateChannel::Stable => "Stable",
                        v1::UpdateChannel::Beta => "Beta",
                    };
                    let chip = toggle_chip(label, active).id(SharedString::from(format!(
                        "settings-update-channel-{label}"
                    )));
                    if policy_loaded {
                        chip.cursor_pointer().on_click(cx.listener(
                            move |s, _: &ClickEvent, _, cx| {
                                let current = s.update_status().and_then(|st| st.policy.clone());
                                let next = build_updated_policy(
                                    current.as_ref(),
                                    UpdatePolicyPatch {
                                        channel: Some(ch),
                                        ..Default::default()
                                    },
                                );
                                s.set_update_policy(next, cx);
                            },
                        ))
                    } else {
                        chip.text_color(theme::DISABLED)
                            .cursor_not_allowed()
                            .tooltip(components::text_tooltip(policy_disabled_reason))
                    }
                }),
        );

    let grace_chips = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .children(DRAIN_GRACE_PRESETS.into_iter().map(|secs| {
            let active = policy_loaded && drain_grace == secs;
            let label = format!("{secs}s");
            let chip = toggle_chip(label.clone(), active)
                .id(SharedString::from(format!("settings-update-grace-{secs}")));
            if policy_loaded {
                chip.cursor_pointer()
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        let current = s.update_status().and_then(|st| st.policy.clone());
                        let next = build_updated_policy(
                            current.as_ref(),
                            UpdatePolicyPatch {
                                drain_grace_secs: Some(secs),
                                ..Default::default()
                            },
                        );
                        s.set_update_policy(next, cx);
                    }))
            } else {
                chip.text_color(theme::DISABLED)
                    .cursor_not_allowed()
                    .tooltip(components::text_tooltip(policy_disabled_reason))
            }
        }));

    let check_btn = components::secondary_button("settings-update-check", "Check now")
        .h(px(26.0))
        .px(px(10.0))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.check_for_update(None, cx)));
    let refresh_btn = components::secondary_button("settings-update-refresh", "Refresh")
        .h(px(26.0))
        .px(px(10.0))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.refresh_update_status(cx)));

    let mut actions = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.0))
        .child(check_btn)
        .child(refresh_btn);
    if let Some(version) = available_version.clone() {
        actions = actions.child(
            components::secondary_button("settings-update-stage", format!("Stage v{version}"))
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.stage_update(&version, cx);
                })),
        );
    }
    if phase == v1::UpdatePhase::Staged
        && let Some(version) = active_staged_version.clone()
    {
        let desktop_version = version.clone();
        let daemon_version = version.clone();
        let hibernate_version = version.clone();
        actions = actions
            .child(
                components::primary_button(
                    "settings-update-apply-desktop",
                    "Apply & Restart (Desktop)",
                )
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.apply_update(
                        &desktop_version,
                        Some(v1::UpdateApplyTarget::DesktopOnly),
                        None,
                        None,
                        cx,
                    );
                })),
            )
            .child(
                components::secondary_button(
                    "settings-update-apply-daemon",
                    "Apply & Restart (Daemon · Wait turns)",
                )
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.apply_update(
                        &daemon_version,
                        Some(v1::UpdateApplyTarget::Daemon),
                        Some(v1::UpdateDrainMode::WaitActiveTurns),
                        Some(drain_grace),
                        cx,
                    );
                })),
            )
            .child(
                components::secondary_button(
                    "settings-update-apply-hibernate",
                    "Hibernate & Apply",
                )
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.apply_update(
                        &hibernate_version,
                        Some(v1::UpdateApplyTarget::Daemon),
                        Some(v1::UpdateDrainMode::HibernateNow),
                        Some(drain_grace),
                        cx,
                    );
                })),
            );
    }
    if matches!(
        phase,
        v1::UpdatePhase::Available
            | v1::UpdatePhase::Staging
            | v1::UpdatePhase::Staged
            | v1::UpdatePhase::Draining
            | v1::UpdatePhase::Applying
    ) {
        actions = actions.child(
            components::danger_button("settings-update-cancel", "Cancel")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.cancel_update(active_staged_version.clone(), cx);
                })),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon("arrow-up", 13.0, theme::TERTIARY))
                .child(components::section_label("UPDATES")),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .rounded(px(10.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .overflow_hidden()
                .child(info_row("Current version", version_line, bump))
                .child(components::hairline_h())
                .child(div().p(px(12.0)).child(banner))
                .child(components::hairline_h())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .px(px(14.0))
                        .py(px(11.0))
                        .child(components::section_label("POLICY & CHANNEL"))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .flex_wrap()
                                .gap(px(6.0))
                                .child(auto_check_chip)
                                .child(auto_stage_chip),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(components::metadata(
                                    theme::size::CHROME_SMALL + bump,
                                    "Channel",
                                ))
                                .child(channel_chips),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(components::metadata(
                                    theme::size::CHROME_SMALL + bump,
                                    "Drain grace",
                                ))
                                .child(grace_chips),
                        ),
                )
                .child(components::hairline_h())
                .child(div().p(px(12.0)).child(actions)),
        )
}

fn render_remote_tab(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let coord = &session.coordination_account;
    let enabled = coord.enabled;
    let signed_in = coord.signed_in;
    let url_input = coord_url_input(session, cx);

    let e2e_badge = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_none()
        .gap(px(5.0))
        .h(px(22.0))
        .px(px(8.0))
        .rounded_full()
        .bg(theme::STATUS_POSITIVE)
        .child(components::icon("shield-check", 12.0, Token(0x72E0B0)))
        .child(components::text(
            theme::size::TRAY_LABEL + bump,
            Token(0x72E0B0),
            "End-to-end encrypted payloads",
        ));

    let toggle_btn = div()
        .id("settings-coord-toggle")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .h(px(26.0))
        .px(px(10.0))
        .rounded_full()
        .cursor_pointer()
        .bg(if enabled { theme::TINT } else { theme::RAISED })
        .border_1()
        .border_color(if enabled {
            theme::PRIMARY
        } else {
            theme::CARD_EDGE
        })
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .child(div().size(px(7.0)).rounded_full().bg(if enabled {
            Token(0x72E0B0)
        } else {
            theme::DISABLED
        }))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            if enabled { theme::INK } else { theme::MUTED },
            if enabled {
                "Enabled"
            } else {
                "Off (Local-first)"
            },
        ))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            let next = !s.coordination_account.enabled;
            s.coordination_account.enabled = next;
            if !next {
                s.coordination_account.signed_in = false;
                s.coordination_account.sync_error = None;
            }
            s.push_info_toast(
                if next {
                    "Coordination Server enabled"
                } else {
                    "Coordination Server disabled"
                },
                Some(
                    if next {
                        "Sign in or point to your self-hosted server URL."
                    } else {
                        "Returned to local-first mode."
                    }
                    .into(),
                ),
                cx,
            );
        }));

    let auth_action: AnyElement = if !enabled {
        components::disabled_cta(
            "settings-coord-signin-disabled",
            "Sign in",
            "Enable Akort Coordination Server to sign in.",
        )
        .into_any_element()
    } else if signed_in {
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
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                let (title, detail) = coord_signin_notice(&s.coordination_account);
                s.push_info_toast(title, Some(detail.into()), cx);
            }))
            .into_any_element()
    };

    let sync_status_text = if !enabled {
        "Off · Local-first (no cloud sync)".to_owned()
    } else if coord.sync_error.is_some() {
        "Sync attention required".to_owned()
    } else if signed_in {
        let who = coord
            .user_email
            .as_deref()
            .unwrap_or("Authenticated account");
        format!("Synced as {who}")
    } else {
        "Enabled · Not signed in".to_owned()
    };

    let mut coord_card = div()
        .flex()
        .flex_col()
        .rounded(px(10.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .min_w_0()
                        .child(components::title(
                            theme::size::CHROME + bump,
                            "Akort Coordination Server",
                        ))
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            "Optional actix-web + Vite/React server for automatic device discovery and encrypted sync.",
                        )),
                )
                .child(toggle_btn),
        )
        .child(components::hairline_h())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .px(px(14.0))
                .py(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(components::section_label("SELF-HOSTED SERVER URL"))
                        .child(e2e_badge),
                )
                .child(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(7.0))
                        .bg(theme::RAISED)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .child(url_input),
                ),
        )
        .child(components::hairline_h())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(11.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .min_w_0()
                        .child(components::title(
                            theme::size::CHROME + bump,
                            "Account & sync status",
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            if signed_in && coord.sync_error.is_none() {
                                Token(0x72E0B0)
                            } else {
                                theme::MUTED
                            },
                            sync_status_text,
                        )),
                )
                .child(auth_action),
        );

    if let Some(err) = coord.sync_error.clone() {
        coord_card = coord_card.child(components::hairline_h()).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(10.0))
                .bg(theme::STATUS_RED)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(components::icon("circle-x", 13.0, theme::DANGER))
                        .child(
                            components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, err)
                                .truncate(),
                        ),
                )
                .child(
                    components::secondary_button("settings-coord-retry", "Retry")
                        .h(px(24.0))
                        .px(px(10.0))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            let (title, detail) = coord_signin_notice(&s.coordination_account);
                            s.push_info_toast(title, Some(detail.into()), cx);
                        })),
                ),
        );
    }

    let remote_modes_card = div()
        .flex()
        .flex_col()
        .rounded(px(10.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(components::title(
                                    theme::size::CHROME + bump,
                                    "Tailscale + Pairing Code",
                                ))
                                .child(
                                    div()
                                        .px(px(7.0))
                                        .py(px(2.0))
                                        .rounded_full()
                                        .bg(theme::STATUS_POSITIVE)
                                        .child(components::text(
                                            theme::size::TRAY_LABEL + bump,
                                            Token(0x72E0B0),
                                            "Recommended · Zero-Account Default",
                                        )),
                                ),
                        )
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            "Direct peer-to-peer pairing over your tailnet with one-time code and verified Ed25519 key.",
                        )),
                )
                .child(
                    components::secondary_button("settings-goto-tailscale", "Environments → Connect")
                        .h(px(26.0))
                        .px(px(10.0))
                        .flex_none()
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.remote_connect_mode = RemoteConnectMode::TailscalePairing;
                            s.set_settings_open(false, cx);
                            s.open_management(
                                Some(ManagementView::Environments(EnvTab::Connect)),
                                cx,
                            );
                        })),
                ),
        )
        .child(components::hairline_h())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(components::title(
                                    theme::size::CHROME + bump,
                                    "Direct Public IP",
                                ))
                                .child(
                                    div()
                                        .px(px(7.0))
                                        .py(px(2.0))
                                        .rounded_full()
                                        .bg(theme::STATUS_WARN)
                                        .child(components::text(
                                            theme::size::TRAY_LABEL + bump,
                                            theme::RECONNECT,
                                            "Advanced · Not recommended for security",
                                        )),
                                ),
                        )
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            "Collapsed behind TLS certificate and firewall IP allowlist confirmation in Environments.",
                        )),
                )
                .child(
                    components::secondary_button("settings-goto-direct", "Environments → Connect")
                        .h(px(26.0))
                        .px(px(10.0))
                        .flex_none()
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.remote_connect_mode = RemoteConnectMode::DirectPublicIp;
                            s.set_settings_open(false, cx);
                            s.open_management(
                                Some(ManagementView::Environments(EnvTab::Connect)),
                                cx,
                            );
                        })),
                ),
        );

    let forge_card = render_forge_credentials_card(session, bump, cx);
    let bridge_card = render_browser_bridge_card(session, bump, cx);

    div()
        .flex()
        .flex_col()
        .gap(px(20.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(components::section_label("COORDINATION SERVER"))
                .child(coord_card),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(components::section_label("REMOTE CONNECTION MODES"))
                .child(remote_modes_card),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(components::section_label("GITHUB FORGE CREDENTIALS"))
                .child(forge_card),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(components::section_label(
                    "BROWSER EXTENSION & NATIVE BRIDGE",
                ))
                .child(bridge_card),
        )
}

fn render_browser_bridge_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let ui = cx.default_global::<SettingsUiState>().clone();
    let profile_input = bridge_profile_input(cx);
    let bound_tabs = session.snapshot.tab_bindings.len();
    let is_minting = matches!(ui.bridge_state, BridgeTokenUiState::Minting { .. });
    let has_minted = matches!(ui.bridge_state, BridgeTokenUiState::Minted(_));

    let ttl_chips = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.0))
        .children(BRIDGE_TTL_PRESETS.into_iter().map(|(ttl, label)| {
            let active = ui.bridge_ttl_secs == ttl;
            toggle_chip(label, active)
                .id(SharedString::from(format!("settings-bridge-ttl-{label}")))
                .cursor_pointer()
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.default_global::<SettingsUiState>().bridge_ttl_secs = ttl;
                    cx.notify();
                }))
        }));

    let mint_button: AnyElement = if is_minting {
        components::disabled_cta(
            "settings-bridge-mint",
            "Minting…",
            "Waiting for daemon to mint bridge token",
        )
        .into_any_element()
    } else {
        let label = if has_minted {
            "Rotate Bridge Token"
        } else {
            "Mint Bridge Token"
        };
        components::primary_button("settings-bridge-mint", label)
            .h(px(26.0))
            .px(px(10.0))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                let (profile, ttl) = {
                    let ui = cx.default_global::<SettingsUiState>();
                    (ui.bridge_profile_draft.clone(), ui.bridge_ttl_secs)
                };
                trigger_mint_bridge_token(s, &profile, ttl, cx);
            }))
            .into_any_element()
    };

    let mut actions = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.0))
        .child(mint_button);

    if let BridgeTokenUiState::Minted(ref display) = ui.bridge_state {
        let revoke_id = display.token_id.clone();
        actions = actions.child(
            components::secondary_button("settings-bridge-revoke", "Revoke token")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    trigger_revoke_bridge_token(s, &revoke_id, cx);
                })),
        );
    }

    let badge_text = match &ui.bridge_state {
        BridgeTokenUiState::Idle => "Not minted",
        BridgeTokenUiState::Minting { .. } => "Minting…",
        BridgeTokenUiState::Minted(_) => "Token active",
        BridgeTokenUiState::Revoked { .. } => "Revoked",
        BridgeTokenUiState::Error(_) => "Error",
    };

    let mut card = div()
        .flex()
        .flex_col()
        .rounded(px(10.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .min_w(px(0.0))
                        .child(components::title(
                            theme::size::CHROME + bump,
                            "Browser extension pairing",
                        ))
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            "Mint or rotate a host-stored native bridge token for browser tab pairing. Secret bearer tokens never enter desktop UI.",
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_none()
                        .gap(px(5.0))
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded_full()
                        .bg(theme::RAISED)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .child(components::text(
                            theme::size::TRAY_LABEL + bump,
                            theme::MUTED,
                            badge_text,
                        )),
                ),
        )
        .child(components::hairline_h())
        .child(info_row(
            "Bound browser tabs",
            format!("{bound_tabs} active"),
            bump,
        ))
        .child(components::hairline_h())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .px(px(14.0))
                .py(px(11.0))
                .child(components::section_label("BROWSER PROFILE ID"))
                .child(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(7.0))
                        .bg(theme::RAISED)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .child(profile_input),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            "Token TTL",
                        ))
                        .child(ttl_chips),
                )
                .child(actions),
        );

    match &ui.bridge_state {
        BridgeTokenUiState::Idle => {}
        BridgeTokenUiState::Minting { profile_id, .. } => {
            card = card.child(components::hairline_h()).child(
                div()
                    .px(px(14.0))
                    .py(px(9.0))
                    .bg(theme::STATUS_WARN)
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::RECONNECT,
                        format!("Minting bridge token for {profile_id}…"),
                    )),
            );
        }
        BridgeTokenUiState::Minted(display) => {
            card = card
                .child(components::hairline_h())
                .child(info_row("Token ID", display.token_id.clone(), bump))
                .child(components::hairline_h())
                .child(info_row("Token path", display.token_path.clone(), bump))
                .child(components::hairline_h())
                .child(info_row("Expires", display.expires_at_label.clone(), bump))
                .child(components::hairline_h())
                .child(info_row("Profile", display.profile_id.clone(), bump))
                .child(components::hairline_h())
                .child(div().px(px(14.0)).py(px(9.0)).child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "The bearer token is stored only in the host file above (0600) and is never displayed here.",
                )));
        }
        BridgeTokenUiState::Revoked { token_id } => {
            card =
                card.child(components::hairline_h())
                    .child(div().px(px(14.0)).py(px(9.0)).child(components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        format!("Revoked bridge token {token_id}. Mint a new token to re-pair."),
                    )));
        }
        BridgeTokenUiState::Error(err) => {
            card = card.child(components::hairline_h()).child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .py(px(9.0))
                    .bg(theme::STATUS_RED)
                    .child(components::icon("circle-x", 13.0, theme::DANGER))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::DANGER,
                        err.clone(),
                    )),
            );
        }
    }

    card
}

fn render_forge_credentials_card(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let ui = cx.default_global::<SettingsUiState>().clone();
    let github_pr_count = session
        .snapshot
        .prs
        .values()
        .filter(|pr| pr.forge_key == "github")
        .count();
    let ref_input = forge_ref_input(cx);

    let mut card = div()
        .flex()
        .flex_col()
        .rounded(px(10.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .min_w(px(0.0))
                        .child(components::title(
                            theme::size::CHROME + bump,
                            "GitHub PR sync credential",
                        ))
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            "Daemon PR sync reads credentials from the connected akortd host's encrypted vault. Desktop clients cannot inspect or mutate host vault tokens remotely yet.",
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_none()
                        .gap(px(5.0))
                        .h(px(22.0))
                        .px(px(8.0))
                        .rounded_full()
                        .bg(theme::RAISED)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .child(components::icon("shield-check", 11.0, theme::MUTED))
                        .child(components::text(
                            theme::size::TRAY_LABEL + bump,
                            theme::MUTED,
                            FORGE_VAULT_MANAGED_BADGE,
                        )),
                ),
        )
        .child(components::hairline_h())
        .child(info_row(
            "Linked GitHub PRs",
            format!("{github_pr_count} tracked"),
            bump,
        ))
        .child(components::hairline_h())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .px(px(14.0))
                .py(px(11.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Provisioning command helper: enter env:NAME or file:/absolute/path (never a raw token), then copy the command to run on your akortd host.",
                ))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Run on your akortd host — desktop does not store or send tokens.",
                ))
                .child(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(7.0))
                        .bg(theme::RAISED)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .child(ref_input),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            components::primary_button("settings-forge-generate", "Generate command")
                                .h(px(26.0))
                                .px(px(10.0))
                                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                    let raw = cx.default_global::<SettingsUiState>().forge_ref_draft.clone();
                                    match forge_ref_cli_command(&raw) {
                                        Ok(command) => {
                                            let ui = cx.default_global::<SettingsUiState>();
                                            ui.forge_error = None;
                                            ui.forge_command = Some(command);
                                            cx.notify();
                                        }
                                        Err(error) => {
                                            let ui = cx.default_global::<SettingsUiState>();
                                            ui.forge_command = None;
                                            ui.forge_error = Some(error);
                                            cx.notify();
                                        }
                                    }
                                })),
                        )
                        .child(
                            components::secondary_button("settings-forge-clear", "Clear")
                                .h(px(26.0))
                                .px(px(10.0))
                                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                    {
                                        let ui = cx.default_global::<SettingsUiState>();
                                        ui.forge_error = None;
                                        ui.forge_command = None;
                                        ui.forge_ref_draft.clear();
                                    }
                                    let input = input_for(
                                        SETTINGS_FORGE_REF_KEY,
                                        TextInputConfig::single_line("env:GH_TOKEN or file:/abs/path"),
                                        cx,
                                    );
                                    input.update(cx, |field, cx| field.sync_external("", cx));
                                    cx.notify();
                                })),
                        ),
                ),
        );
    if let Some(command) = ui.forge_command.clone() {
        let copy_command = command.clone();
        card = card.child(components::hairline_h()).child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .px(px(14.0))
                .py(px(10.0))
                .child(components::section_label("RUN ON YOUR akortd HOST"))
                .child(
                    div()
                        .w_full()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(7.0))
                        .bg(theme::BG)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .child(components::mono(
                            theme::size::MONO_LOG + bump,
                            theme::INK,
                            command,
                        )),
                )
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Run on your akortd host — desktop does not store or send tokens.",
                ))
                .child(
                    components::secondary_button("settings-forge-copy", "Copy command")
                        .h(px(26.0))
                        .px(px(10.0))
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy_command.clone()));
                            s.push_info_toast("Copied daemon provisioning command", None, cx);
                        })),
                ),
        );
    }
    if let Some(error) = ui.forge_error.clone() {
        card = card.child(components::hairline_h()).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .px(px(14.0))
                .py(px(9.0))
                .bg(theme::STATUS_RED)
                .child(components::icon("circle-x", 13.0, theme::DANGER))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::DANGER,
                    error,
                )),
        );
    }
    card
}

fn render_routing_tab(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let default_route = active_default_route_summary(session);
    let account_count = session.snapshot.accounts.len();

    let route_card = div()
        .flex()
        .flex_col()
        .rounded(px(10.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .child(info_row("Active default route", default_route, bump))
        .child(components::hairline_h())
        .child(info_row(
            "Connected accounts",
            format!("{account_count} configured"),
            bump,
        ))
        .child(components::hairline_h())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .px(px(14.0))
                .py(px(10.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Configure provider pools, fallback rules, and per-role routing.",
                ))
                .child(
                    components::primary_button("settings-routing-manage", "Routing & Accounts")
                        .h(px(26.0))
                        .px(px(10.0))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.set_settings_open(false, cx);
                            s.open_management(Some(ManagementView::Routing(RoutingTab::Pools)), cx);
                        })),
                ),
        );

    let handoff_card = div()
        .flex()
        .flex_col()
        .rounded(px(10.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .child(info_row("Cross-provider handoff", "Smart summary", bump))
        .child(components::hairline_h())
        .child(info_row("Same-provider handoff", "Full context", bump))
        .child(components::hairline_h())
        .child(info_row("Default apply timing", "After this turn", bump));

    let model_policies = render_model_approval_policies_section(session, bump, cx);

    div()
        .flex()
        .flex_col()
        .gap(px(20.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(components::section_label("DEFAULT ROUTE"))
                .child(route_card),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(components::section_label("CONTEXT HANDOFF DEFAULTS"))
                .child(handoff_card),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(components::section_label("MODEL APPROVAL POLICIES"))
                .child(model_policies),
        )
}

fn quota_badge_label(pct: Option<u32>) -> String {
    match pct {
        Some(pct) => format!("Quota floor {pct}%"),
        None => "No quota floor".to_owned(),
    }
}

fn render_model_approval_policies_section(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let ui = cx.default_global::<SettingsUiState>().clone();
    let policies = session.model_approval_policies();

    let mut list = div().flex().flex_col().gap(px(6.0));
    if policies.is_empty() {
        list = list.child(
            div()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::hairline_rgba())
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "No model approval policies cached yet. Save or refresh a policy to load it.",
                )),
        );
    } else {
        for policy in policies {
            let role_key = policy.role_key.clone();
            let model_key = policy.model_key.clone();
            let revision = policy.policy_revision.max(1);
            let quota = policy.min_remaining_quota_pct;
            let require_now = policy.require_owner_approval;
            let toggle_id = role_key.clone();
            let toggle_model = model_key.clone();
            let toggle_pct = quota;
            let toggle_btn = components::secondary_button(
                SharedString::from(format!("model-policy-toggle-{role_key}-{model_key}")),
                if require_now {
                    "Require approval: On"
                } else {
                    "Require approval: Off"
                },
            )
            .h(px(24.0))
            .px(px(8.0))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.set_model_approval_policy(
                    v1::ModelApprovalPolicy {
                        role_key: toggle_id.clone(),
                        model_key: toggle_model.clone(),
                        require_owner_approval: !require_now,
                        min_remaining_quota_pct: toggle_pct,
                        policy_revision: revision,
                    },
                    cx,
                );
            }));
            let reset_role = role_key.clone();
            let reset_model = model_key.clone();
            let reset_btn = components::secondary_button(
                SharedString::from(format!("model-policy-reset-{role_key}-{model_key}")),
                "Reset strict",
            )
            .h(px(24.0))
            .px(px(8.0))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.set_model_approval_policy(
                    strict_default_model_policy(&reset_role, &reset_model, revision),
                    cx,
                );
            }));
            let edit_role = role_key.clone();
            let edit_model = model_key.clone();
            let edit_btn = components::secondary_button(
                SharedString::from(format!("model-policy-edit-{role_key}-{model_key}")),
                "Edit",
            )
            .h(px(24.0))
            .px(px(8.0))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                let ui = cx.default_global::<SettingsUiState>();
                ui.model_role_draft = edit_role.clone();
                ui.model_model_draft = edit_model.clone();
                ui.model_require_approval = require_now;
                ui.model_min_quota_pct = quota;
                ui.model_policy_error = None;
                ui.model_policy_notice = None;
                let role_input = input_for(
                    SETTINGS_MODEL_ROLE_KEY,
                    TextInputConfig::single_line("Role key (e.g. builder)"),
                    cx,
                );
                role_input.update(cx, |field, cx| {
                    field.sync_external(&edit_role, cx);
                });
                let model_input = input_for(
                    SETTINGS_MODEL_MODEL_KEY,
                    TextInputConfig::single_line("Model key (e.g. gpt-6.3-astra)"),
                    cx,
                );
                model_input.update(cx, |field, cx| {
                    field.sync_external(&edit_model, cx);
                });
                cx.notify();
            }));
            let quota_bg = if quota.is_some() {
                theme::STATUS_WARN
            } else {
                theme::RAISED
            };
            let quota_fg = if quota.is_some() {
                theme::RECONNECT
            } else {
                theme::MUTED
            };
            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .p(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::hairline_rgba())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .min_w(px(0.0))
                            .child(components::mono(
                                theme::size::MONO_LOG + bump,
                                theme::INK,
                                format!("{role_key} · {model_key}"),
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .px(px(6.0))
                                            .py(px(2.0))
                                            .rounded_full()
                                            .bg(quota_bg)
                                            .child(components::text(
                                                theme::size::TRAY_LABEL + bump,
                                                quota_fg,
                                                quota_badge_label(quota),
                                            )),
                                    )
                                    .child(components::metadata(
                                        theme::size::CHROME_SMALL + bump,
                                        format!("rev {}", policy.policy_revision),
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(edit_btn)
                            .child(reset_btn)
                            .child(toggle_btn),
                    ),
            );
        }
    }

    let role_input = model_role_input(cx);
    let model_input = model_key_input(cx);
    let require_toggle = components::secondary_button(
        "model-policy-require-toggle",
        if ui.model_require_approval {
            "Require owner approval: On"
        } else {
            "Require owner approval: Off"
        },
    )
    .h(px(26.0))
    .px(px(10.0))
    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
        let ui = cx.default_global::<SettingsUiState>();
        ui.model_require_approval = !ui.model_require_approval;
        cx.notify();
    }));
    let quota_chips = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.0))
        .children(QUOTA_PRESETS.into_iter().map(|pct| {
            let wanted = (pct != 0).then_some(pct);
            let active = ui.model_min_quota_pct == wanted;
            let label = if pct == 0 {
                "Off".to_owned()
            } else {
                format!("{pct}%")
            };
            toggle_chip(label, active)
                .id(SharedString::from(format!("model-policy-quota-{pct}")))
                .cursor_pointer()
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<SettingsUiState>();
                    ui.model_min_quota_pct = wanted;
                    cx.notify();
                }))
        }));
    let save_btn = components::primary_button("model-policy-save", "Save policy")
        .h(px(28.0))
        .px(px(12.0))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<SettingsUiState>().clone();
            let role = ui.model_role_draft.trim().to_owned();
            let model = ui.model_model_draft.trim().to_owned();
            let loaded = s
                .model_approval_policy(&role, &model)
                .map(|p| p.policy_revision)
                .unwrap_or(0);
            let draft = ModelPolicyDraft {
                role_key: role.clone(),
                model_key: model.clone(),
                require_owner_approval: ui.model_require_approval,
                min_remaining_quota_pct: ui.model_min_quota_pct,
                policy_revision: loaded.max(1),
            };
            match build_model_approval_policy(&draft) {
                Ok(policy) => {
                    let pending = format!(
                        "Saving policy for {} · {} — awaiting daemon confirmation",
                        policy.role_key, policy.model_key
                    );
                    let done = format!(
                        "Saved policy for {} · {}",
                        policy.role_key, policy.model_key
                    );
                    dispatch_model_policy_update(s, policy, pending, done, cx);
                }
                Err(error) => {
                    let ui = cx.default_global::<SettingsUiState>();
                    ui.model_policy_notice = None;
                    ui.model_policy_error = Some(error);
                    cx.notify();
                }
            }
        }));
    let reset_btn = components::secondary_button("model-policy-reset-form", "Reset to strict")
        .h(px(28.0))
        .px(px(12.0))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            let _ = reset_model_policy_editor_to_strict(s, cx);
        }));
    let refresh_btn = components::secondary_button("model-policy-refresh", "Refresh")
        .h(px(28.0))
        .px(px(12.0))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
            let role = cx
                .default_global::<SettingsUiState>()
                .model_role_draft
                .trim()
                .to_owned();
            let model = cx
                .default_global::<SettingsUiState>()
                .model_model_draft
                .trim()
                .to_owned();
            if role.is_empty() || model.is_empty() {
                let ui = cx.default_global::<SettingsUiState>();
                ui.model_policy_notice = None;
                ui.model_policy_error = Some("Role key and model key are required".to_owned());
                cx.notify();
            } else {
                let ui = cx.default_global::<SettingsUiState>();
                ui.model_policy_error = None;
                ui.model_policy_notice = None;
                cx.notify();
                s.refresh_model_approval_policy(&role, &model, cx);
            }
        }));

    let mut editor = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .rounded(px(10.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .p(px(12.0))
        .child(components::title(
            theme::size::CHROME + bump,
            "Edit model approval policy",
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(8.0))
                .child(
                    div()
                        .flex_1()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(7.0))
                        .bg(theme::RAISED)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .child(role_input),
                )
                .child(
                    div()
                        .flex_1()
                        .px(px(10.0))
                        .py(px(7.0))
                        .rounded(px(7.0))
                        .bg(theme::RAISED)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .child(model_input),
                ),
        )
        .child(require_toggle)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Min remaining quota %",
                ))
                .child(quota_chips),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(save_btn)
                .child(reset_btn)
                .child(refresh_btn),
        );
    if let Some(error) = ui.model_policy_error.clone() {
        editor = editor.child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::DANGER,
            error,
        ));
    }
    if let Some(notice) = ui.model_policy_notice.clone() {
        editor = editor.child(components::text(
            theme::size::CHROME_SMALL + bump,
            Token(0x72E0B0),
            notice,
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(list)
        .child(editor)
}

fn render_keyboard_tab(bump: f32) -> Div {
    let build_card = |rows: Vec<(&'static str, Vec<SharedString>)>| {
        let mut card = div()
            .flex()
            .flex_col()
            .rounded(px(10.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .overflow_hidden();
        for (idx, (label, keys)) in rows.into_iter().enumerate() {
            if idx > 0 {
                card = card.child(components::hairline_h());
            }
            card = card.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(9.0))
                    .child(components::text(
                        theme::size::CHROME + bump,
                        theme::BODY,
                        label,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .flex_none()
                            .gap(px(6.0))
                            .children(keys.into_iter().map(components::keycap)),
                    ),
            );
        }
        card
    };

    div()
        .flex()
        .flex_col()
        .gap(px(20.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(components::section_label("COMPOSER"))
                .child(build_card(composer_shortcut_rows())),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .child(components::section_label("WORKSPACE & NAVIGATION"))
                .child(build_card(navigation_shortcut_rows())),
        )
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

fn info_row(label: &'static str, value: impl Into<SharedString>, bump: f32) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .px(px(14.0))
        .py(px(9.0))
        .child(components::text(
            theme::size::CHROME + bump,
            theme::MUTED,
            label,
        ))
        .child(
            components::mono(theme::size::MONO_COUNTER + bump, theme::BODY, value)
                .min_w_0()
                .truncate(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_tabs_match_four_calm_sections() {
        let tabs: Vec<(SettingsTab, &str)> = settings_tabs()
            .into_iter()
            .map(|(tab, label, _)| (tab, label))
            .collect();
        assert_eq!(
            tabs,
            vec![
                (SettingsTab::General, "General"),
                (SettingsTab::Remote, "Remote & Account"),
                (SettingsTab::Routing, "Routing & Models"),
                (SettingsTab::Keyboard, "Keyboard"),
            ]
        );
    }

    #[test]
    fn composer_shortcuts_lock_enter_shift_enter_and_mod_enter() {
        let rows = composer_shortcut_rows();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0, "Send / Queue");
        assert_eq!(rows[0].1, vec![SharedString::from("↵")]);
        assert_eq!(rows[1].0, "Newline");
        assert_eq!(rows[1].1, vec![SharedString::from("⇧↵")]);
        assert_eq!(rows[2].0, "Steer now");
        assert_eq!(rows[2].1, vec![shortcuts::chord("↵")]);
        assert_ne!(rows[2].1[0].as_ref(), "⇧↵");
    }

    #[test]
    fn navigation_shortcuts_include_locked_chords() {
        let rows = navigation_shortcut_rows();
        let map: std::collections::HashMap<&str, Vec<String>> = rows
            .into_iter()
            .map(|(label, keys)| (label, keys.into_iter().map(|k| k.to_string()).collect()))
            .collect();
        assert_eq!(map["New thread"], vec![shortcuts::chord("N").to_string()]);
        assert_eq!(
            map["Switch model / Context handoff"],
            vec![shortcuts::chord("M").to_string()]
        );
        assert_eq!(map["Settings"], vec![shortcuts::chord(",").to_string()]);
        assert_eq!(
            map["Command palette"],
            vec![shortcuts::chord("K").to_string()]
        );
    }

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
