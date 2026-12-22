//! Settings: state, validation and RPCs behind General, Account & remote, approvals and Keyboard.

mod approvals;
mod bridge;
mod forge;
mod general;
mod keyboard;
pub(in crate::views) mod nav;
mod remote;
mod updates;
pub(in crate::views) mod widgets;

use std::collections::HashSet;
use std::sync::OnceLock;

use akort_client::shadow::atlas::ENV_LOCAL;
use chrono::DateTime;
use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, Div, Entity, EntityId, Global,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px,
};
use parking_lot::Mutex;

use crate::components;
use crate::layout::{LayoutRects, PORTRAIT_TOP_FRACTION};
use crate::session::{
    CoordinationAccountState, DesktopSession, EnvTab, ManagementView, ReceiptOutcome,
    RemoteConnectMode, RoutingTab, SettingsTab, classify_receipt, resolve_agent_route_view,
};
use crate::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use crate::theme;
use crate::v1;
use crate::views::{routing, shortcuts};

const SETTINGS_COORD_URL_KEY: &str = "settings-coord-url";
const SETTINGS_FORGE_REF_KEY: &str = "settings-forge-ref";
const SETTINGS_BRIDGE_PROFILE_KEY: &str = "settings-bridge-profile";
const SETTINGS_MODEL_ROLE_KEY: &str = "settings-model-role-key";
const SETTINGS_MODEL_MODEL_KEY: &str = "settings-model-model-key";

const PAGE_W: f32 = 960.0;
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
    open_details: HashSet<&'static str>,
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
            open_details: HashSet::new(),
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
        ("Toggle side panel", vec![shortcuts::chord("J")]),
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
    let tab = session.settings_tab;
    let content = match tab {
        SettingsTab::General => general::render_general_tab(session, bump, cx),
        SettingsTab::Remote => remote::render_remote_tab(session, bump, cx),
        SettingsTab::Routing => approvals::render_approvals_tab(session, bump, cx),
        SettingsTab::Keyboard => keyboard::render_keyboard_tab(bump),
    };
    let mut page = widgets::col().size_full();
    if tab == SettingsTab::Routing {
        page = page.child(routing::render_sub_tabs(None, cx));
    }
    page = page.child(widgets::page_scroll("settings-scroll", PAGE_W, content));
    nav::settings_frame(nav::SettingsSection::for_tab(tab), layout, page, cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_nav_lists_every_section_and_maps_each_tab() {
        use nav::SettingsSection as Section;
        assert_eq!(
            Section::ALL.map(|(section, label, _)| (section, label)),
            [
                (Section::General, "General"),
                (Section::Remote, "Account & remote"),
                (Section::Routing, "Routing & accounts"),
                (Section::Environments, "Environments"),
                (Section::Keyboard, "Keyboard"),
            ]
        );
        assert_eq!(Section::for_tab(SettingsTab::General), Section::General);
        assert_eq!(Section::for_tab(SettingsTab::Remote), Section::Remote);
        assert_eq!(Section::for_tab(SettingsTab::Routing), Section::Routing);
        assert_eq!(Section::for_tab(SettingsTab::Keyboard), Section::Keyboard);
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
