//! Routing & accounts: pools, 9-column capability matrix, registry, roles/fallback, usage and MCP.

mod account_setup;
mod add_source;
mod frame;
mod matrix;
mod mcp;
mod pins;
mod pool_account;
mod pools;
mod providers;
mod registry;
mod role_chain;
mod roles;
#[cfg(test)]
mod safety_tests;
mod sources;
mod usage;
mod usage_detail;

pub use frame::render_routing;
pub(in crate::views) use frame::render_sub_tabs;

use std::collections::{HashMap, HashSet};
use std::path::Component;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use akort_client::shadow::atlas::{
    ACCOUNT_NORTH, AGENT_EVENTS, AGENT_MAP_VIEW, ENV_LOCAL, HARNESS_CLAUDE, HARNESS_CODEX,
    HARNESS_LOCAL_V1,
};
use akort_client::{Command, DelegationEfficiency, ScenarioInput, StoreSnapshot};
use chrono::DateTime;
use gpui::{
    AnyElement, AppContext as _, ClickEvent, Context, CursorStyle, Div, EmptyView, Entity,
    EntityId, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px, relative,
};
use parking_lot::Mutex;

use crate::components;
use crate::layout::LayoutRects;
use crate::session::{
    DesktopSession, ManagementView, PanelTab, ReceiptOutcome, RoutingTab, SettingsTab,
    classify_receipt,
};
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme::{self, Token};
use crate::v1;
use crate::views::settings::widgets::{
    LIST_W, card_header, col, divided, list_column, list_label, list_row, notice, page_scroll, row,
    rows_card, setting_row, title_block,
};

// Matches `akort_proto::MIN_OUTAGE_FAILOVER_SECS` (akort-gpui does not depend on akort-proto directly).
const MIN_OUTAGE_FAILOVER_SECS: u64 = 45;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatrixFilter {
    All,
    Connected,
    CustomAcp,
    Available,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuidelinesScope {
    Global,
    Repository,
    RootTree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsageScope {
    Thread,
    Tree,
    Account,
    Provider,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolsSubTab {
    PinnedSubagents,
    HandoffLog,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteHistoryRow {
    pub event_id: String,
    pub agent_id: String,
    pub agent_label: String,
    pub kind_label: &'static str,
    pub timestamp_label: String,
    pub summary: String,
    pub badge: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerRow {
    pub server_key: String,
    pub label: String,
    pub transport_label: String,
    pub tool_count: u64,
    pub state_label: &'static str,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default)]
struct CachedMcpServers {
    loaded_env_id: Option<String>,
    in_flight: bool,
    fetch_seq: u64,
    fetch_count: u64,
    rows: Vec<v1::McpServer>,
    fetch_error: Option<String>,
    toggle_error: Option<String>,
    pending_toggles: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AddSourceSubmissionState {
    #[default]
    Idle,
    Pending {
        request_seq: u64,
        source_id: String,
    },
    Succeeded {
        source_id: String,
        harness_key: String,
        kind: v1::AccountSourceKind,
        message: String,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, Default)]
struct AddSourceSubmissionEntry {
    req_seq: u64,
    state: AddSourceSubmissionState,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LocalLoginUiState {
    #[default]
    Idle,
    Launching {
        request_seq: u64,
        target_label: String,
    },
    Launched {
        target_label: String,
        session_id: String,
    },
    Failed {
        target_label: String,
        message: String,
    },
}

#[derive(Debug, Clone, Default)]
struct LocalLoginEntry {
    req_seq: u64,
    state: LocalLoginUiState,
}

#[derive(Debug, Clone)]
struct ChainDraft {
    harness_key: String,
    model_key: String,
    pool_key: String,
    environment_id: String,
    effort_key: Option<String>,
    display_label: String,
    pool_badge: String,
    health_meter: String,
    execution_mode: v1::RouteExecutionMode,
    trigger_override: Option<v1::FallbackTrigger>,
}

#[derive(Debug, Clone)]
struct PolicyDraft {
    loaded_revision: u64,
    entries_loaded_revision: Option<u64>,
    dirty: bool,
    chain_dirty: bool,
    primary_in_chain: bool,
    chain: Vec<ChainDraft>,
    on_macro_quota: bool,
    outage_after_secs: Option<u64>,
    on_model_error: bool,
    on_offline_use_local: bool,
    failback_policy: v1::FailbackPolicy,
}

impl Default for PolicyDraft {
    fn default() -> Self {
        Self {
            loaded_revision: 0,
            entries_loaded_revision: None,
            dirty: false,
            chain_dirty: false,
            primary_in_chain: true,
            chain: Vec::new(),
            on_macro_quota: true,
            outage_after_secs: Some(60),
            on_model_error: true,
            on_offline_use_local: true,
            failback_policy: v1::FailbackPolicy::FailbackNewAgentsImmediately,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedFallbackEntries {
    revision: u64,
    rows: Vec<v1::FallbackEntry>,
    completed_final_page: bool,
}

#[derive(Debug, Clone, Default)]
struct CooldownTickerState {
    in_flight: bool,
    last_tick: Option<Instant>,
}

struct RoutingUiState {
    selected_harness: String,
    selected_account: Option<String>,
    show_all_available: bool,
    handoff_mode: &'static str,
    pools_sub_tab: PoolsSubTab,
    pools_show_all_pins: bool,
    expanded_account_actions: Option<String>,
    force_migrate_target: Option<(String, String, String, usize)>,
    matrix_filter: MatrixFilter,
    matrix_show_all: bool,
    matrix_search_subscribed: Option<EntityId>,
    capabilities_cache: HashMap<String, Vec<v1::Capability>>,
    capabilities_fetched_rev: Option<u64>,
    selected_cell: (String, usize),
    selected_role: String,
    guidelines_scope: GuidelinesScope,
    role_drafts: HashMap<String, PolicyDraft>,
    fallback_entries_cache: HashMap<String, CachedFallbackEntries>,
    fallback_entries_fetching: HashSet<(String, u64)>,
    pool_sticky_cache: bool,
    pool_keep_brief_rate_limit: bool,
    pool_exhaust_tier1: bool,
    usage_scope: UsageScope,
    mcp_servers_cache: HashMap<EntityId, CachedMcpServers>,
    roi_fetch: Option<RoiFetch>,
    roi_fingerprint_cache: Option<(String, u64, RoiFingerprint)>,
    usage_breakdown_cache: Option<(String, RoiFingerprint, UsageBreakdown)>,
    add_source_panel_open: bool,
    add_source_kind: v1::AccountSourceKind,
    add_source_submissions: HashMap<EntityId, AddSourceSubmissionEntry>,
    add_source_id: String,
    add_source_label: String,
    add_source_upstream: String,
    add_source_endpoint: String,
    add_source_secret_ref: String,
    add_source_secret_scheme: Option<String>,
    add_source_subscribed: HashSet<EntityId>,
    local_login_states: HashMap<EntityId, LocalLoginEntry>,
    cooldown_tickers: HashMap<EntityId, CooldownTickerState>,
}

impl Default for RoutingUiState {
    fn default() -> Self {
        Self {
            selected_harness: HARNESS_CODEX.to_owned(),
            selected_account: None,
            show_all_available: false,
            handoff_mode: "Handoff by headroom",
            pools_sub_tab: PoolsSubTab::PinnedSubagents,
            pools_show_all_pins: false,
            expanded_account_actions: None,
            force_migrate_target: None,
            matrix_filter: MatrixFilter::All,
            matrix_show_all: false,
            matrix_search_subscribed: None,
            capabilities_cache: HashMap::new(),
            capabilities_fetched_rev: None,
            selected_cell: (HARNESS_CLAUDE.to_owned(), 8),
            selected_role: "Implementer".to_owned(),
            guidelines_scope: GuidelinesScope::Repository,
            role_drafts: HashMap::new(),
            fallback_entries_cache: HashMap::new(),
            fallback_entries_fetching: HashSet::new(),
            pool_sticky_cache: true,
            pool_keep_brief_rate_limit: true,
            pool_exhaust_tier1: true,
            usage_scope: UsageScope::Tree,
            mcp_servers_cache: HashMap::new(),
            roi_fetch: None,
            roi_fingerprint_cache: None,
            usage_breakdown_cache: None,
            add_source_panel_open: false,
            add_source_kind: v1::AccountSourceKind::Local,
            add_source_submissions: HashMap::new(),
            add_source_id: String::new(),
            add_source_label: String::new(),
            add_source_upstream: String::new(),
            add_source_endpoint: String::new(),
            add_source_secret_ref: String::new(),
            add_source_secret_scheme: None,
            add_source_subscribed: HashSet::new(),
            local_login_states: HashMap::new(),
            cooldown_tickers: HashMap::new(),
        }
    }
}

pub fn build_route_history_rows(
    snapshot: &StoreSnapshot,
    harness_filter: Option<&str>,
) -> Vec<RouteHistoryRow> {
    let mut events: Vec<&v1::RouteEvent> = snapshot
        .route_events
        .values()
        .filter(|ev| match harness_filter {
            None => true,
            Some(harness) => {
                ev.from_route
                    .as_ref()
                    .is_some_and(|r| r.harness_key == harness)
                    || ev
                        .to_route
                        .as_ref()
                        .is_some_and(|r| r.harness_key == harness)
                    || snapshot
                        .accounts
                        .get(&ev.from_account_key)
                        .is_some_and(|a| a.harness_key == harness)
                    || snapshot
                        .accounts
                        .get(&ev.to_account_key)
                        .is_some_and(|a| a.harness_key == harness)
            }
        })
        .collect();
    events.sort_by(|a, b| {
        let ts_a = a
            .occurred_at
            .as_ref()
            .map_or((0i64, 0i32), |t| (t.seconds, t.nanos));
        let ts_b = b
            .occurred_at
            .as_ref()
            .map_or((0i64, 0i32), |t| (t.seconds, t.nanos));
        let id_a = a.r#ref.as_ref().map_or("", |r| r.id.as_str());
        let id_b = b.r#ref.as_ref().map_or("", |r| r.id.as_str());
        ts_b.cmp(&ts_a).then_with(|| id_b.cmp(id_a))
    });
    events
        .into_iter()
        .map(|ev| {
            let event_id = ev.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
            let agent_label = snapshot
                .agents
                .get(&ev.agent_id)
                .map(|a| a.title.clone())
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| ev.agent_id.clone());
            let kind = ev
                .kind
                .and_then(|raw| v1::RouteEventKind::try_from(raw).ok());
            let kind_label = match kind {
                Some(v1::RouteEventKind::Rollover) => "CONTEXT HANDOFF",
                Some(v1::RouteEventKind::Failback) => "SWITCH BACK",
                Some(v1::RouteEventKind::ManualSwitch) => "MANUAL SWITCH",
                Some(v1::RouteEventKind::Pinned) => "PINNED",
                Some(v1::RouteEventKind::Stopped) => "STOPPED",
                Some(v1::RouteEventKind::Released) => "RELEASED",
                None => "ROUTE EVENT",
            };
            let timestamp_label = ev
                .occurred_at
                .as_ref()
                .and_then(|ts| DateTime::from_timestamp(ts.seconds, ts.nanos.max(0) as u32))
                .map(|dt| dt.format("%H:%M UTC").to_string())
                .unwrap_or_else(|| "—".to_owned());
            let from_label = if ev.from_account_key.is_empty() {
                String::new()
            } else {
                snapshot
                    .accounts
                    .get(&ev.from_account_key)
                    .map_or_else(|| ev.from_account_key.clone(), |a| a.label.clone())
            };
            let to_label = if ev.to_account_key.is_empty() {
                String::new()
            } else {
                snapshot
                    .accounts
                    .get(&ev.to_account_key)
                    .map_or_else(|| ev.to_account_key.clone(), |a| a.label.clone())
            };
            let mut summary = match (from_label.is_empty(), to_label.is_empty()) {
                (false, false) => format!("{agent_label}: {from_label} → {to_label}"),
                (true, false) => format!("{agent_label} → {to_label}"),
                (false, true) => format!("{agent_label} left {from_label}"),
                (true, true) => agent_label.clone(),
            };
            let reason = ev.reason_code.trim();
            if !reason.is_empty() {
                summary.push_str(&format!(" ({reason})"));
            }
            let badge = if !reason.is_empty() {
                reason.to_owned()
            } else {
                kind_label.to_owned()
            };
            RouteHistoryRow {
                event_id,
                agent_id: ev.agent_id.clone(),
                agent_label,
                kind_label,
                timestamp_label,
                summary,
                badge,
            }
        })
        .collect()
}

pub fn build_mcp_server_rows(servers: &[v1::McpServer]) -> Vec<McpServerRow> {
    let mut rows: Vec<McpServerRow> = servers
        .iter()
        .map(|s| {
            let label = if s.label.trim().is_empty() {
                s.server_key.clone()
            } else {
                s.label.clone()
            };
            let transport_label = if s.transport_key.trim().is_empty() {
                "unknown".to_owned()
            } else {
                s.transport_key.clone()
            };
            let state = s
                .state
                .and_then(|raw| v1::McpServerState::try_from(raw).ok());
            let (state_label, enabled) = match state {
                Some(v1::McpServerState::Enabled) => ("Enabled", true),
                Some(v1::McpServerState::Disabled) => ("Disabled", false),
                Some(v1::McpServerState::Error) => ("Error", false),
                None => ("Unknown", false),
            };
            McpServerRow {
                server_key: s.server_key.clone(),
                label,
                transport_label,
                tool_count: s.tool_count,
                state_label,
                enabled,
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
            .then_with(|| a.server_key.cmp(&b.server_key))
    });
    rows
}

pub fn invalidate_mcp_cache(session_id: EntityId) {
    ui_state().lock().mcp_servers_cache.remove(&session_id);
}

pub fn reset_mcp_cache_for_test(session_id: EntityId) {
    invalidate_mcp_cache(session_id);
}

pub fn cached_mcp_servers_for_session(session_id: EntityId) -> Option<Vec<McpServerRow>> {
    ui_state()
        .lock()
        .mcp_servers_cache
        .get(&session_id)
        .filter(|entry| entry.loaded_env_id.is_some() && !entry.in_flight)
        .map(|entry| build_mcp_server_rows(&entry.rows))
}

pub fn mcp_fetch_count_for_session(session_id: EntityId) -> u64 {
    ui_state()
        .lock()
        .mcp_servers_cache
        .get(&session_id)
        .map_or(0, |entry| entry.fetch_count)
}

pub fn mcp_toggle_error_for_session(session_id: EntityId) -> Option<String> {
    ui_state()
        .lock()
        .mcp_servers_cache
        .get(&session_id)
        .and_then(|entry| entry.toggle_error.clone())
}

pub fn mcp_pending_toggles_for_session(session_id: EntityId) -> HashSet<String> {
    ui_state()
        .lock()
        .mcp_servers_cache
        .get(&session_id)
        .map(|entry| entry.pending_toggles.clone())
        .unwrap_or_default()
}

pub fn dismiss_mcp_toggle_error(session_id: EntityId) {
    if let Some(entry) = ui_state().lock().mcp_servers_cache.get_mut(&session_id) {
        entry.toggle_error = None;
    }
}

pub fn hydrate_role_fallback_chain(
    snapshot: &StoreSnapshot,
    role_key: &str,
) -> Vec<v1::RouteTarget> {
    let draft = hydrate_policy_draft_with_entries(snapshot, &role_key.to_ascii_lowercase(), None);
    draft.chain.iter().map(chain_draft_to_route).collect()
}

pub fn add_source_submission_state(session_id: EntityId) -> AddSourceSubmissionState {
    ui_state()
        .lock()
        .add_source_submissions
        .get(&session_id)
        .map(|entry| entry.state.clone())
        .unwrap_or_default()
}

pub fn reset_add_source_submission_state(session_id: EntityId) {
    let mut st = ui_state().lock();
    let entry = st.add_source_submissions.entry(session_id).or_default();
    entry.req_seq = entry.req_seq.wrapping_add(1);
    entry.state = AddSourceSubmissionState::Idle;
}

pub fn clear_local_login_state(session_id: EntityId) {
    let mut st = ui_state().lock();
    let entry = st.local_login_states.entry(session_id).or_default();
    entry.req_seq = entry.req_seq.wrapping_add(1);
    entry.state = LocalLoginUiState::Idle;
}

pub fn local_login_state(session_id: EntityId) -> LocalLoginUiState {
    ui_state()
        .lock()
        .local_login_states
        .get(&session_id)
        .map(|entry| entry.state.clone())
        .unwrap_or_default()
}

pub fn trigger_local_account_login(
    session: &mut DesktopSession,
    source_id: &str,
    provider_key: &str,
    login_profile: Option<String>,
    callback_uri: Option<String>,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let trimmed_source = source_id.trim().to_owned();
    let normalized_provider = if provider_key.trim().is_empty() {
        String::new()
    } else {
        normalize_account_harness(provider_key)
    };
    let target_label = if !trimmed_source.is_empty() {
        trimmed_source.clone()
    } else if !normalized_provider.is_empty() {
        normalized_provider.clone()
    } else {
        "local account".to_owned()
    };
    if let Err(message) =
        account_setup::check_login(&session.snapshot, &trimmed_source, &normalized_provider)
    {
        let mut st = ui_state().lock();
        let entry = st.local_login_states.entry(session_id).or_default();
        entry.req_seq = entry.req_seq.wrapping_add(1);
        entry.state = LocalLoginUiState::Failed {
            target_label,
            message,
        };
        cx.notify();
        return;
    }
    let seq = {
        let mut st = ui_state().lock();
        let entry = st.local_login_states.entry(session_id).or_default();
        entry.req_seq = entry.req_seq.wrapping_add(1);
        let seq = entry.req_seq;
        entry.state = LocalLoginUiState::Launching {
            request_seq: seq,
            target_label: target_label.clone(),
        };
        seq
    };
    let rpc = session.store.launch_local_account_login(
        &trimmed_source,
        &normalized_provider,
        login_profile,
        callback_uri,
    );
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            let is_current = ui_state()
                .lock()
                .local_login_states
                .get(&session_id)
                .is_some_and(|entry| entry.req_seq == seq);
            if !is_current {
                return;
            }
            match outcome {
                Ok(Ok(receipt)) => match classify_receipt("launch local account login", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        let login_session_id = receipt
                            .result
                            .as_ref()
                            .map(|r| r.id.clone())
                            .unwrap_or_default();
                        ui_state()
                            .lock()
                            .local_login_states
                            .entry(session_id)
                            .or_default()
                            .state = LocalLoginUiState::Launched {
                            target_label,
                            session_id: login_session_id,
                        };
                        session.refresh_account_sources(cx);
                    }
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        ui_state()
                            .lock()
                            .local_login_states
                            .entry(session_id)
                            .or_default()
                            .state = LocalLoginUiState::Failed {
                            target_label,
                            message,
                        };
                    }
                },
                Ok(Err(error)) => {
                    ui_state()
                        .lock()
                        .local_login_states
                        .entry(session_id)
                        .or_default()
                        .state = LocalLoginUiState::Failed {
                        target_label,
                        message: format!("launch local account login: {error}"),
                    };
                }
                Err(join) => {
                    ui_state()
                        .lock()
                        .local_login_states
                        .entry(session_id)
                        .or_default()
                        .state = LocalLoginUiState::Failed {
                        target_label,
                        message: format!("launch local account login: {join}"),
                    };
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

fn ui_state() -> &'static Mutex<RoutingUiState> {
    static STATE: OnceLock<Mutex<RoutingUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(RoutingUiState::default()))
}

pub const COOLDOWN_TICK_INTERVAL: Duration = Duration::from_secs(1);

pub fn should_advance_cooldown_tick(last_tick: Option<Instant>, now: Instant) -> bool {
    last_tick.is_none_or(|t| now.saturating_duration_since(t) >= COOLDOWN_TICK_INTERVAL)
}

pub fn rows_have_active_countdown(rows: &[UnifiedAccountRow]) -> bool {
    rows.iter()
        .any(|row| row.in_cooldown && row.cooldown_remaining_secs.is_some_and(|secs| secs > 0))
}

pub fn cooldown_remaining_secs(resets_at_secs: Option<i64>, now_unix_secs: i64) -> Option<u64> {
    resets_at_secs.map(|reset| reset.saturating_sub(now_unix_secs).max(0) as u64)
}

pub fn format_cooldown_countdown(remaining_secs: u64) -> String {
    if remaining_secs == 0 {
        return "Ready".to_owned();
    }
    let hours = remaining_secs / 3600;
    let mins = (remaining_secs % 3600) / 60;
    let secs = remaining_secs % 60;
    if hours > 0 {
        format!("{hours}h {mins:02}m {secs:02}s")
    } else if mins > 0 {
        format!("{mins}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct QuotaBarModel {
    pub window_label: &'static str,
    pub used_fraction: f32,
    pub pct_label: String,
    pub resets_label: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UnifiedAccountRow {
    pub source_id: String,
    pub harness_key: String,
    pub label: String,
    pub kind: v1::AccountSourceKind,
    pub kind_label: &'static str,
    pub priority: u32,
    pub enabled: bool,
    pub refresh_owner_label: &'static str,
    pub upstream_identity: String,
    pub endpoint_or_home: Option<String>,
    pub secret_ref_configured: bool,
    pub quota_5h: Option<QuotaBarModel>,
    pub quota_7d: Option<QuotaBarModel>,
    pub in_cooldown: bool,
    pub cooldown_remaining_secs: Option<u64>,
    pub cooldown_label: Option<String>,
    pub account_id: Option<String>,
    pub account_status: Option<v1::AccountLifecycleStatus>,
    pub pinned_count: usize,
}

fn account_source_kind(source: &v1::AccountSource) -> v1::AccountSourceKind {
    source
        .kind
        .and_then(|kind| v1::AccountSourceKind::try_from(kind).ok())
        .unwrap_or(v1::AccountSourceKind::Local)
}

fn account_source_kind_label(kind: v1::AccountSourceKind) -> &'static str {
    match kind {
        v1::AccountSourceKind::Local => "Local",
        v1::AccountSourceKind::Cliproxy => "CLIProxy",
        v1::AccountSourceKind::Custom => "Custom",
    }
}

fn account_refresh_owner_label(source: &v1::AccountSource) -> &'static str {
    match source
        .refresh_owner
        .and_then(|owner| v1::AccountRefreshOwner::try_from(owner).ok())
    {
        Some(v1::AccountRefreshOwner::LocalHarness) => "Local harness",
        Some(v1::AccountRefreshOwner::Cliproxy) => "CLIProxy",
        Some(v1::AccountRefreshOwner::None) | None => "None",
    }
}

fn format_quota_resets_label(resets_at: Option<i64>, now_unix_secs: i64) -> String {
    let Some(reset) = resets_at else {
        return "—".to_owned();
    };
    let delta = reset.saturating_sub(now_unix_secs);
    if delta <= 0 {
        return "Ready".to_owned();
    }
    if delta >= 86_400 {
        let days = delta / 86_400;
        let hours = (delta % 86_400) / 3600;
        format!("{days}d {hours:02}h")
    } else if delta >= 3600 {
        let hours = delta / 3600;
        let mins = (delta % 3600) / 60;
        format!("{hours}h {mins:02}m")
    } else if delta >= 60 {
        format!("{}m", delta / 60)
    } else {
        format!("{delta}s")
    }
}

fn quota_bar_model(
    window_label: &'static str,
    quota: Option<&v1::QuotaWindow>,
    now_unix_secs: i64,
) -> Option<QuotaBarModel> {
    let quota = quota?;
    let used_fraction = (quota.used_fraction as f32).clamp(0.0, 1.0);
    Some(QuotaBarModel {
        window_label,
        used_fraction,
        pct_label: format!("{}%", (used_fraction * 100.0).round() as u32),
        resets_label: format_quota_resets_label(
            quota.resets_at.as_ref().map(|ts| ts.seconds),
            now_unix_secs,
        ),
    })
}

pub fn build_unified_account_row(
    snapshot: &StoreSnapshot,
    source: &v1::AccountSource,
    now_unix_secs: i64,
) -> UnifiedAccountRow {
    let source_id = source
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_default();
    let status = snapshot.account_source_status(&source_id);
    let kind = account_source_kind(source);
    let (window_5h, window_7d, in_cooldown_raw, account) = match status {
        Some(status) => (
            status.window_5h,
            status.window_7d,
            status.in_cooldown,
            status.account,
        ),
        None => (None, None, None, None),
    };
    let account_id = account
        .and_then(|account| account.r#ref.as_ref().map(|r| r.id.clone()))
        .filter(|id| !id.is_empty());
    let account_status = account
        .and_then(|account| account.status)
        .and_then(|status| v1::AccountLifecycleStatus::try_from(status).ok());
    let in_cooldown = in_cooldown_raw.unwrap_or_else(|| {
        account_status == Some(v1::AccountLifecycleStatus::AccountStatusCooldown)
    });
    let resets_at_secs = window_5h
        .and_then(|q| q.resets_at.as_ref().map(|ts| ts.seconds))
        .or_else(|| account.and_then(|a| a.resets_at.as_ref().map(|ts| ts.seconds)));
    let cooldown_remaining_secs = if in_cooldown {
        cooldown_remaining_secs(resets_at_secs, now_unix_secs)
    } else {
        None
    };
    let cooldown_label =
        cooldown_remaining_secs.map(|secs| format!("Cooldown {}", format_cooldown_countdown(secs)));
    let pinned_count = account
        .and_then(|account| account.r#ref.as_ref().map(|r| r.id.clone()))
        .filter(|id| !id.is_empty())
        .map_or_else(|| snapshot.pins_on(&source_id), |id| snapshot.pins_on(&id));
    let label = if source.label.trim().is_empty() {
        format!(
            "{} · {}",
            account_source_kind_label(kind),
            source.upstream_identity
        )
    } else {
        source.label.clone()
    };
    let endpoint_or_home = source.base_url.clone().or_else(|| source.home_path.clone());

    UnifiedAccountRow {
        source_id,
        harness_key: source.harness_key.clone(),
        label,
        kind,
        kind_label: account_source_kind_label(kind),
        priority: source.priority,
        enabled: source.enabled,
        refresh_owner_label: account_refresh_owner_label(source),
        upstream_identity: source.upstream_identity.clone(),
        endpoint_or_home,
        secret_ref_configured: source.secret_ref.is_some(),
        quota_5h: quota_bar_model("5h", window_5h, now_unix_secs),
        quota_7d: quota_bar_model("7d", window_7d, now_unix_secs),
        in_cooldown,
        cooldown_remaining_secs,
        cooldown_label,
        account_id,
        account_status,
        pinned_count,
    }
}

pub fn unified_account_rows_for_harness(
    snapshot: &StoreSnapshot,
    harness_key: &str,
    now_unix_secs: i64,
) -> Vec<UnifiedAccountRow> {
    snapshot
        .account_sources_for_harness(harness_key)
        .into_iter()
        .map(|source| build_unified_account_row(snapshot, source, now_unix_secs))
        .collect()
}

pub fn reorder_source_ids(ids: &[String], from_idx: usize, to_idx: usize) -> Option<Vec<String>> {
    if from_idx >= ids.len() || to_idx >= ids.len() || from_idx == to_idx {
        return None;
    }
    let mut next = ids.to_vec();
    let moved = next.remove(from_idx);
    next.insert(to_idx, moved);
    Some(next)
}

pub fn move_source_by_delta(ids: &[String], source_id: &str, delta: isize) -> Option<Vec<String>> {
    let from_idx = ids.iter().position(|id| id == source_id)?;
    if delta == 0 {
        return None;
    }
    let to_idx = from_idx.checked_add_signed(delta)?;
    reorder_source_ids(ids, from_idx, to_idx)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddSourceDraft {
    pub source_id: String,
    pub harness_key: String,
    pub kind: v1::AccountSourceKind,
    pub label: String,
    pub upstream_identity: String,
    pub base_url: String,
    pub secret_scheme: Option<String>,
    pub secret_ref_override: String,
    pub home_path: String,
}

pub fn set_selected_harness(harness_key: &str) {
    ui_state().lock().selected_harness = harness_key.to_owned();
}

pub fn set_add_source_panel_open(open: bool) {
    ui_state().lock().add_source_panel_open = open;
}

fn normalize_account_harness(harness_key: &str) -> String {
    let trimmed = harness_key.trim();
    if trimmed == HARNESS_LOCAL_V1 {
        "local_v1".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn single_path_component(value: &str) -> bool {
    let mut components = std::path::Path::new(value).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(part)), None) if part == value
    )
}

fn canonical_account_home(home_path: &str, harness_key: &str, source_id: &str) -> String {
    let trimmed = home_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let path = std::path::Path::new(trimmed);
    let tail: Vec<Component> = path.components().rev().take(3).collect();
    let tail_matches = tail.len() == 3
        && tail[0] == Component::Normal(source_id.as_ref())
        && tail[1] == Component::Normal(harness_key.as_ref())
        && tail[2] == Component::Normal("accounts".as_ref());
    if path.is_absolute() && !path.components().any(|c| c == Component::ParentDir) && tail_matches {
        trimmed.to_owned()
    } else {
        String::new()
    }
}

fn account_secret_scheme_label(scheme: Option<&str>) -> Result<Option<&'static str>, String> {
    let Some(raw) = scheme.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lowered = raw.to_ascii_lowercase();
    match lowered.as_str() {
        "keychain" | "keychain:" => Ok(Some("keychain")),
        "vault" | "vault:" => Ok(Some("vault")),
        _ => {
            if raw.contains("://") || raw.contains(' ') || raw.starts_with("sk-") || raw.len() > 64
            {
                return Err(
                    "Secret must be a keychain: or vault: reference; paste raw API keys into the vault field."
                        .to_owned(),
                );
            }
            Err("Secret scheme must be keychain or vault; raw token strings are not stored on the source."
                .to_owned())
        }
    }
}

fn validate_source_base_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("Base URL is required for CLIProxy and Custom sources.".to_owned());
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .filter(|rest| !rest.is_empty())
        .ok_or_else(|| "Base URL must start with https:// or http://.".to_owned())?;
    if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Base URL must not contain whitespace or control characters.".to_owned());
    }
    if rest.contains(['@', '?', '#']) {
        return Err("Base URL must not carry userinfo, a query, or a fragment.".to_owned());
    }
    if trimmed.len() > 2_048 {
        return Err("Base URL is longer than 2048 bytes.".to_owned());
    }
    let authority = rest.split('/').next().unwrap_or_default();
    let valid_port = |port: &str| {
        (1..=5).contains(&port.len())
            && !port.starts_with('0')
            && port.bytes().all(|b| b.is_ascii_digit())
            && port.parse::<u16>().is_ok()
    };
    let valid_host_name = |host: &str| {
        let dns = host.strip_suffix('.').unwrap_or(host);
        !dns.is_empty()
            && dns.len() <= 253
            && dns.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
    };
    let valid = match authority.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed
                .split_once(']')
                .ok_or_else(|| "Base URL authority must be a plain host[:port].".to_owned())?;
            let ipv6 = host.bytes().all(|b| b.is_ascii_hexdigit() || b == b':')
                && host.parse::<std::net::Ipv6Addr>().is_ok();
            let port_ok = match after {
                "" => true,
                _ => after.strip_prefix(':').is_some_and(valid_port),
            };
            ipv6 && port_ok
        }
        None => {
            let (host, port) = match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            };
            valid_host_name(host) && port.is_none_or(valid_port)
        }
    };
    if valid {
        Ok(())
    } else {
        Err("Base URL authority must be a plain host[:port]; use https:// unless targeting loopback or a local gateway."
            .to_owned())
    }
}

fn resolve_secret_ref(
    draft: &AddSourceDraft,
    harness_key: &str,
    source_id: &str,
) -> Result<Option<String>, String> {
    let scheme = account_secret_scheme_label(draft.secret_scheme.as_deref())?;
    let override_ref = draft.secret_ref_override.trim();
    if override_ref.is_empty() {
        return Ok(scheme
            .map(|scheme| format!("{scheme}:akort/account/{harness_key}/{source_id}/api-key")));
    }
    let expected_keychain = format!("keychain:akort/account/{harness_key}/{source_id}/api-key");
    let expected_vault = format!("vault:akort/account/{harness_key}/{source_id}/api-key");
    if override_ref == expected_keychain || override_ref == expected_vault {
        return Ok(Some(override_ref.to_owned()));
    }
    let Some((ref_scheme, ref_name)) = override_ref.split_once(':') else {
        return Err(
            "Secret reference must use keychain: or vault:; raw token strings are never stored inline."
                .to_owned(),
        );
    };
    if ref_scheme != "keychain" && ref_scheme != "vault" {
        return Err(
            "Secret reference must use keychain: or vault:; raw token strings are never stored inline."
                .to_owned(),
        );
    }
    if ref_name.is_empty() || ref_name.chars().any(char::is_control) {
        return Err(
            "Secret reference must use keychain: or vault:; raw token strings are never stored inline."
                .to_owned(),
        );
    }
    let expected = format!("akort/account/{harness_key}/{source_id}/api-key");
    if ref_name != expected {
        return Err(format!(
            "Secret reference must be {ref_scheme}:akort/account/{harness_key}/{source_id}/api-key for this account."
        ));
    }
    Ok(Some(override_ref.to_owned()))
}

pub fn build_new_account_source(
    draft: &AddSourceDraft,
    next_priority: u32,
) -> Result<v1::AccountSource, String> {
    let source_id = draft.source_id.trim();
    if !single_path_component(source_id) {
        return Err("Source ID must be one path component (letters, digits, hyphens, underscores; no slashes or ..)."
            .to_owned());
    }
    let label = draft.label.trim();
    if label.is_empty() {
        return Err("Label is required.".to_owned());
    }
    let upstream_identity = draft.upstream_identity.trim();
    if upstream_identity.is_empty() {
        return Err("Upstream identity is required.".to_owned());
    }
    if upstream_identity.len() > 256 {
        return Err("Upstream identity is longer than 256 bytes.".to_owned());
    }
    let harness_key = normalize_account_harness(&draft.harness_key);
    if account_setup::supported_provider(&harness_key).is_none() {
        return Err(format!(
            "Harness key must be one of {}.",
            account_setup::SUPPORTED.map(|(key, _)| key).join(", ")
        ));
    }

    let (refresh_owner, base_url, secret_ref, home_path) = match draft.kind {
        v1::AccountSourceKind::Local => {
            if draft.home_path.trim().is_empty() {
                return Err(format!(
                    "Local account requires an explicit home path under your daemon $STATE_DIR/accounts/{harness_key}/{source_id}."
                ));
            }
            let home = canonical_account_home(&draft.home_path, &harness_key, source_id);
            if home.is_empty() {
                return Err(format!(
                    "Home path must be an absolute path ending in accounts/{harness_key}/{source_id} with no .. components."
                ));
            }
            (
                v1::AccountRefreshOwner::LocalHarness,
                None,
                None,
                Some(home),
            )
        }
        v1::AccountSourceKind::Cliproxy => {
            validate_source_base_url(&draft.base_url)?;
            let secret_ref =
                resolve_secret_ref(draft, &harness_key, source_id)?.ok_or_else(|| {
                    "CLIProxy sources require a keychain: or vault: secret reference.".to_owned()
                })?;
            (
                v1::AccountRefreshOwner::Cliproxy,
                Some(draft.base_url.trim().to_owned()),
                Some(secret_ref),
                None,
            )
        }
        v1::AccountSourceKind::Custom => {
            validate_source_base_url(&draft.base_url)?;
            let secret_ref = resolve_secret_ref(draft, &harness_key, source_id)?;
            (
                v1::AccountRefreshOwner::None,
                Some(draft.base_url.trim().to_owned()),
                secret_ref,
                None,
            )
        }
    };

    Ok(v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account_sources".to_owned(),
            id: source_id.to_owned(),
            revision: 1,
            environment_id: String::new(),
        }),
        kind: Some(draft.kind as i32),
        harness_key,
        label: label.to_owned(),
        priority: next_priority,
        enabled: true,
        base_url,
        secret_ref,
        upstream_identity: upstream_identity.to_owned(),
        refresh_owner: Some(refresh_owner as i32),
        home_path,
        generation: 1,
    })
}

pub fn ensure_cooldown_ticker(has_active_countdown: bool, cx: &mut Context<DesktopSession>) {
    if !has_active_countdown {
        return;
    }
    let session_id = cx.entity_id();
    let now = cx.background_executor().now();
    let delay = {
        let mut st = ui_state().lock();
        let ticker = st.cooldown_tickers.entry(session_id).or_default();
        if ticker.in_flight {
            return;
        }
        let remaining = if should_advance_cooldown_tick(ticker.last_tick, now) {
            COOLDOWN_TICK_INTERVAL
        } else {
            ticker.last_tick.map_or(Duration::ZERO, |last| {
                COOLDOWN_TICK_INTERVAL.saturating_sub(now.saturating_duration_since(last))
            })
        };
        ticker.in_flight = true;
        remaining
    };
    cx.spawn(async move |this, cx| {
        cx.background_executor().timer(delay).await;
        {
            let mut st = ui_state().lock();
            let now = cx.background_executor().now();
            if let Some(ticker) = st.cooldown_tickers.get_mut(&session_id) {
                ticker.in_flight = false;
                ticker.last_tick = Some(now);
            }
        }
        if this.update(cx, |_, cx| cx.notify()).is_err() {
            ui_state().lock().cooldown_tickers.remove(&session_id);
        }
    })
    .detach();
}

pub fn reset_cooldown_ticker_for_test(session_id: EntityId) {
    ui_state().lock().cooldown_tickers.remove(&session_id);
}

const MATRIX_COLS: [(&str, &str); 9] = [
    ("tools", "Tools"),
    ("mcp", "MCP"),
    ("images", "Images"),
    ("plan", "Plan"),
    ("resume", "Resume"),
    ("subagents", "Subagents"),
    ("effort", "Effort"),
    ("cost", "Cost"),
    ("low_memory", "Low memory"),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CapLevel {
    Full,
    Partial,
    None,
    Unverified,
}

impl CapLevel {
    fn from_proto(support: Option<i32>) -> Self {
        match support.and_then(|v| v1::CapabilitySupport::try_from(v).ok()) {
            Some(v1::CapabilitySupport::Supported) => Self::Full,
            Some(v1::CapabilitySupport::Partial) => Self::Partial,
            Some(v1::CapabilitySupport::Unavailable) => Self::None,
            Some(v1::CapabilitySupport::Unknown) | None => Self::Unverified,
        }
    }

    const fn icon_name(self) -> &'static str {
        match self {
            Self::Full => "circle-check",
            Self::Partial => "circle-dot",
            Self::None => "minus",
            Self::Unverified => "info",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Full => "Supported",
            Self::Partial => "Partly supported",
            Self::None => "Not supported",
            Self::Unverified => "Not checked yet",
        }
    }

    const fn color(self) -> Token {
        match self {
            Self::Full => theme::RUNNING_DOT,
            Self::Partial => theme::NEEDS_YOU_DOT,
            Self::None => theme::DISABLED,
            Self::Unverified => theme::TERTIARY,
        }
    }

    const fn cell_color(self, selected: bool) -> Token {
        match (self, selected) {
            (Self::Full, _) => theme::RUNNING_DOT,
            (Self::Partial, _) => theme::NEEDS_YOU_DOT,
            (Self::None | Self::Unverified, true) => theme::INK,
            (Self::None, false) => theme::DISABLED,
            (Self::Unverified, false) => theme::TERTIARY,
        }
    }
}

fn cap_level_from_row(cap: &v1::Capability, connected: bool) -> CapLevel {
    if !connected
        || matches!(
            cap.reason.as_str(),
            "harness_not_connected" | "acp_handshake_pending" | "local_discovery_pending"
        )
    {
        return CapLevel::Unverified;
    }
    CapLevel::from_proto(cap.support)
}

fn cap_level_glyph(level: CapLevel, size_px: f32, color: Token) -> AnyElement {
    if level == CapLevel::Unverified {
        div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(size_px))
            .font_family(theme::FONT_MONO)
            .text_size(px((size_px - 1.0).max(10.0)))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(color)
            .child("?")
            .into_any_element()
    } else {
        components::icon(level.icon_name(), size_px, color).into_any_element()
    }
}

#[derive(Clone)]
struct MatrixCellData {
    level: CapLevel,
    reason: String,
}

#[derive(Clone)]
struct MatrixRowData {
    harness_key: String,
    label: String,
    group: MatrixFilter,
    caps: [MatrixCellData; 9],
}

fn fallback_low_memory_reason(adapter_key: &str, connected: bool) -> &'static str {
    if !connected {
        return "Harness not connected.";
    }
    match adapter_key {
        "claude" => {
            "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process."
        }
        "codex" => "Single shared codex app-server multiplexes concurrent threads in one process.",
        "opencode" => "Single shared opencode serve daemon serves unlimited concurrent sessions.",
        "antigravity" => "Single shared ACP server per account multiplexes concurrent sessions.",
        "local-v1" => {
            "Direct Rust HTTP streaming (~1 MB/agent in akortd; zero per-agent CLI subprocess)."
        }
        "acp" => "Depends on whether the custom ACP binary multiplexes sessions.",
        _ => "Memory sharing depends on the adapter implementation.",
    }
}

fn fallback_capability_levels(adapter_key: &str, connected: bool) -> [CapLevel; 9] {
    use CapLevel::{Full as F, None as N, Partial as P, Unverified as U};
    if !connected {
        return [U; 9];
    }
    match adapter_key {
        "claude" => [F, F, F, F, F, F, F, F, N],
        "codex" => [F, F, F, F, F, F, F, F, F],
        "opencode" => [F, F, P, F, F, P, P, P, F],
        "antigravity" => [F, F, F, F, P, F, F, P, F],
        "local-v1" => [F, F, P, P, P, F, N, P, F],
        "acp" => [F, P, U, P, P, U, U, U, P],
        _ => [U; 9],
    }
}

fn fallback_cell_reason(
    adapter_key: &str,
    col_key: &str,
    level: CapLevel,
    connected: bool,
) -> String {
    if level == CapLevel::Unverified || !connected {
        return "Connect this provider to check what it supports.".to_owned();
    }
    if col_key == "low_memory" {
        return fallback_low_memory_reason(adapter_key, connected).to_owned();
    }
    if adapter_key == "local-v1" {
        return match col_key {
            "images" => "Vision depends on the served /v1/models checkpoint.".to_owned(),
            "plan" => "Plan mode uses structured tool calls over OpenAI /v1.".to_owned(),
            "resume" => "Resume replays compacted transcript over local prefix cache.".to_owned(),
            "effort" => "Reasoning effort is not exposed by this endpoint.".to_owned(),
            "cost" => "Local GPU compute reports slot hours instead of cloud tokens.".to_owned(),
            _ => "Discovered via host /v1/models and capability handshake.".to_owned(),
        };
    }
    match level {
        CapLevel::Full => "Verified by capability handshake.".to_owned(),
        CapLevel::Partial => "Supported with provider-specific limits.".to_owned(),
        CapLevel::None => "Unavailable on this harness.".to_owned(),
        CapLevel::Unverified => "Connect this provider to check what it supports.".to_owned(),
    }
}

fn build_matrix_rows(
    snapshot: &StoreSnapshot,
    cache: &HashMap<String, Vec<v1::Capability>>,
) -> Vec<MatrixRowData> {
    let mut harnesses: Vec<&v1::Harness> = snapshot.harnesses.values().collect();
    harnesses.sort_by(|a, b| {
        let rank = |h: &v1::Harness| match h
            .connection
            .and_then(|c| v1::HarnessConnection::try_from(c).ok())
        {
            Some(v1::HarnessConnection::Connected) if h.adapter_key != "acp" => 0,
            Some(v1::HarnessConnection::Connected) => 1,
            Some(v1::HarnessConnection::Available) => 2,
            _ => 3,
        };
        let order = |k: &str| match k {
            "claude" => 0,
            "codex" => 1,
            "opencode" => 2,
            "antigravity" => 3,
            "local-v1" => 4,
            _ => 10,
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| order(&a.harness_key).cmp(&order(&b.harness_key)))
            .then_with(|| a.label.cmp(&b.label))
    });

    harnesses
        .into_iter()
        .map(|h| {
            let conn = h
                .connection
                .and_then(|c| v1::HarnessConnection::try_from(c).ok())
                .unwrap_or(v1::HarnessConnection::Available);
            let connected = conn == v1::HarnessConnection::Connected;
            let group = match conn {
                v1::HarnessConnection::Connected if h.adapter_key == "acp" => {
                    MatrixFilter::CustomAcp
                }
                v1::HarnessConnection::Connected => MatrixFilter::Connected,
                v1::HarnessConnection::Disabled => MatrixFilter::Disabled,
                _ => MatrixFilter::Available,
            };
            let fallback_levels = fallback_capability_levels(&h.adapter_key, connected);
            let cached = cache.get(&h.harness_key);
            let caps: [MatrixCellData; 9] = std::array::from_fn(|idx| {
                let (col_key, _) = MATRIX_COLS[idx];
                if let Some(cap) = cached.and_then(|list| list.iter().find(|c| c.key == col_key)) {
                    let level = cap_level_from_row(cap, connected);
                    let reason = if cap.reason.is_empty()
                        || matches!(
                            cap.reason.as_str(),
                            "harness_not_connected"
                                | "acp_handshake_pending"
                                | "local_discovery_pending"
                        ) {
                        fallback_cell_reason(&h.adapter_key, col_key, level, connected)
                    } else {
                        cap.reason.clone()
                    };
                    MatrixCellData { level, reason }
                } else {
                    let level = fallback_levels[idx];
                    MatrixCellData {
                        level,
                        reason: fallback_cell_reason(&h.adapter_key, col_key, level, connected),
                    }
                }
            });
            MatrixRowData {
                harness_key: h.harness_key.clone(),
                label: h.label.clone(),
                group,
                caps,
            }
        })
        .collect()
}

#[derive(Clone)]
struct SourceDragItem {
    source_id: String,
    harness_key: String,
}

const ADD_SOURCE_ID_KEY: &str = "routing-add-source-id";
const ADD_SOURCE_LABEL_KEY: &str = "routing-add-source-label";
const ADD_SOURCE_UPSTREAM_KEY: &str = "routing-add-source-upstream";
const ADD_SOURCE_ENDPOINT_KEY: &str = "routing-add-source-endpoint";
const ADD_SOURCE_SECRET_KEY: &str = "routing-add-source-secret";

fn add_source_input(
    key: &'static str,
    placeholder: &'static str,
    field: fn(&mut RoutingUiState) -> &mut String,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line(placeholder);
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = text_input::input_for(key, cfg, cx);
    let id = input.entity_id();
    let is_new = ui_state().lock().add_source_subscribed.insert(id);
    if is_new {
        input.update(cx, |field_input, cx| {
            let initial = {
                let mut st = ui_state().lock();
                field(&mut st).clone()
            };
            field_input.sync_external(&initial, cx);
        });
        cx.subscribe(&input, move |_session, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                let mut st = ui_state().lock();
                *field(&mut st) = next.clone();
                cx.notify();
            }
        })
        .detach();
    }
    input
}

fn clear_add_source_inputs(cx: &mut Context<DesktopSession>) {
    {
        let mut st = ui_state().lock();
        st.add_source_id.clear();
        st.add_source_label.clear();
        st.add_source_upstream.clear();
        st.add_source_endpoint.clear();
        st.add_source_secret_ref.clear();
    }
    for (key, placeholder) in [
        (ADD_SOURCE_ID_KEY, "Source ID (e.g. claude-local)"),
        (ADD_SOURCE_LABEL_KEY, "Label (e.g. Claude Team)"),
        (
            ADD_SOURCE_UPSTREAM_KEY,
            "Upstream identity (e.g. team@example)",
        ),
        (
            ADD_SOURCE_ENDPOINT_KEY,
            "<state_dir>/accounts/claude/claude-local or https://proxy.example",
        ),
        (
            ADD_SOURCE_SECRET_KEY,
            "keychain: or vault: reference (never a raw token)",
        ),
    ] {
        let mut cfg = TextInputConfig::single_line(placeholder);
        cfg.monospace = true;
        cfg.font_size = theme::size::MONO_LOG;
        cfg.line_height = theme::size::MONO_LOG_LINE;
        let input = text_input::input_for(key, cfg, cx);
        input.update(cx, |field, cx| field.sync_external("", cx));
    }
}

pub fn submit_add_account_source(
    session: &mut DesktopSession,
    draft: AddSourceDraft,
    next_priority: u32,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let built = account_setup::check_provider(&session.snapshot, &draft.harness_key)
        .and_then(|_| build_new_account_source(&draft, next_priority));
    match built {
        Ok(source) => {
            let source_id = source
                .r#ref
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or_else(|| draft.source_id.trim().to_owned());
            let harness_key = source.harness_key.clone();
            let kind = account_source_kind(&source);
            let seq = {
                let mut st = ui_state().lock();
                let entry = st.add_source_submissions.entry(session_id).or_default();
                entry.req_seq = entry.req_seq.wrapping_add(1);
                let seq = entry.req_seq;
                entry.state = AddSourceSubmissionState::Pending {
                    request_seq: seq,
                    source_id: source_id.clone(),
                };
                seq
            };
            let rpc = session.store.add_account_source(source);
            let handle = session.rt.spawn(rpc);
            cx.spawn(async move |this, cx| {
                let outcome = handle.await;
                this.update(cx, |session, cx| {
                    let is_current = ui_state()
                        .lock()
                        .add_source_submissions
                        .get(&session_id)
                        .is_some_and(|entry| entry.req_seq == seq);
                    if !is_current {
                        return;
                    }
                    match outcome {
                        Ok(Ok(receipt)) => match classify_receipt("add account source", &receipt) {
                            ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                                {
                                    let mut st = ui_state().lock();
                                    let entry =
                                        st.add_source_submissions.entry(session_id).or_default();
                                    entry.state = AddSourceSubmissionState::Succeeded {
                                        source_id: source_id.clone(),
                                        harness_key,
                                        kind,
                                        message: format!("Added source {source_id}."),
                                    };
                                }
                                clear_add_source_inputs(cx);
                                session.refresh_account_sources(cx);
                            }
                            ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                                ui_state()
                                    .lock()
                                    .add_source_submissions
                                    .entry(session_id)
                                    .or_default()
                                    .state = AddSourceSubmissionState::Failed { message };
                            }
                        },
                        Ok(Err(error)) => {
                            ui_state()
                                .lock()
                                .add_source_submissions
                                .entry(session_id)
                                .or_default()
                                .state = AddSourceSubmissionState::Failed {
                                message: format!("add account source: {error}"),
                            };
                        }
                        Err(join) => {
                            ui_state()
                                .lock()
                                .add_source_submissions
                                .entry(session_id)
                                .or_default()
                                .state = AddSourceSubmissionState::Failed {
                                message: format!("add account source: {join}"),
                            };
                        }
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            cx.notify();
        }
        Err(message) => {
            let mut st = ui_state().lock();
            let entry = st.add_source_submissions.entry(session_id).or_default();
            entry.req_seq = entry.req_seq.wrapping_add(1);
            entry.state = AddSourceSubmissionState::Failed { message };
            cx.notify();
        }
    }
}

fn format_reset_delta(resets_secs: Option<i64>, measured_secs: Option<i64>) -> String {
    let Some(reset) = resets_secs else {
        return "—".to_owned();
    };
    if let Some(now) = measured_secs {
        let diff_secs = reset.saturating_sub(now);
        if diff_secs <= 0 {
            return "Soon".to_owned();
        }
        let mins = (diff_secs + 59) / 60;
        let hours = mins / 60;
        let rem_mins = mins % 60;
        if hours > 0 {
            return format!("{hours}h {rem_mins:02}m");
        }
        return format!("{rem_mins}m");
    }
    let mins = ((reset.rem_euclid(86_400)) / 60) as u32;
    format!("{:02}:{:02} UTC", mins / 60, mins % 60)
}

fn account_quota_display(
    snapshot: &StoreSnapshot,
    account: &v1::Account,
    account_id: &str,
) -> (Option<f32>, String, String) {
    let quota = snapshot
        .quotas
        .values()
        .filter(|q| q.account_key == account_id)
        .min_by_key(|q| if q.window_key == "five_hour" { 0 } else { 1 });

    let (quota_pct, resets_str) = if let Some(q) = quota {
        let pct = (q.used_fraction as f32).clamp(0.0, 1.0);
        let resets = format_reset_delta(
            q.resets_at
                .as_ref()
                .or(account.resets_at.as_ref())
                .map(|t| t.seconds),
            q.measured_at
                .as_ref()
                .or(account.measured_at.as_ref())
                .map(|t| t.seconds),
        );
        (Some(pct), resets)
    } else if let (Some(used), Some(total)) = (account.slots_used, account.slots_total)
        && total > 0
    {
        let pct = (used as f32 / total as f32).clamp(0.0, 1.0);
        (Some(pct), format!("{used}/{total} slots"))
    } else {
        (
            None,
            format_reset_delta(
                account.resets_at.as_ref().map(|t| t.seconds),
                account.measured_at.as_ref().map(|t| t.seconds),
            ),
        )
    };

    let cache_str = account
        .cache_rate
        .map(|rate| format!("{}%", (rate * 100.0).round() as u32))
        .unwrap_or_else(|| "—".to_owned());

    (quota_pct, resets_str, cache_str)
}

fn account_pool_key(snapshot: &StoreSnapshot, harness_key: &str) -> Option<String> {
    snapshot
        .pools
        .values()
        .find(|p| p.harness_key == harness_key)
        .map(|p| p.pool_key.clone())
}

fn ensure_capabilities_fetched(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let rev = session.snapshot.revision;
    let harness_keys: Vec<String> = session.snapshot.harnesses.keys().cloned().collect();
    if harness_keys.is_empty() {
        return;
    }
    {
        let mut st = ui_state().lock();
        if st.capabilities_fetched_rev == Some(rev) {
            return;
        }
        st.capabilities_fetched_rev = Some(rev);
    }
    let client = session.store.client();
    let handle = session.rt.spawn(async move {
        let mut fetched = HashMap::with_capacity(harness_keys.len());
        for key in harness_keys {
            if let Ok(resp) = client
                .list_capabilities(v1::ListCapabilitiesRequest {
                    harness_key: key.clone(),
                    ..Default::default()
                })
                .await
            {
                fetched.insert(key, resp.rows);
            }
        }
        fetched
    });
    cx.spawn(async move |this, cx| {
        if let Ok(fetched) = handle.await
            && !fetched.is_empty()
        {
            ui_state().lock().capabilities_cache = fetched;
            let _ = this.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

fn find_policy_for_role<'a>(
    snapshot: &'a StoreSnapshot,
    role_key: &str,
) -> Option<&'a v1::FallbackPolicy> {
    snapshot.policies.values().find(|p| {
        matches!(
            p.scope.as_ref(),
            Some(v1::fallback_policy::Scope::RoleKey(rk)) if rk == role_key
        )
    })
}

fn route_to_chain_draft(
    route: &v1::RouteTarget,
    snapshot: &StoreSnapshot,
    trigger_override: Option<v1::FallbackTrigger>,
) -> ChainDraft {
    let harness_label = snapshot
        .harnesses
        .get(&route.harness_key)
        .map_or(route.harness_key.as_str(), |h| h.label.as_str());
    let model_id = format!("{}/{}", route.harness_key, route.model_key);
    let model_label = snapshot
        .models
        .get(&model_id)
        .map_or(route.model_key.as_str(), |m| m.label.as_str());
    let pool_badge = snapshot
        .pools
        .get(&route.pool_key)
        .map_or(route.pool_key.as_str(), |p| p.label.as_str())
        .to_owned();
    let health_meter = snapshot
        .accounts
        .values()
        .find(|a| a.harness_key == route.harness_key)
        .and_then(|a| {
            let aid = a.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or("");
            account_quota_display(snapshot, a, aid)
                .0
                .map(|pct| format!("{}%", (pct * 100.0).round() as u32))
        })
        .unwrap_or_else(|| "—".to_owned());
    let execution_mode = route
        .execution_mode
        .and_then(|m| v1::RouteExecutionMode::try_from(m).ok())
        .unwrap_or(v1::RouteExecutionMode::LocalExecution);
    ChainDraft {
        harness_key: route.harness_key.clone(),
        model_key: route.model_key.clone(),
        pool_key: route.pool_key.clone(),
        environment_id: if route.environment_id.is_empty() {
            ENV_LOCAL.to_owned()
        } else {
            route.environment_id.clone()
        },
        effort_key: route.effort_key.clone(),
        display_label: format!("{harness_label} · {model_label}"),
        pool_badge,
        health_meter,
        execution_mode,
        trigger_override,
    }
}

fn chain_draft_to_route(item: &ChainDraft) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: item.environment_id.clone(),
        harness_key: item.harness_key.clone(),
        model_key: item.model_key.clone(),
        pool_key: item.pool_key.clone(),
        effort_key: item.effort_key.clone(),
        execution_mode: Some(item.execution_mode as i32),
    }
}

fn same_route_target(item: &ChainDraft, route: &v1::RouteTarget) -> bool {
    let route_env = if route.environment_id.is_empty() {
        ENV_LOCAL
    } else {
        route.environment_id.as_str()
    };
    item.environment_id == route_env
        && item.harness_key == route.harness_key
        && item.model_key == route.model_key
        && item.pool_key == route.pool_key
        && item.effort_key == route.effort_key
}

fn fallback_entries_to_chain_drafts(
    entries: &[v1::FallbackEntry],
    snapshot: &StoreSnapshot,
) -> Vec<ChainDraft> {
    let mut ordered: Vec<&v1::FallbackEntry> = entries.iter().collect();
    ordered.sort_by_key(|e| e.ordinal);
    ordered
        .into_iter()
        .filter_map(|e| {
            e.route
                .as_ref()
                .map(|r| route_to_chain_draft(r, snapshot, e.trigger_override))
        })
        .collect()
}

fn policy_expected_entry_count(policy: &v1::FallbackPolicy) -> u64 {
    policy.chain.as_ref().map_or(0, |c| c.entry_count)
}

fn fallback_entries_complete(
    completed_final_page: bool,
    entries: &[v1::FallbackEntry],
    expected_entry_count: u64,
) -> bool {
    completed_final_page && (entries.len() as u64) >= expected_entry_count
}

fn chain_disabled_tooltip(is_fetching: bool) -> &'static str {
    if is_fetching {
        "Loading chain…"
    } else {
        "Full chain not loaded"
    }
}

async fn collect_fallback_entry_pages<F, Fut>(
    mut fetch_page: F,
) -> Result<(Vec<v1::FallbackEntry>, bool), akort_client::ClientError>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<
            Output = Result<v1::ListFallbackEntriesResponse, akort_client::ClientError>,
        >,
{
    let mut rows = Vec::new();
    let mut page_token = String::new();
    let mut completed_final_page = false;
    for _ in 0..20 {
        let resp = fetch_page(page_token.clone()).await?;
        rows.extend(resp.rows);
        match resp.page {
            Some(p) if !p.has_more => {
                completed_final_page = true;
                break;
            }
            Some(p) if !p.next_page_token.is_empty() => {
                page_token = p.next_page_token;
            }
            Some(_) | None => break,
        }
    }
    rows.sort_by_key(|e| e.ordinal);
    Ok((rows, completed_final_page))
}

fn apply_cached_fallback_entries(
    snapshot: &StoreSnapshot,
    policy: &v1::FallbackPolicy,
    cached: &CachedFallbackEntries,
    draft: &mut PolicyDraft,
) {
    let policy_rev = policy.r#ref.as_ref().map_or(0, |r| r.revision);
    let expected_count = policy_expected_entry_count(policy);
    let complete = cached.revision == policy_rev
        && fallback_entries_complete(cached.completed_final_page, &cached.rows, expected_count);
    draft.entries_loaded_revision = complete.then_some(cached.revision);
    let stored_chain = fallback_entries_to_chain_drafts(&cached.rows, snapshot);
    if !stored_chain.is_empty() {
        draft.primary_in_chain = policy
            .primary
            .as_ref()
            .is_none_or(|p| stored_chain.iter().any(|item| same_route_target(item, p)));
        draft.chain = stored_chain;
    } else if let Some(primary) = policy.primary.as_ref() {
        draft.chain = vec![route_to_chain_draft(primary, snapshot, None)];
        draft.primary_in_chain = true;
    }
}

fn ensure_fallback_entries_fetched(
    session: &DesktopSession,
    policy: &v1::FallbackPolicy,
    cx: &mut Context<DesktopSession>,
) {
    let Some(policy_ref) = policy.r#ref.as_ref().filter(|r| !r.id.is_empty()) else {
        return;
    };
    let policy_id = policy_ref.id.clone();
    let policy_rev = policy_ref.revision;
    let chain_id = policy
        .chain
        .as_ref()
        .and_then(|c| c.r#ref.as_ref())
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("chain-{policy_id}"));
    let fetch_key = (policy_id.clone(), policy_rev);
    {
        let mut st = ui_state().lock();
        if st
            .fallback_entries_cache
            .get(&policy_id)
            .is_some_and(|c| c.revision == policy_rev)
            || !st.fallback_entries_fetching.insert(fetch_key.clone())
        {
            return;
        }
    }
    let client = session.store.client();
    let handle = session.rt.spawn(async move {
        collect_fallback_entry_pages(|page_token| {
            let client = client.clone();
            let chain_id = chain_id.clone();
            async move {
                client
                    .list_fallback_entries(v1::ListFallbackEntriesRequest {
                        window: Some(v1::Window {
                            page: Some(v1::PageRequest {
                                page_size: 100,
                                page_token,
                            }),
                            ..Default::default()
                        }),
                        chain_id,
                    })
                    .await
            }
        })
        .await
    });
    cx.spawn(async move |this, cx| {
        let result = handle.await;
        let mut updated = false;
        {
            let mut st = ui_state().lock();
            st.fallback_entries_fetching.remove(&fetch_key);
            if let Ok(Ok((rows, completed_final_page))) = result {
                st.fallback_entries_cache.insert(
                    policy_id.clone(),
                    CachedFallbackEntries {
                        revision: policy_rev,
                        rows,
                        completed_final_page,
                    },
                );
                updated = true;
            }
        }
        if updated {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

fn hydrate_policy_draft_with_entries(
    snapshot: &StoreSnapshot,
    role_key: &str,
    cached_entries: Option<&CachedFallbackEntries>,
) -> PolicyDraft {
    let mut draft = PolicyDraft::default();
    let role_policy = find_policy_for_role(snapshot, role_key);
    let policy = role_policy.or_else(|| {
        snapshot.policies.values().find(|p| {
            matches!(
                p.scope.as_ref(),
                Some(v1::fallback_policy::Scope::PoolKey(_))
            )
        })
    });
    if let Some(pol) = policy {
        draft.loaded_revision = pol.r#ref.as_ref().map_or(0, |r| r.revision);
        if let Some(trig) = pol.trigger.as_ref() {
            draft.on_macro_quota = trig.on_macro_quota;
            draft.outage_after_secs = trig
                .on_provider_outage_after_secs
                .map(|s| s.max(MIN_OUTAGE_FAILOVER_SECS));
            draft.on_model_error = trig.on_model_error;
            draft.on_offline_use_local = trig.on_offline_use_local;
        }
        if let Some(fb) = pol
            .failback
            .and_then(|v| v1::FailbackPolicy::try_from(v).ok())
        {
            draft.failback_policy = fb;
        }
        if let Some(cached) = cached_entries {
            apply_cached_fallback_entries(snapshot, pol, cached, &mut draft);
            return draft;
        }
        if let Some(primary) = pol.primary.as_ref() {
            draft.chain = vec![route_to_chain_draft(primary, snapshot, None)];
            draft.primary_in_chain = true;
        }
    }
    draft
}

fn next_snapshot_fallback_candidate(
    snapshot: &StoreSnapshot,
    draft: &PolicyDraft,
) -> Option<ChainDraft> {
    let mut models: Vec<&v1::Model> = snapshot.models.values().collect();
    models.sort_by(|a, b| {
        a.harness_key
            .cmp(&b.harness_key)
            .then_with(|| a.model_key.cmp(&b.model_key))
    });
    for model in models {
        let pool_key = snapshot
            .pools
            .values()
            .find(|p| p.harness_key == model.harness_key)
            .map(|p| p.pool_key.clone())
            .unwrap_or_default();
        let env_id = if !model.host_environment_id.is_empty() {
            model.host_environment_id.clone()
        } else if !snapshot.environment_id.is_empty() {
            snapshot.environment_id.clone()
        } else {
            ENV_LOCAL.to_owned()
        };
        let execution_mode =
            if env_id != snapshot.environment_id && !snapshot.environment_id.is_empty() {
                v1::RouteExecutionMode::RemoteInferenceLocalExecution
            } else {
                v1::RouteExecutionMode::LocalExecution
            };
        let dup = draft.chain.iter().any(|c| {
            c.harness_key == model.harness_key
                && c.model_key == model.model_key
                && c.pool_key == pool_key
                && c.environment_id == env_id
        });
        if dup {
            continue;
        }
        let route = v1::RouteTarget {
            environment_id: env_id,
            harness_key: model.harness_key.clone(),
            model_key: model.model_key.clone(),
            pool_key,
            effort_key: None,
            execution_mode: Some(execution_mode as i32),
        };
        return Some(route_to_chain_draft(&route, snapshot, None));
    }
    None
}

fn role_policy_revision(snapshot: &StoreSnapshot, role_key: &str) -> Option<u64> {
    find_policy_for_role(snapshot, role_key).map(|pol| pol.r#ref.as_ref().map_or(0, |r| r.revision))
}

fn chain_edits_ready(snapshot: &StoreSnapshot, role_key: &str, draft: &PolicyDraft) -> bool {
    match role_policy_revision(snapshot, role_key) {
        Some(rev) => draft.entries_loaded_revision == Some(rev),
        None => true,
    }
}

fn try_add_fallback_entry(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft) || draft.chain.len() >= 6 {
        return false;
    }
    let Some(candidate) = next_snapshot_fallback_candidate(snapshot, draft) else {
        return false;
    };
    draft.chain.push(candidate);
    draft.dirty = true;
    draft.chain_dirty = true;
    true
}

fn try_move_fallback_up(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft) || idx == 0 || idx >= draft.chain.len() {
        return false;
    }
    draft.chain.swap(idx, idx - 1);
    draft.dirty = true;
    draft.chain_dirty = true;
    true
}

fn try_move_fallback_down(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft) || idx + 1 >= draft.chain.len() {
        return false;
    }
    draft.chain.swap(idx, idx + 1);
    draft.dirty = true;
    draft.chain_dirty = true;
    true
}

fn try_remove_fallback_entry(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &mut PolicyDraft,
    idx: usize,
) -> bool {
    if !chain_edits_ready(snapshot, role_key, draft)
        || draft.chain.len() <= 1
        || idx >= draft.chain.len()
    {
        return false;
    }
    draft.chain.remove(idx);
    draft.dirty = true;
    draft.chain_dirty = true;
    true
}

fn build_fallback_policy_save(
    snapshot: &StoreSnapshot,
    selected_role: &str,
    draft: &PolicyDraft,
) -> (v1::FallbackPolicy, Vec<v1::FallbackEntry>) {
    let role_key = selected_role.to_ascii_lowercase();
    let existing = find_policy_for_role(snapshot, &role_key);
    let existing_rev = existing
        .and_then(|p| p.r#ref.as_ref())
        .map_or(0, |r| r.revision);
    let policy_id = existing
        .and_then(|p| p.r#ref.as_ref())
        .map_or_else(|| format!("policy-role-{role_key}"), |r| r.id.clone());
    let env_id = existing
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.environment_id.clone())
        .filter(|e| !e.is_empty())
        .or_else(|| (!snapshot.environment_id.is_empty()).then(|| snapshot.environment_id.clone()))
        .unwrap_or_else(|| ENV_LOCAL.to_owned());

    let replace_chain = draft.chain_dirty && chain_edits_ready(snapshot, &role_key, draft);
    let primary_route = if !replace_chain {
        existing
            .and_then(|p| p.primary.clone())
            .or_else(|| draft.chain.first().map(chain_draft_to_route))
    } else if draft.primary_in_chain || existing.and_then(|p| p.primary.as_ref()).is_none() {
        draft
            .chain
            .first()
            .map(chain_draft_to_route)
            .or_else(|| existing.and_then(|p| p.primary.clone()))
    } else {
        existing.and_then(|p| p.primary.clone())
    };

    let outage_secs = draft
        .outage_after_secs
        .map(|s| s.max(MIN_OUTAGE_FAILOVER_SECS));

    let policy = v1::FallbackPolicy {
        r#ref: Some(v1::Ref {
            kind: "policy".to_owned(),
            id: policy_id,
            revision: existing_rev,
            environment_id: env_id,
        }),
        scope: Some(v1::fallback_policy::Scope::RoleKey(role_key)),
        primary: primary_route,
        chain: None,
        trigger: Some(v1::FallbackTrigger {
            on_macro_quota: draft.on_macro_quota,
            on_provider_outage_after_secs: outage_secs,
            on_model_error: draft.on_model_error,
            on_offline_use_local: draft.on_offline_use_local,
        }),
        failback: Some(draft.failback_policy as i32),
    };

    if !replace_chain {
        return (policy, Vec::new());
    }

    let mut seen_routes = HashSet::new();
    let mut entries = Vec::new();
    for item in &draft.chain {
        let key = format!(
            "{}|{}|{}|{}|{}",
            item.environment_id,
            item.harness_key,
            item.model_key,
            item.pool_key,
            item.effort_key.as_deref().unwrap_or("")
        );
        if !seen_routes.insert(key) {
            continue;
        }
        let ordinal = (entries.len() + 1) as u64;
        let trigger_override = item.trigger_override.map(|mut trig| {
            trig.on_provider_outage_after_secs = trig
                .on_provider_outage_after_secs
                .map(|s| s.max(MIN_OUTAGE_FAILOVER_SECS));
            trig
        });
        entries.push(v1::FallbackEntry {
            r#ref: None,
            ordinal,
            route: Some(chain_draft_to_route(item)),
            trigger_override,
        });
    }

    (policy, entries)
}

fn next_outage_secs(current: Option<u64>) -> Option<u64> {
    match current {
        None => Some(MIN_OUTAGE_FAILOVER_SECS),
        Some(s) if s < 60 => Some(60),
        Some(s) if s < 120 => Some(120),
        Some(_) => None,
    }
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 100_000 {
        format!("{}K", (tokens + 500) / 1_000)
    } else if tokens >= 1_000 {
        format!("{:.1}K", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_cost_micros(micros: u64) -> String {
    format!("${:.2}", micros as f64 / 1_000_000.0)
}

fn format_optional_cost_micros(has_cost_data: bool, micros: u64) -> String {
    if has_cost_data {
        format_cost_micros(micros)
    } else {
        "—".to_owned()
    }
}

fn format_tenths(tenths: u16) -> String {
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn partial_pricing_label(eff: &DelegationEfficiency) -> Option<String> {
    (!eff.all_samples_priced && eff.total_sample_count > 0).then(|| {
        format!(
            "Partial pricing ({}/{} samples)",
            eff.priced_sample_count, eff.total_sample_count
        )
    })
}

fn format_spend_metric(eff: &DelegationEfficiency, scope_sub: &str) -> (String, String) {
    if let Some(partial) = partial_pricing_label(eff) {
        return ("—".to_owned(), partial);
    }
    (
        format_optional_cost_micros(eff.has_cost_data, eff.actual_cost_micros),
        scope_sub.to_owned(),
    )
}

fn format_savings_metric(eff: &DelegationEfficiency) -> (String, String) {
    if let Some(partial) = partial_pricing_label(eff) {
        return ("—".to_owned(), partial);
    }
    let cost_saved_micros = eff
        .estimated_single_thread_cost_micros
        .saturating_sub(eff.actual_cost_micros);
    let value = if eff.has_cost_data && eff.all_samples_priced && cost_saved_micros > 0 {
        format!("~{} saved", format_cost_micros(cost_saved_micros))
    } else {
        "—".to_owned()
    };
    let sub = if eff.input_token_savings_pct > 0 {
        format!("~{}% fewer input (est.)", eff.input_token_savings_pct)
    } else {
        "Counterfactual baseline".to_owned()
    };
    (value, sub)
}

fn format_efficiency_recorded_cost(eff: &DelegationEfficiency) -> String {
    if let Some(partial) = partial_pricing_label(eff) {
        partial
    } else {
        format_optional_cost_micros(eff.has_cost_data, eff.actual_cost_micros)
    }
}

fn format_efficiency_estimated_cost(eff: &DelegationEfficiency) -> String {
    if eff.has_cost_data && eff.all_samples_priced {
        format!(
            "~{}",
            format_cost_micros(eff.estimated_single_thread_cost_micros)
        )
    } else {
        "—".to_owned()
    }
}

fn format_spec_decisions_summary(resolved: usize, open: usize) -> String {
    format!("{resolved} resolved · {open} open")
}

fn format_verified_lanes_and_locks(verified: usize, collisions: usize) -> String {
    format!(
        "{verified} passing lane {} · {collisions} file-lock {}",
        if verified == 1 { "gate" } else { "gates" },
        if collisions == 1 {
            "collision"
        } else {
            "collisions"
        },
    )
}

fn format_first_pass_approval(
    prefix: &str,
    first_pass_count: usize,
    reviewed_count: usize,
    first_pass_pct: u8,
    avg_rounds_tenths: u16,
) -> String {
    if reviewed_count == 0 {
        return format!("{prefix}: No reviews yet");
    }
    format!(
        "{prefix}: {first_pass_count}/{reviewed_count} ({first_pass_pct}%) · {} avg rounds",
        format_tenths(avg_rounds_tenths),
    )
}

const fn usage_scope_label(scope: UsageScope) -> &'static str {
    match scope {
        UsageScope::Thread => "This agent",
        UsageScope::Tree => "This thread",
        UsageScope::Account => "This account",
        UsageScope::Provider => "This provider",
    }
}

fn resolve_selected_account_key(
    snapshot: &StoreSnapshot,
    selected_harness: &str,
    selected_account: Option<&str>,
) -> Option<String> {
    if let Some(id) = selected_account
        && let Some(acct) = snapshot.accounts.get(id)
        && (selected_harness.is_empty() || acct.harness_key == selected_harness)
    {
        return Some(id.to_owned());
    }
    let mut matching: Vec<(&String, &v1::Account)> = snapshot
        .accounts
        .iter()
        .filter(|(_, a)| selected_harness.is_empty() || a.harness_key == selected_harness)
        .collect();
    matching.sort_by(|(_, a), (_, b)| {
        let rank = |label: &str| match label {
            "North" => 0,
            "Team" => 1,
            "Studio" => 2,
            _ => 3,
        };
        rank(&a.label)
            .cmp(&rank(&b.label))
            .then_with(|| a.label.cmp(&b.label))
    });
    matching.first().map(|(id, _)| (*id).clone())
}

fn scoped_delegation_efficiency(
    snapshot: &StoreSnapshot,
    scope: UsageScope,
    active_agent_id: Option<&str>,
    selected_account_key: Option<&str>,
    selected_harness: &str,
) -> DelegationEfficiency {
    match scope {
        UsageScope::Thread => match active_agent_id.filter(|id| !id.is_empty()) {
            Some(agent_id) => {
                snapshot.delegation_efficiency_scoped(None, Some(agent_id), None, None)
            }
            None => DelegationEfficiency::default(),
        },
        // The Tree page renders the ROI cards instead, so it never pays for the usage scan.
        UsageScope::Tree => DelegationEfficiency::default(),
        UsageScope::Account => match selected_account_key {
            Some(account_key) => {
                snapshot.delegation_efficiency_scoped(None, None, Some(account_key), None)
            }
            None => DelegationEfficiency::default(),
        },
        UsageScope::Provider if selected_harness.is_empty() => DelegationEfficiency::default(),
        UsageScope::Provider => {
            snapshot.delegation_efficiency_scoped(None, None, None, Some(selected_harness))
        }
    }
}

const ROI_NO_DATA: &str = "—";
const ROI_MIN_STRATUM_N: u64 = 10;
const ROI_COUNTERFACTUAL_NOTE: &str = "Estimates only. They assume no rework after compaction and show — until per-call usage is recorded.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct UsageBreakdown {
    cache_read: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    uncached: u64,
    output: u64,
}

impl UsageBreakdown {
    fn prompt_total(&self) -> u64 {
        self.cache_read
            .saturating_add(self.cache_write_5m)
            .saturating_add(self.cache_write_1h)
            .saturating_add(self.uncached)
    }

    fn total(&self) -> u64 {
        self.prompt_total().saturating_add(self.output)
    }

    fn segments(&self) -> Vec<UsageSegment> {
        let total = self.total();
        let frac = |tokens: u64| {
            if total == 0 {
                0.0
            } else {
                (tokens as f32 / total as f32).clamp(0.0, 1.0)
            }
        };
        [
            ("Cache read", theme::RUNNING_DOT, self.cache_read),
            ("Cache write 5m", theme::NEEDS_YOU_DOT, self.cache_write_5m),
            ("Cache write 1h", theme::RECONNECT, self.cache_write_1h),
            ("Uncached", theme::PRIMARY, self.uncached),
            ("Output", theme::ACCENT, self.output),
        ]
        .into_iter()
        .map(|(label, color, tokens)| UsageSegment {
            label,
            color,
            tokens,
            frac: frac(tokens),
        })
        .collect()
    }
}

#[derive(Debug, Clone)]
struct UsageSegment {
    label: &'static str,
    color: Token,
    tokens: u64,
    frac: f32,
}

fn mission_usage_breakdown(snapshot: &StoreSnapshot, mission_id: &str) -> UsageBreakdown {
    let mut out = UsageBreakdown::default();
    for sample in snapshot.usage_samples.values() {
        if snapshot.agent_mission(&sample.agent_id).as_deref() != Some(mission_id) {
            continue;
        }
        out.cache_read = out.cache_read.saturating_add(sample.cached_tokens);
        out.cache_write_5m = out
            .cache_write_5m
            .saturating_add(sample.cache_write_5m_tokens);
        out.cache_write_1h = out
            .cache_write_1h
            .saturating_add(sample.cache_write_1h_tokens);
        out.uncached = out.uncached.saturating_add(sample.input_tokens);
        out.output = out.output.saturating_add(sample.output_tokens);
    }
    out
}

/// Identity of everything a mission ROI summary is derived from, as far as the client store can see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RoiFingerprint(u64);

fn ref_revision(r: &Option<v1::Ref>) -> u64 {
    r.as_ref().map_or(0, |r| r.revision)
}

/// Usage rows, review outcomes (node review counts, findings, PR revisions), command receipts (guardrail
/// rejections) and the mission revision; transcript and presence churn leave it unchanged.
fn roi_fingerprint(snapshot: &StoreSnapshot, mission_id: &str) -> RoiFingerprint {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    mission_id.hash(&mut h);
    snapshot
        .missions
        .get(mission_id)
        .map_or(0, |m| ref_revision(&m.r#ref))
        .hash(&mut h);
    snapshot.usage_samples.len().hash(&mut h);
    snapshot
        .usage_samples
        .values()
        .fold(0u64, |acc, u| acc.wrapping_add(ref_revision(&u.r#ref)))
        .hash(&mut h);
    snapshot.usage_pages_complete.hash(&mut h);
    snapshot.findings.len().hash(&mut h);
    snapshot.receipts.len().hash(&mut h);
    snapshot.plan_nodes.len().hash(&mut h);
    snapshot
        .plan_nodes
        .values()
        .fold(0u64, |acc, n| acc.wrapping_add(n.review_count))
        .hash(&mut h);
    snapshot
        .prs
        .values()
        .fold(0u64, |acc, p| acc.wrapping_add(ref_revision(&p.r#ref)))
        .hash(&mut h);
    RoiFingerprint(h.finish())
}

/// The fingerprint is recomputed only when the store revision moves; the usage scan only when the fingerprint does.
fn cached_roi_inputs(
    snapshot: &StoreSnapshot,
    mission_id: &str,
) -> (RoiFingerprint, UsageBreakdown) {
    let cached = {
        let st = ui_state().lock();
        st.roi_fingerprint_cache
            .as_ref()
            .filter(|(id, rev, _)| id == mission_id && *rev == snapshot.revision)
            .map(|(_, _, fp)| *fp)
    };
    let fingerprint = cached.unwrap_or_else(|| {
        let fresh = roi_fingerprint(snapshot, mission_id);
        ui_state().lock().roi_fingerprint_cache =
            Some((mission_id.to_owned(), snapshot.revision, fresh));
        fresh
    });
    if let Some((id, fp, hit)) = &ui_state().lock().usage_breakdown_cache
        && id == mission_id
        && *fp == fingerprint
    {
        return (fingerprint, *hit);
    }
    let fresh = mission_usage_breakdown(snapshot, mission_id);
    ui_state().lock().usage_breakdown_cache = Some((mission_id.to_owned(), fingerprint, fresh));
    (fingerprint, fresh)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoiCard {
    label: &'static str,
    value: String,
    sub: Vec<String>,
}

fn roi_summary_is_empty(s: &v1::MissionRoiSummary) -> bool {
    s.observed_cost_micros == 0
        && s.coordinator_cost_micros == 0
        && s.routing_savings_micros == 0
        && s.paired_cost_micros == 0
        && s.context_counterfactual_low_micros == 0
        && s.context_counterfactual_mid_micros == 0
        && s.context_counterfactual_high_micros == 0
        && s.compactions_observed == 0
        && s.compactions_avoided_200k == 0
        && s.spec_catches == 0
        && s.spec_spend_micros == 0
        && s.repo_median_fix_round_micros.is_none()
        && s.repo_fix_round_sample_count == 0
        && s.paired_delta_review_savings_pct.is_none()
        && s.file_lock_conflicts_prevented == 0
        && s.stratified_first_pass_approve.is_empty()
}

fn format_pct(part: u64, whole: u64) -> String {
    format!("{:.0}%", part as f64 * 100.0 / whole as f64)
}

fn format_positive_cost_or_dash(micros: i64) -> String {
    u64::try_from(micros)
        .ok()
        .filter(|m| *m > 0)
        .map_or_else(|| ROI_NO_DATA.to_owned(), format_cost_micros)
}

fn roi_cards(
    summary: Option<&v1::MissionRoiSummary>,
    usage: &UsageBreakdown,
    partial: bool,
) -> [RoiCard; 4] {
    let summary = summary.filter(|s| !roi_summary_is_empty(s));
    let partial_note = (partial && usage.total() > 0)
        .then(|| format!("{}, still loading", usage_scope_label(UsageScope::Tree)));

    let tokens = {
        let prompt = usage.prompt_total();
        let mut parts = Vec::new();
        if prompt > 0 {
            parts.push(format!("{} cached", format_pct(usage.cache_read, prompt)));
        }
        if let Some(s) = summary {
            parts.push(format!(
                "{} {} observed",
                s.compactions_observed,
                if s.compactions_observed == 1 {
                    "compaction"
                } else {
                    "compactions"
                }
            ));
        }
        RoiCard {
            label: "Tokens",
            value: if usage.total() == 0 {
                ROI_NO_DATA.to_owned()
            } else {
                format!(
                    "{} in · {} out",
                    format_tokens(prompt),
                    format_tokens(usage.output)
                )
            },
            sub: [if parts.is_empty() {
                "No usage recorded yet".to_owned()
            } else {
                parts.join(" · ")
            }]
            .into_iter()
            .chain(partial_note.clone())
            .collect(),
        }
    };

    let spend = match summary.filter(|s| s.observed_cost_micros > 0) {
        Some(s) => {
            let workers = s
                .observed_cost_micros
                .saturating_sub(s.coordinator_cost_micros);
            RoiCard {
                label: "Spend",
                value: format_cost_micros(s.observed_cost_micros),
                sub: [format!(
                    "Coordinator {} ({}), agents {}",
                    format_cost_micros(s.coordinator_cost_micros),
                    format_pct(s.coordinator_cost_micros, s.observed_cost_micros),
                    format_cost_micros(workers)
                )]
                .into_iter()
                .chain(partial_note)
                .collect(),
            }
        }
        None => RoiCard {
            label: "Spend",
            value: ROI_NO_DATA.to_owned(),
            sub: vec!["No priced usage yet".to_owned()],
        },
    };

    let savings = match summary.filter(|s| s.routing_savings_micros != 0) {
        Some(s) => {
            let delta = s.routing_savings_micros.unsigned_abs();
            let root_cost = i128::from(s.paired_cost_micros) + i128::from(s.routing_savings_micros);
            let pct = u64::try_from(root_cost)
                .ok()
                .filter(|r| *r > 0)
                .map(|r| format!(" ({})", format_pct(delta, r)))
                .unwrap_or_default();
            let verb = if s.routing_savings_micros < 0 {
                "more"
            } else {
                "saved"
            };
            RoiCard {
                label: "Saved by routing",
                value: format!("{} {verb}{pct}", format_cost_micros(delta)),
                sub: vec!["Compared with using the main model for everything".to_owned()],
            }
        }
        None => RoiCard {
            label: "Saved by routing",
            value: ROI_NO_DATA.to_owned(),
            sub: vec!["Nothing to compare: one model, or no price for the main model".to_owned()],
        },
    };

    let health = match summary {
        Some(s) => {
            let catches = if s.spec_catches == 1 {
                "spec catch"
            } else {
                "spec catches"
            };
            let spend = if s.spec_catches > 0 && s.spec_spend_micros > 0 {
                format!(" ({})", format_cost_micros(s.spec_spend_micros))
            } else {
                String::new()
            };
            let avoided = (s.compactions_avoided_200k > 0).then(|| {
                format!(
                    "{} compactions avoided (estimate)",
                    s.compactions_avoided_200k
                )
            });
            let vs_one_thread = u64::try_from(s.context_counterfactual_mid_micros)
                .ok()
                .filter(|mid| *mid > 0 && s.observed_cost_micros > 0)
                .map(|mid| {
                    format!(
                        "One long thread would cost {} {} (estimate)",
                        format_pct(mid.abs_diff(s.observed_cost_micros), s.observed_cost_micros),
                        if mid >= s.observed_cost_micros {
                            "more"
                        } else {
                            "less"
                        }
                    )
                });
            let fix_round = s.repo_median_fix_round_micros.map(|median| {
                format!(
                    "Median fix-round cost: {} ({} measured)",
                    format_cost_micros(median),
                    s.repo_fix_round_sample_count
                )
            });
            let mut sub: Vec<String> = [avoided, vs_one_thread, fix_round]
                .into_iter()
                .flatten()
                .collect();
            if sub.is_empty() {
                sub.push("No estimates for this thread yet".to_owned());
            }
            RoiCard {
                label: "Context and specs",
                value: format!("{} {catches}{spend}", s.spec_catches),
                sub,
            }
        }
        None => RoiCard {
            label: "Context and specs",
            value: ROI_NO_DATA.to_owned(),
            sub: vec!["No reviews or specs measured yet".to_owned()],
        },
    };

    [tokens, spend, savings, health]
}

fn scoped_usage_metrics(eff: &DelegationEfficiency, scope_sub: &str) -> [RoiCard; 4] {
    let total_tokens = eff.actual_total_tokens;
    let cached_pct = if total_tokens > 0 {
        (eff.actual_cached_tokens as f32 / total_tokens as f32).clamp(0.0, 1.0) * 100.0
    } else {
        0.0
    }
    .round() as u32;
    let (spend_val, spend_sub) = format_spend_metric(eff, scope_sub);
    let (savings_val, savings_sub) = format_savings_metric(eff);
    [
        RoiCard {
            label: "Tokens",
            value: if total_tokens > 0 {
                format!("{} total", format_tokens(total_tokens))
            } else {
                "0 total".to_owned()
            },
            sub: vec![format!(
                "{} {}",
                eff.active_agent_count,
                if eff.active_agent_count == 1 {
                    "agent"
                } else {
                    "agents"
                }
            )],
        },
        RoiCard {
            label: "Prompt cache",
            value: if total_tokens > 0 {
                format!("{cached_pct}% cached")
            } else {
                "—".to_owned()
            },
            sub: vec![format_tokens(eff.actual_cached_tokens)],
        },
        RoiCard {
            label: "Spend",
            value: spend_val,
            sub: vec![spend_sub],
        },
        RoiCard {
            label: "Saved by delegating (estimate)",
            value: savings_val,
            sub: vec![savings_sub],
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoiDrawer {
    counterfactuals: [(&'static str, String); 3],
    guardrails: Vec<(String, String)>,
}

fn roi_drawer(summary: Option<&v1::MissionRoiSummary>) -> RoiDrawer {
    let summary = summary.filter(|s| !roi_summary_is_empty(s));
    let cf = |pick: fn(&v1::MissionRoiSummary) -> i64| {
        summary.map_or_else(
            || ROI_NO_DATA.to_owned(),
            |s| format_positive_cost_or_dash(pick(s)),
        )
    };
    let counterfactuals = [
        (
            "Compacting at 200K tokens (low)",
            cf(|s| s.context_counterfactual_low_micros),
        ),
        (
            "Growing to 367K tokens (middle)",
            cf(|s| s.context_counterfactual_mid_micros),
        ),
        (
            "Using a 1M window (high)",
            cf(|s| s.context_counterfactual_high_micros),
        ),
    ];

    let mut guardrails: Vec<(String, String)> = Vec::new();
    match summary {
        None => {
            for label in [
                "Problems caught in specs",
                "Median fix-round cost",
                "Saved by reviewing only changes",
                "File conflicts prevented",
            ] {
                guardrails.push((label.to_owned(), ROI_NO_DATA.to_owned()));
            }
        }
        Some(s) => {
            guardrails.push((
                "Problems caught in specs".to_owned(),
                format!(
                    "{} · {} spec spend",
                    s.spec_catches,
                    format_cost_micros(s.spec_spend_micros)
                ),
            ));
            guardrails.push((
                "Median fix-round cost".to_owned(),
                format!(
                    "{} (n={})",
                    s.repo_median_fix_round_micros
                        .map_or_else(|| ROI_NO_DATA.to_owned(), format_cost_micros),
                    s.repo_fix_round_sample_count
                ),
            ));
            guardrails.push((
                "Saved by reviewing only changes".to_owned(),
                s.paired_delta_review_savings_pct
                    .map_or_else(|| ROI_NO_DATA.to_owned(), |p| format!("{p:.1}% (paired)")),
            ));
            guardrails.push((
                "File conflicts prevented".to_owned(),
                s.file_lock_conflicts_prevented.to_string(),
            ));
        }
    }

    let side = |approves: u64, n: u64| {
        if n >= ROI_MIN_STRATUM_N {
            format!("{approves}/{n}")
        } else {
            ROI_NO_DATA.to_owned()
        }
    };
    let strata: Vec<&v1::StratifiedApprovalBucket> = summary
        .map(|s| {
            s.stratified_first_pass_approve
                .iter()
                .filter(|b| {
                    b.planned_sample_count >= ROI_MIN_STRATUM_N
                        || b.adhoc_sample_count >= ROI_MIN_STRATUM_N
                })
                .collect()
        })
        .unwrap_or_default();
    if strata.is_empty() {
        guardrails.push((
            "Approved on first review".to_owned(),
            format!("{ROI_NO_DATA} (needs n ≥ {ROI_MIN_STRATUM_N} per side)"),
        ));
    }
    for b in strata {
        guardrails.push((
            format!("Approved on first review, {} files", b.bucket_key),
            format!(
                "Planned {}, ad-hoc {}",
                side(b.planned_first_pass_approves, b.planned_sample_count),
                side(b.adhoc_first_pass_approves, b.adhoc_sample_count)
            ),
        ));
    }

    RoiDrawer {
        counterfactuals,
        guardrails,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoiFetchPhase {
    InFlight,
    Done,
    Failed { attempts: u32, retry_at: Instant },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RoiFetch {
    mission_id: String,
    fingerprint: RoiFingerprint,
    phase: RoiFetchPhase,
}

const ROI_RETRY_BASE: Duration = Duration::from_secs(2);
const ROI_RETRY_MAX: Duration = Duration::from_secs(60);

fn roi_retry_delay(attempts: u32) -> Duration {
    ROI_RETRY_BASE
        .saturating_mul(1u32 << attempts.saturating_sub(1).min(5))
        .min(ROI_RETRY_MAX)
}

/// Failed attempts so far when a fetch is due: a new mission or fingerprint, or a failure past its backoff.
fn roi_fetch_due(
    prev: Option<&RoiFetch>,
    mission_id: &str,
    fingerprint: RoiFingerprint,
    now: Instant,
) -> Option<u32> {
    let Some(prev) = prev.filter(|p| p.mission_id == mission_id && p.fingerprint == fingerprint)
    else {
        return Some(0);
    };
    match prev.phase {
        RoiFetchPhase::Failed { attempts, retry_at } if now >= retry_at => Some(attempts),
        _ => None,
    }
}

/// Records a finished fetch unless a newer one has replaced it; returns the backoff to wait on failure.
fn roi_fetch_settled(
    slot: &mut Option<RoiFetch>,
    mission_id: &str,
    fingerprint: RoiFingerprint,
    failed_attempts: Option<u32>,
    now: Instant,
) -> Option<Duration> {
    let current = slot
        .as_mut()
        .filter(|f| f.mission_id == mission_id && f.fingerprint == fingerprint)?;
    let Some(prior) = failed_attempts else {
        current.phase = RoiFetchPhase::Done;
        return None;
    };
    let attempts = prior + 1;
    let delay = roi_retry_delay(attempts);
    current.phase = RoiFetchPhase::Failed {
        attempts,
        retry_at: now + delay,
    };
    Some(delay)
}

fn ensure_roi_fetched(
    session: &DesktopSession,
    fingerprint: RoiFingerprint,
    cx: &mut Context<DesktopSession>,
) {
    let mission_id = session.active_mission_id.clone();
    if mission_id.is_empty() {
        return;
    }
    let prior_failures = {
        let mut st = ui_state().lock();
        let Some(prior) = roi_fetch_due(
            st.roi_fetch.as_ref(),
            &mission_id,
            fingerprint,
            Instant::now(),
        ) else {
            return;
        };
        st.roi_fetch = Some(RoiFetch {
            mission_id: mission_id.clone(),
            fingerprint,
            phase: RoiFetchPhase::InFlight,
        });
        prior
    };
    let handle = session
        .rt
        .spawn(session.store.mission_roi_summary(&mission_id));
    cx.spawn(async move |this, cx| {
        let ok = matches!(handle.await, Ok(Ok(_)));
        let backoff = roi_fetch_settled(
            &mut ui_state().lock().roi_fetch,
            &mission_id,
            fingerprint,
            (!ok).then_some(prior_failures),
            Instant::now(),
        );
        if let Some(delay) = backoff {
            cx.background_executor().timer(delay).await;
        }
        if ok || backoff.is_some() {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

fn ensure_mcp_servers_fetched(
    session: &DesktopSession,
    force: bool,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let env_id = session.snapshot.environment_id.clone();
    let seq = {
        let mut st = ui_state().lock();
        let entry = st.mcp_servers_cache.entry(session_id).or_default();
        let env_changed = entry.loaded_env_id.as_deref() != Some(env_id.as_str());
        if !force && !env_changed {
            return;
        }
        if entry.in_flight && !env_changed && !force {
            return;
        }
        if env_changed {
            entry.rows.clear();
            entry.toggle_error = None;
            entry.pending_toggles.clear();
        }
        entry.in_flight = true;
        entry.loaded_env_id = Some(env_id);
        entry.fetch_seq = entry.fetch_seq.wrapping_add(1);
        entry.fetch_count = entry.fetch_count.saturating_add(1);
        entry.fetch_error = None;
        entry.fetch_seq
    };
    let client = session.store.client();
    let handle = session.rt.spawn(async move {
        let mut rows = Vec::new();
        let mut page_token = String::new();
        for _ in 0..20 {
            let resp = client
                .list_mcp_servers(v1::ListMcpServersRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 100,
                            page_token: page_token.clone(),
                        }),
                        ..Default::default()
                    }),
                })
                .await?;
            rows.extend(resp.rows);
            match resp.page {
                Some(page) if page.has_more && !page.next_page_token.is_empty() => {
                    page_token = page.next_page_token;
                }
                _ => break,
            }
        }
        Ok::<Vec<v1::McpServer>, akort_client::ClientError>(rows)
    });
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        let updated = {
            let mut st = ui_state().lock();
            let entry = st.mcp_servers_cache.entry(session_id).or_default();
            if entry.fetch_seq != seq {
                false
            } else {
                entry.in_flight = false;
                match outcome {
                    Ok(Ok(rows)) => {
                        entry.rows = rows;
                        entry.fetch_error = None;
                    }
                    Ok(Err(err)) => {
                        entry.fetch_error = Some(format!("list mcp servers: {err}"));
                    }
                    Err(join) => {
                        entry.fetch_error = Some(format!("list mcp servers: {join}"));
                    }
                }
                true
            }
        };
        if updated {
            let _ = this.update(cx, |_, cx| cx.notify());
        }
    })
    .detach();
}

pub fn toggle_mcp_server_state(
    session: &mut DesktopSession,
    server_key: &str,
    enable: bool,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let server_key_owned = server_key.to_owned();
    {
        let mut st = ui_state().lock();
        let entry = st.mcp_servers_cache.entry(session_id).or_default();
        if !entry.pending_toggles.insert(server_key_owned.clone()) {
            return;
        }
        entry.toggle_error = None;
    }
    cx.notify();
    let action = if enable {
        v1::McpServerAction::Enable
    } else {
        v1::McpServerAction::Disable
    };
    let req = v1::SetMcpServerRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                entity_id: Some(server_key_owned.clone()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        action: Some(action as i32),
        config_ref: None,
        config: None,
    };
    let rpc = session.store.submit(Command::SetMcpServer(req));
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            let mut should_refresh = false;
            {
                let mut st = ui_state().lock();
                let entry = st.mcp_servers_cache.entry(session_id).or_default();
                entry.pending_toggles.remove(&server_key_owned);
                match outcome {
                    Ok(Ok(receipt)) => match classify_receipt("set mcp server", &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            should_refresh = true;
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            entry.toggle_error = Some(message);
                        }
                    },
                    Ok(Err(err)) => {
                        entry.toggle_error = Some(format!("set mcp server: {err}"));
                    }
                    Err(join) => {
                        entry.toggle_error = Some(format!("set mcp server: {join}"));
                    }
                }
            }
            if should_refresh {
                ensure_mcp_servers_fetched(session, true, cx);
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use akort_client::shadow::atlas::{
        ENV_STUDIO, MODEL_CLAUDE_OPUS, MODEL_QWEN, POOL_CLAUDE, POOL_STUDIO_GPU,
    };

    use super::*;

    #[test]
    fn fallback_policy_save_preserves_custom_chains_and_only_stages_entries_when_chain_dirty() {
        let custom_primary = v1::RouteTarget {
            environment_id: ENV_LOCAL.to_owned(),
            harness_key: "opencode".to_owned(),
            model_key: "custom-model".to_owned(),
            pool_key: "pool-custom".to_owned(),
            effort_key: Some("high".to_owned()),
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        };
        let mut policies = BTreeMap::new();
        policies.insert(
            "policy-role-reviewer".to_owned(),
            v1::FallbackPolicy {
                r#ref: Some(v1::Ref {
                    kind: "policy".to_owned(),
                    id: "policy-role-reviewer".to_owned(),
                    revision: 4,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                scope: Some(v1::fallback_policy::Scope::RoleKey("reviewer".to_owned())),
                primary: Some(custom_primary.clone()),
                chain: Some(v1::FallbackChain {
                    r#ref: Some(v1::Ref {
                        kind: "fallback_chain".to_owned(),
                        id: "chain-policy-role-reviewer".to_owned(),
                        revision: 4,
                        environment_id: ENV_LOCAL.to_owned(),
                    }),
                    entry_count: 2,
                }),
                trigger: Some(v1::FallbackTrigger {
                    on_macro_quota: true,
                    on_provider_outage_after_secs: Some(90),
                    on_model_error: false,
                    on_offline_use_local: true,
                }),
                failback: Some(v1::FailbackPolicy::FailbackNextTurn as i32),
            },
        );
        let snap = StoreSnapshot {
            environment_id: ENV_LOCAL.to_owned(),
            policies: Arc::new(policies),
            ..StoreSnapshot::default()
        };

        let stored_entries = vec![
            v1::FallbackEntry {
                r#ref: None,
                ordinal: 2,
                route: Some(v1::RouteTarget {
                    environment_id: ENV_STUDIO.to_owned(),
                    harness_key: HARNESS_LOCAL_V1.to_owned(),
                    model_key: MODEL_QWEN.to_owned(),
                    pool_key: POOL_STUDIO_GPU.to_owned(),
                    effort_key: Some("medium".to_owned()),
                    execution_mode: Some(
                        v1::RouteExecutionMode::RemoteInferenceLocalExecution as i32,
                    ),
                }),
                trigger_override: Some(v1::FallbackTrigger {
                    on_macro_quota: false,
                    on_provider_outage_after_secs: Some(120),
                    on_model_error: true,
                    on_offline_use_local: true,
                }),
            },
            v1::FallbackEntry {
                r#ref: None,
                ordinal: 1,
                route: Some(custom_primary.clone()),
                trigger_override: None,
            },
        ];

        // Unhydrated draft blocks chain edits until ListFallbackEntries finishes at policy revision.
        let mut unhydrated = hydrate_policy_draft_with_entries(&snap, "reviewer", None);
        assert_eq!(unhydrated.entries_loaded_revision, None);
        assert!(!chain_edits_ready(&snap, "reviewer", &unhydrated));
        assert!(!try_add_fallback_entry(&snap, "reviewer", &mut unhydrated));
        assert!(!try_move_fallback_up(&snap, "reviewer", &mut unhydrated, 0));
        assert!(!try_move_fallback_down(
            &snap,
            "reviewer",
            &mut unhydrated,
            0
        ));
        assert!(!try_remove_fallback_entry(
            &snap,
            "reviewer",
            &mut unhydrated,
            0
        ));
        assert!(!unhydrated.chain_dirty);

        // Trigger-only save while unhydrated still works and omits replacement entries.
        unhydrated.on_model_error = true;
        unhydrated.dirty = true;
        let (trig_policy, trig_entries) =
            build_fallback_policy_save(&snap, "Reviewer", &unhydrated);
        assert!(trig_policy.trigger.as_ref().unwrap().on_model_error);
        assert!(trig_entries.is_empty());

        let cached_complete = CachedFallbackEntries {
            revision: 4,
            rows: stored_entries.clone(),
            completed_final_page: true,
        };
        let mut draft =
            hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&cached_complete));
        assert!(chain_edits_ready(&snap, "reviewer", &draft));
        assert_eq!(draft.loaded_revision, 4);
        assert_eq!(draft.entries_loaded_revision, Some(4));
        assert_eq!(draft.outage_after_secs, Some(90));
        assert_eq!(draft.failback_policy, v1::FailbackPolicy::FailbackNextTurn);
        assert_eq!(draft.chain.len(), 2);
        assert_eq!(draft.chain[0].harness_key, "opencode");
        assert_eq!(draft.chain[1].harness_key, HARNESS_LOCAL_V1);
        assert_eq!(
            draft.chain[1]
                .trigger_override
                .as_ref()
                .and_then(|t| t.on_provider_outage_after_secs),
            Some(120)
        );

        // Trigger-only save (!chain_dirty) clamps outage to >=45s and omits replacement entries.
        draft.outage_after_secs = Some(30);
        draft.dirty = true;
        let (policy, entries) = build_fallback_policy_save(&snap, "Reviewer", &draft);
        assert_eq!(policy.r#ref.as_ref().unwrap().id, "policy-role-reviewer");
        assert_eq!(policy.r#ref.as_ref().unwrap().revision, 4);
        assert_eq!(policy.primary, Some(custom_primary.clone()));
        assert_eq!(
            policy.scope,
            Some(v1::fallback_policy::Scope::RoleKey("reviewer".to_owned()))
        );
        assert_eq!(
            policy
                .trigger
                .as_ref()
                .unwrap()
                .on_provider_outage_after_secs,
            Some(MIN_OUTAGE_FAILOVER_SECS)
        );
        assert!(
            entries.is_empty(),
            "trigger-only save must omit replacement entries so custom chains are preserved"
        );

        // Chain edit (chain_dirty = true) preserves custom routes, order, effort_key and trigger_override.
        draft.chain.swap(0, 1);
        draft.chain_dirty = true;
        let (reordered_policy, reordered_entries) =
            build_fallback_policy_save(&snap, "Reviewer", &draft);
        assert_eq!(reordered_entries.len(), 2);
        assert_eq!(reordered_entries[0].ordinal, 1);
        assert_eq!(reordered_entries[1].ordinal, 2);
        assert_eq!(
            reordered_entries[0].route.as_ref().unwrap().harness_key,
            HARNESS_LOCAL_V1
        );
        assert_eq!(
            reordered_entries[0]
                .route
                .as_ref()
                .unwrap()
                .effort_key
                .as_deref(),
            Some("medium")
        );
        assert_eq!(
            reordered_entries[0]
                .trigger_override
                .as_ref()
                .and_then(|t| t.on_provider_outage_after_secs),
            Some(120)
        );
        assert_eq!(
            reordered_policy.primary.as_ref().unwrap().harness_key,
            HARNESS_LOCAL_V1
        );

        // Unseeded role gets its own role-scoped id.
        let (new_policy, new_entries) =
            build_fallback_policy_save(&snap, "Architect", &PolicyDraft::default());
        assert_eq!(
            new_policy.r#ref.as_ref().unwrap().id,
            "policy-role-architect"
        );
        assert_eq!(new_policy.r#ref.as_ref().unwrap().revision, 0);
        assert_eq!(
            new_policy.scope,
            Some(v1::fallback_policy::Scope::RoleKey("architect".to_owned()))
        );
        assert!(new_entries.is_empty());
    }

    #[tokio::test]
    async fn fallback_chain_edits_require_final_page_and_entry_count_match() {
        let mut policies = BTreeMap::new();
        let primary = v1::RouteTarget {
            environment_id: ENV_LOCAL.to_owned(),
            harness_key: HARNESS_CLAUDE.to_owned(),
            model_key: MODEL_CLAUDE_OPUS.to_owned(),
            pool_key: POOL_CLAUDE.to_owned(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        };
        policies.insert(
            "policy-role-reviewer".to_owned(),
            v1::FallbackPolicy {
                r#ref: Some(v1::Ref {
                    kind: "policy".to_owned(),
                    id: "policy-role-reviewer".to_owned(),
                    revision: 7,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                scope: Some(v1::fallback_policy::Scope::RoleKey("reviewer".to_owned())),
                primary: Some(primary.clone()),
                chain: Some(v1::FallbackChain {
                    r#ref: Some(v1::Ref {
                        kind: "fallback_chain".to_owned(),
                        id: "chain-policy-role-reviewer".to_owned(),
                        revision: 7,
                        environment_id: ENV_LOCAL.to_owned(),
                    }),
                    entry_count: 3,
                }),
                trigger: Some(v1::FallbackTrigger {
                    on_macro_quota: true,
                    on_provider_outage_after_secs: Some(60),
                    on_model_error: false,
                    on_offline_use_local: true,
                }),
                failback: Some(v1::FailbackPolicy::FailbackNextTurn as i32),
            },
        );
        let snap = StoreSnapshot {
            environment_id: ENV_LOCAL.to_owned(),
            policies: Arc::new(policies),
            ..StoreSnapshot::default()
        };

        let make_entry = |ordinal: u64, model_key: &str| v1::FallbackEntry {
            r#ref: None,
            ordinal,
            route: Some(v1::RouteTarget {
                environment_id: ENV_LOCAL.to_owned(),
                harness_key: HARNESS_CLAUDE.to_owned(),
                model_key: model_key.to_owned(),
                pool_key: POOL_CLAUDE.to_owned(),
                effort_key: None,
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            }),
            trigger_override: None,
        };

        // Hitting the 20-page cap while has_more stays true leaves completed_final_page == false.
        let mut cap_page = 0u64;
        let (capped_rows, capped_complete) = collect_fallback_entry_pages(|_| {
            cap_page += 1;
            let row = make_entry(cap_page, &format!("model-{cap_page}"));
            let next_token = format!("page-{cap_page}");
            async move {
                Ok(v1::ListFallbackEntriesResponse {
                    rows: vec![row],
                    page: Some(v1::PageInfo {
                        has_more: true,
                        next_page_token: next_token,
                        total_count_hint: None,
                    }),
                    at: None,
                })
            }
        })
        .await
        .expect("capped pagination returns Ok");
        assert_eq!(capped_rows.len(), 20);
        assert!(!capped_complete);

        let capped_cache = CachedFallbackEntries {
            revision: 7,
            rows: capped_rows,
            completed_final_page: capped_complete,
        };
        let mut capped_draft =
            hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&capped_cache));
        assert_eq!(capped_draft.entries_loaded_revision, None);
        assert!(!chain_edits_ready(&snap, "reviewer", &capped_draft));
        assert!(!try_add_fallback_entry(
            &snap,
            "reviewer",
            &mut capped_draft
        ));
        assert!(!try_move_fallback_up(
            &snap,
            "reviewer",
            &mut capped_draft,
            1
        ));
        assert!(!try_move_fallback_down(
            &snap,
            "reviewer",
            &mut capped_draft,
            0
        ));
        assert!(!try_remove_fallback_entry(
            &snap,
            "reviewer",
            &mut capped_draft,
            0
        ));
        capped_draft.on_model_error = true;
        capped_draft.dirty = true;
        let (trig_pol, trig_entries) = build_fallback_policy_save(&snap, "Reviewer", &capped_draft);
        assert!(trig_pol.trigger.as_ref().unwrap().on_model_error);
        assert!(trig_entries.is_empty());

        // has_more == true with empty next_page_token also stays incomplete.
        let (broken_rows, broken_complete) = collect_fallback_entry_pages(|_| async {
            Ok(v1::ListFallbackEntriesResponse {
                rows: vec![
                    make_entry(1, "m1"),
                    make_entry(2, "m2"),
                    make_entry(3, "m3"),
                ],
                page: Some(v1::PageInfo {
                    has_more: true,
                    next_page_token: String::new(),
                    total_count_hint: None,
                }),
                at: None,
            })
        })
        .await
        .expect("empty token pagination returns Ok");
        assert!(!broken_complete);
        let broken_cache = CachedFallbackEntries {
            revision: 7,
            rows: broken_rows,
            completed_final_page: broken_complete,
        };
        let broken_draft =
            hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&broken_cache));
        assert_eq!(broken_draft.entries_loaded_revision, None);
        assert!(!chain_edits_ready(&snap, "reviewer", &broken_draft));

        // Final page reached (!has_more), but fewer entries than policy.entry_count stays blocked.
        let (short_rows, short_complete) = collect_fallback_entry_pages(|_| async {
            Ok(v1::ListFallbackEntriesResponse {
                rows: vec![make_entry(1, "m1"), make_entry(2, "m2")],
                page: Some(v1::PageInfo {
                    has_more: false,
                    next_page_token: String::new(),
                    total_count_hint: None,
                }),
                at: None,
            })
        })
        .await
        .expect("short final page returns Ok");
        assert!(short_complete);
        assert_eq!(short_rows.len(), 2);
        let short_cache = CachedFallbackEntries {
            revision: 7,
            rows: short_rows,
            completed_final_page: short_complete,
        };
        let mut short_draft =
            hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&short_cache));
        assert_eq!(short_draft.entries_loaded_revision, None);
        assert!(!chain_edits_ready(&snap, "reviewer", &short_draft));
        assert!(!try_add_fallback_entry(&snap, "reviewer", &mut short_draft));
        let (_, short_save_entries) = build_fallback_policy_save(&snap, "Reviewer", &short_draft);
        assert!(short_save_entries.is_empty());

        // Reaching !has_more with entries.len() >= policy.entry_count unlocks chain edits.
        let mut ok_page = 0u64;
        let (full_rows, full_complete) = collect_fallback_entry_pages(|_| {
            ok_page += 1;
            let page_num = ok_page;
            async move {
                if page_num == 1 {
                    Ok(v1::ListFallbackEntriesResponse {
                        rows: vec![make_entry(1, "m1"), make_entry(2, "m2")],
                        page: Some(v1::PageInfo {
                            has_more: true,
                            next_page_token: "p2".to_owned(),
                            total_count_hint: None,
                        }),
                        at: None,
                    })
                } else {
                    Ok(v1::ListFallbackEntriesResponse {
                        rows: vec![make_entry(3, "m3")],
                        page: Some(v1::PageInfo {
                            has_more: false,
                            next_page_token: String::new(),
                            total_count_hint: None,
                        }),
                        at: None,
                    })
                }
            }
        })
        .await
        .expect("multi-page fetch succeeds");
        assert!(full_complete);
        assert_eq!(full_rows.len(), 3);
        let full_cache = CachedFallbackEntries {
            revision: 7,
            rows: full_rows,
            completed_final_page: full_complete,
        };
        let full_draft = hydrate_policy_draft_with_entries(&snap, "reviewer", Some(&full_cache));
        assert_eq!(full_draft.entries_loaded_revision, Some(7));
        assert!(chain_edits_ready(&snap, "reviewer", &full_draft));
        assert_eq!(chain_disabled_tooltip(false), "Full chain not loaded");
        assert_eq!(chain_disabled_tooltip(true), "Loading chain…");
    }

    #[test]
    fn outage_cycle_never_drops_below_minimum_delay() {
        let mut cur = None;
        for _ in 0..8 {
            cur = next_outage_secs(cur);
            if let Some(secs) = cur {
                assert!(secs >= MIN_OUTAGE_FAILOVER_SECS);
            }
        }
        assert!(PolicyDraft::default().outage_after_secs.unwrap() >= MIN_OUTAGE_FAILOVER_SECS);
    }

    #[test]
    fn account_quota_uses_real_snapshot_data_without_fabrication() {
        let mut quotas = BTreeMap::new();
        quotas.insert(
            "quota-codex-north-5h".to_owned(),
            v1::QuotaWindow {
                r#ref: None,
                account_key: "codex-north".to_owned(),
                window_key: "five_hour".to_owned(),
                used_fraction: 0.73,
                resets_at: None,
                measured_at: None,
            },
        );
        let snap = StoreSnapshot {
            quotas: Arc::new(quotas),
            ..StoreSnapshot::default()
        };
        let acct = v1::Account {
            r#ref: Some(v1::Ref {
                kind: "account".to_owned(),
                id: "codex-north".to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            harness_key: HARNESS_CODEX.to_owned(),
            label: "North".to_owned(),
            cache_rate: Some(0.91),
            ..Default::default()
        };
        let (pct, resets, cache) = account_quota_display(&snap, &acct, "codex-north");
        assert!((pct.unwrap() - 0.73).abs() < 1e-5);
        assert_eq!(resets, "—");
        assert_eq!(cache, "91%");
        assert_eq!(format_reset_delta(Some(7200), Some(0)), "2h 00m");
        assert_eq!(format_reset_delta(Some(1080), Some(0)), "18m");

        // Account with no quota window and no slots reports None (no fabricated %) and "—".
        let empty_acct = v1::Account {
            harness_key: HARNESS_CLAUDE.to_owned(),
            label: "Empty".to_owned(),
            ..Default::default()
        };
        let (pct_none, resets_none, cache_none) =
            account_quota_display(&snap, &empty_acct, "claude-empty");
        assert_eq!(pct_none, None);
        assert_eq!(resets_none, "—");
        assert_eq!(cache_none, "—");
    }

    #[test]
    fn capability_matrix_has_nine_columns_including_low_memory_reasons() {
        assert_eq!(MATRIX_COLS.len(), 9);
        assert_eq!(MATRIX_COLS[8], ("low_memory", "Low memory"));

        let mut harnesses = BTreeMap::new();
        for (key, label, adapter) in [
            ("claude", "Claude", "claude"),
            ("codex", "Codex", "codex"),
            ("opencode", "OpenCode", "opencode"),
            ("antigravity", "Antigravity", "antigravity"),
            ("local-v1", "Local /v1", "local-v1"),
            ("lab-runner", "Lab runner", "acp"),
        ] {
            harnesses.insert(
                key.to_owned(),
                v1::Harness {
                    harness_key: key.to_owned(),
                    label: label.to_owned(),
                    adapter_key: adapter.to_owned(),
                    connection: Some(v1::HarnessConnection::Connected as i32),
                    ..Default::default()
                },
            );
        }
        let snap = StoreSnapshot {
            harnesses: Arc::new(harnesses),
            ..StoreSnapshot::default()
        };
        let rows = build_matrix_rows(&snap, &HashMap::new());
        let find = |k: &str| rows.iter().find(|r| r.harness_key == k).unwrap();

        assert_eq!(find("claude").caps[8].level, CapLevel::None);
        assert!(find("claude").caps[8].reason.contains("Bun/Node"));
        assert_eq!(find("codex").caps[8].level, CapLevel::Full);
        assert!(find("codex").caps[8].reason.contains("app-server"));
        assert_eq!(find("opencode").caps[8].level, CapLevel::Full);
        assert_eq!(find("antigravity").caps[8].level, CapLevel::Full);
        assert_eq!(find("local-v1").caps[8].level, CapLevel::Full);
        assert!(find("local-v1").caps[8].reason.contains("Rust HTTP"));
        assert_eq!(find("lab-runner").caps[8].level, CapLevel::Partial);
        assert!(find("lab-runner").caps[8].reason.contains("multiplex"));

        assert_eq!(
            CapLevel::from_proto(Some(v1::CapabilitySupport::Unknown as i32)),
            CapLevel::Unverified
        );
        assert_eq!(
            CapLevel::from_proto(Some(v1::CapabilitySupport::Unavailable as i32)),
            CapLevel::None
        );
        assert_eq!(CapLevel::None.cell_color(true), theme::INK);
        assert_eq!(CapLevel::Unverified.cell_color(true), theme::INK);

        let mut disconnected_harnesses = BTreeMap::new();
        disconnected_harnesses.insert(
            "cursor".to_owned(),
            v1::Harness {
                harness_key: "cursor".to_owned(),
                label: "Cursor".to_owned(),
                adapter_key: "cursor".to_owned(),
                connection: Some(v1::HarnessConnection::Available as i32),
                ..Default::default()
            },
        );
        let disconnected_snap = StoreSnapshot {
            harnesses: Arc::new(disconnected_harnesses),
            ..StoreSnapshot::default()
        };
        let disc_rows = build_matrix_rows(&disconnected_snap, &HashMap::new());
        assert_eq!(disc_rows[0].caps[0].level, CapLevel::Unverified);
        assert_eq!(disc_rows[0].caps[0].level.label(), "Not checked yet");

        let mut cached = HashMap::new();
        cached.insert(
            "cursor".to_owned(),
            vec![v1::Capability {
                key: "streaming".to_owned(),
                support: Some(v1::CapabilitySupport::Unavailable as i32),
                reason: "harness_not_connected".to_owned(),
                ..Default::default()
            }],
        );
        let disc_cached_rows = build_matrix_rows(&disconnected_snap, &cached);
        assert_eq!(disc_cached_rows[0].caps[0].level, CapLevel::Unverified);

        let mut acp_cached = HashMap::new();
        acp_cached.insert(
            "lab-runner".to_owned(),
            vec![v1::Capability {
                key: "images".to_owned(),
                support: Some(v1::CapabilitySupport::Unknown as i32),
                reason: String::new(),
                ..Default::default()
            }],
        );
        acp_cached.insert(
            "claude".to_owned(),
            vec![v1::Capability {
                key: "low_memory".to_owned(),
                support: Some(v1::CapabilitySupport::Unavailable as i32),
                reason: "Spawns one Bun/Node CLI process per active agent.".to_owned(),
                ..Default::default()
            }],
        );
        let conn_cached_rows = build_matrix_rows(&snap, &acp_cached);
        let find_cached = |k: &str| {
            conn_cached_rows
                .iter()
                .find(|r| r.harness_key == k)
                .unwrap()
        };
        assert_eq!(
            find_cached("lab-runner").caps[2].level,
            CapLevel::Unverified
        );
        assert_eq!(find_cached("claude").caps[8].level, CapLevel::None);
    }

    #[test]
    fn scoped_delegation_efficiency_routes_all_four_usage_scopes() {
        let mut missions = BTreeMap::new();
        missions.insert(
            "m1".to_owned(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "mission".to_owned(),
                    id: "m1".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                root_id: "a-coord".to_owned(),
                ..Default::default()
            },
        );
        missions.insert(
            "m2".to_owned(),
            v1::Mission {
                r#ref: Some(v1::Ref {
                    kind: "mission".to_owned(),
                    id: "m2".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                root_id: "a-other".to_owned(),
                ..Default::default()
            },
        );
        let mut agents = BTreeMap::new();
        for (id, parent) in [("a-coord", ""), ("a-impl", "a-coord"), ("a-other", "")] {
            agents.insert(
                id.to_owned(),
                v1::Agent {
                    r#ref: Some(v1::Ref {
                        kind: "agent".to_owned(),
                        id: id.to_owned(),
                        revision: 1,
                        environment_id: ENV_LOCAL.to_owned(),
                    }),
                    parent_id: (!parent.is_empty()).then(|| parent.to_owned()),
                    ..Default::default()
                },
            );
        }
        let mut accounts = BTreeMap::new();
        accounts.insert(
            "acct-claude".to_owned(),
            v1::Account {
                r#ref: Some(v1::Ref {
                    kind: "account".to_owned(),
                    id: "acct-claude".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                harness_key: HARNESS_CLAUDE.to_owned(),
                label: "Team".to_owned(),
                ..Default::default()
            },
        );
        accounts.insert(
            "acct-codex".to_owned(),
            v1::Account {
                r#ref: Some(v1::Ref {
                    kind: "account".to_owned(),
                    id: "acct-codex".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                harness_key: HARNESS_CODEX.to_owned(),
                label: "North".to_owned(),
                ..Default::default()
            },
        );
        let mut usage_samples = BTreeMap::new();
        usage_samples.insert(
            "u1".to_owned(),
            v1::UsageSample {
                event_id: "u1".to_owned(),
                agent_id: "a-coord".to_owned(),
                account_key: "acct-claude".to_owned(),
                input_tokens: 1_000,
                output_tokens: 200,
                cost_micros: Some(500_000),
                ..Default::default()
            },
        );
        usage_samples.insert(
            "u2".to_owned(),
            v1::UsageSample {
                event_id: "u2".to_owned(),
                agent_id: "a-impl".to_owned(),
                account_key: "acct-codex".to_owned(),
                input_tokens: 2_000,
                output_tokens: 300,
                cost_micros: None,
                ..Default::default()
            },
        );
        usage_samples.insert(
            "u3".to_owned(),
            v1::UsageSample {
                event_id: "u3".to_owned(),
                agent_id: "a-other".to_owned(),
                account_key: "acct-claude".to_owned(),
                input_tokens: 4_000,
                output_tokens: 500,
                cost_micros: Some(900_000),
                ..Default::default()
            },
        );
        let snap = StoreSnapshot {
            missions: Arc::new(missions),
            agents: Arc::new(agents),
            accounts: Arc::new(accounts),
            usage_samples: Arc::new(usage_samples),
            usage_pages_complete: true,
            ..StoreSnapshot::default()
        };

        let thread_eff = scoped_delegation_efficiency(
            &snap,
            UsageScope::Thread,
            Some("a-impl"),
            Some("acct-claude"),
            HARNESS_CLAUDE,
        );
        assert_eq!(thread_eff.actual_total_tokens, 2_300);
        assert!(!thread_eff.has_cost_data);
        assert_eq!(
            format_optional_cost_micros(thread_eff.has_cost_data, thread_eff.actual_cost_micros),
            "—"
        );
        assert_eq!(thread_eff.adhoc_reviewed_count, 0);
        assert_eq!(
            format_first_pass_approval(
                "Ad-hoc",
                thread_eff.adhoc_first_pass_count,
                thread_eff.adhoc_reviewed_count,
                thread_eff.adhoc_first_pass_pct,
                thread_eff.adhoc_avg_rounds_tenths,
            ),
            "Ad-hoc: No reviews yet"
        );

        assert_eq!(
            scoped_delegation_efficiency(
                &snap,
                UsageScope::Tree,
                Some("a-impl"),
                Some("acct-claude"),
                HARNESS_CLAUDE,
            ),
            DelegationEfficiency::default(),
            "Tree renders ROI cards and never scans usage for efficiency"
        );

        let tree_eff = snap.delegation_efficiency_scoped(Some("m1"), None, None, None);
        assert_eq!(tree_eff.actual_total_tokens, 3_500);
        assert!(tree_eff.has_cost_data);
        assert!(!tree_eff.all_samples_priced);
        assert_eq!(tree_eff.priced_sample_count, 1);
        assert_eq!(tree_eff.total_sample_count, 2);
        assert_eq!(
            format_spend_metric(&tree_eff, "This thread"),
            ("—".to_owned(), "Partial pricing (1/2 samples)".to_owned())
        );
        assert_eq!(
            format_savings_metric(&tree_eff),
            ("—".to_owned(), "Partial pricing (1/2 samples)".to_owned())
        );
        assert_eq!(
            format_efficiency_recorded_cost(&tree_eff),
            "Partial pricing (1/2 samples)"
        );
        assert_eq!(format_efficiency_estimated_cost(&tree_eff), "—");

        let account_eff = scoped_delegation_efficiency(
            &snap,
            UsageScope::Account,
            Some("a-impl"),
            Some("acct-claude"),
            HARNESS_CODEX,
        );
        assert_eq!(account_eff.actual_total_tokens, 5_700);
        assert_eq!(account_eff.actual_cost_micros, 1_400_000);
        assert!(account_eff.all_samples_priced);
        assert_eq!(
            format_spend_metric(&account_eff, "This account"),
            ("$1.40".to_owned(), "This account".to_owned())
        );

        // Harness with no connected accounts must never substitute another provider's account.
        assert_eq!(
            resolve_selected_account_key(&snap, "lab-runner", None),
            None
        );
        assert_eq!(
            resolve_selected_account_key(&snap, "lab-runner", Some("acct-claude")),
            None
        );
        let empty_acct_eff = scoped_delegation_efficiency(
            &snap,
            UsageScope::Account,
            Some("a-impl"),
            None,
            "lab-runner",
        );
        assert_eq!(empty_acct_eff, DelegationEfficiency::default());

        let provider_eff = scoped_delegation_efficiency(
            &snap,
            UsageScope::Provider,
            Some("a-impl"),
            Some("acct-claude"),
            HARNESS_CODEX,
        );
        assert_eq!(provider_eff.actual_total_tokens, 2_300);
        assert!(!provider_eff.has_cost_data);
    }

    #[test]
    fn usage_formatting_helpers_are_clean() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(850), "850");
        assert_eq!(format_tokens(62_400), "62.4K");
        assert_eq!(format_tokens(112_000), "112K");
        assert_eq!(format_tokens(1_240_000), "1.24M");
        assert_eq!(format_cost_micros(8_420_000), "$8.42");
        assert_eq!(format_cost_micros(24_900_000), "$24.90");
        assert_eq!(format_optional_cost_micros(false, 0), "—");
        assert_eq!(format_optional_cost_micros(true, 8_420_000), "$8.42");
        assert_eq!(format_tenths(12), "1.2");
        // Exact numerator is used directly instead of reconstructing from rounded %.
        assert_eq!(
            format_first_pass_approval("Planned", 1, 3, 33, 17),
            "Planned: 1/3 (33%) · 1.7 avg rounds"
        );
        assert_eq!(
            format_first_pass_approval("Planned", 1, 300, 0, 20),
            "Planned: 1/300 (0%) · 2.0 avg rounds"
        );
        assert_eq!(
            format_first_pass_approval("Planned", 2, 7, 29, 13),
            "Planned: 2/7 (29%) · 1.3 avg rounds"
        );
        assert_eq!(
            format_first_pass_approval("Planned", 0, 0, 0, 0),
            "Planned: No reviews yet"
        );
        assert_eq!(
            format_first_pass_approval("Ad-hoc", 0, 0, 0, 0),
            "Ad-hoc: No reviews yet"
        );
        assert_eq!(format_spec_decisions_summary(0, 1), "0 resolved · 1 open");
        assert_eq!(format_spec_decisions_summary(2, 0), "2 resolved · 0 open");
        assert_eq!(
            format_verified_lanes_and_locks(2, 0),
            "2 passing lane gates · 0 file-lock collisions"
        );
        assert_eq!(
            format_verified_lanes_and_locks(1, 1),
            "1 passing lane gate · 1 file-lock collision"
        );
        assert_eq!(usage_scope_label(UsageScope::Thread), "This agent");
        assert_eq!(usage_scope_label(UsageScope::Tree), "This thread");
        assert_eq!(usage_scope_label(UsageScope::Account), "This account");
        assert_eq!(usage_scope_label(UsageScope::Provider), "This provider");
    }

    fn populated_roi() -> v1::MissionRoiSummary {
        v1::MissionRoiSummary {
            observed_cost_micros: 56_450_000,
            coordinator_cost_micros: 8_180_000,
            routing_savings_micros: 17_830_000,
            paired_cost_micros: 56_450_000,
            context_counterfactual_low_micros: 60_000_000,
            context_counterfactual_mid_micros: 75_000_000,
            context_counterfactual_high_micros: 90_000_000,
            compactions_observed: 0,
            compactions_avoided_200k: 22,
            spec_catches: 3,
            spec_spend_micros: 520_000,
            repo_median_fix_round_micros: Some(3_510_000),
            repo_fix_round_sample_count: 7,
            paired_delta_review_savings_pct: Some(31.5),
            file_lock_conflicts_prevented: 4,
            stratified_first_pass_approve: vec![
                v1::StratifiedApprovalBucket {
                    bucket_key: "4-10".to_owned(),
                    planned_sample_count: 12,
                    planned_first_pass_approves: 9,
                    adhoc_sample_count: 3,
                    adhoc_first_pass_approves: 1,
                },
                v1::StratifiedApprovalBucket {
                    bucket_key: "1-3".to_owned(),
                    planned_sample_count: 4,
                    planned_first_pass_approves: 4,
                    adhoc_sample_count: 2,
                    adhoc_first_pass_approves: 0,
                },
            ],
            ..Default::default()
        }
    }

    fn populated_usage() -> UsageBreakdown {
        UsageBreakdown {
            cache_read: 145_000_000,
            cache_write_5m: 2_000_000,
            cache_write_1h: 1_000_000,
            uncached: 3_100_000,
            output: 1_900_000,
        }
    }

    #[test]
    fn roi_cards_render_four_honest_cards_from_populated_summary() {
        let cards = roi_cards(Some(&populated_roi()), &populated_usage(), false);
        assert_eq!(
            cards.each_ref().map(|c| c.label),
            ["Tokens", "Spend", "Saved by routing", "Context and specs",]
        );
        assert_eq!(cards[0].value, "151.10M in · 1.90M out");
        assert_eq!(cards[0].sub, ["96% cached · 0 compactions observed"]);
        assert_eq!(cards[1].value, "$56.45");
        assert_eq!(cards[1].sub, ["Coordinator $8.18 (14%), agents $48.27"]);
        assert_eq!(cards[2].value, "$17.83 saved (24%)");
        assert_eq!(
            cards[2].sub,
            ["Compared with using the main model for everything"]
        );
        assert_eq!(cards[3].value, "3 spec catches ($0.52)");
        assert_eq!(
            cards[3].sub,
            [
                "22 compactions avoided (estimate)",
                "One long thread would cost 33% more (estimate)",
                "Median fix-round cost: $3.51 (7 measured)",
            ]
        );
    }

    #[test]
    fn roi_cards_show_dash_for_missing_empty_and_single_model_data() {
        let no_data = ["—"; 4];
        for cards in [
            roi_cards(None, &UsageBreakdown::default(), false),
            roi_cards(
                Some(&v1::MissionRoiSummary::default()),
                &UsageBreakdown::default(),
                false,
            ),
        ] {
            assert_eq!(cards.each_ref().map(|c| c.value.as_str()), no_data);
        }

        let mut single_model = populated_roi();
        single_model.routing_savings_micros = 0;
        single_model.context_counterfactual_low_micros = 0;
        single_model.context_counterfactual_mid_micros = 0;
        single_model.context_counterfactual_high_micros = 0;
        single_model.compactions_avoided_200k = 0;
        let cards = roi_cards(Some(&single_model), &populated_usage(), false);
        assert_eq!(cards[1].value, "$56.45");
        assert_eq!(cards[2].value, "—");
        assert_eq!(
            cards[3].sub,
            ["Median fix-round cost: $3.51 (7 measured)"],
            "values without data are omitted"
        );
        let drawer = roi_drawer(Some(&single_model));
        assert!(drawer.counterfactuals.iter().all(|(_, v)| v == "—"));
    }

    fn savings_value(
        summary: &v1::MissionRoiSummary,
        usage: &UsageBreakdown,
        partial: bool,
    ) -> String {
        roi_cards(Some(summary), usage, partial)[2].value.clone()
    }

    #[test]
    fn routing_savings_percent_divides_by_the_paired_root_cost() {
        // $17.83 saved against $56.45 paired spend: the same calls on the root model would cost $74.28.
        assert_eq!(
            savings_value(&populated_roi(), &populated_usage(), false),
            "$17.83 saved (24%)"
        );
        let mut costlier = populated_roi();
        costlier.observed_cost_micros = 25_000_000;
        costlier.paired_cost_micros = 25_000_000;
        costlier.routing_savings_micros = -5_000_000;
        assert_eq!(
            savings_value(&costlier, &populated_usage(), false),
            "$5.00 more (25%)"
        );
        let mut unpaired = populated_roi();
        unpaired.observed_cost_micros = 120_000_000;
        assert_eq!(
            savings_value(&unpaired, &populated_usage(), false),
            "$17.83 saved (24%)",
            "spend without a root-model price stays out of the denominator"
        );
        let mut zero = populated_roi();
        zero.routing_savings_micros = 0;
        assert_eq!(savings_value(&zero, &populated_usage(), false), "—");
    }

    #[test]
    fn routing_savings_percent_ignores_client_usage_paging() {
        assert_eq!(
            savings_value(&populated_roi(), &UsageBreakdown::default(), true),
            savings_value(&populated_roi(), &populated_usage(), false),
        );
    }

    #[test]
    fn roi_cards_label_partial_usage_on_the_token_and_spend_cards() {
        let partial = roi_cards(Some(&populated_roi()), &populated_usage(), true);
        assert_eq!(
            partial[0].sub.last().map(String::as_str),
            Some("This thread, still loading")
        );
        assert_eq!(
            partial[1].sub.last().map(String::as_str),
            Some("This thread, still loading")
        );
        let complete = roi_cards(Some(&populated_roi()), &populated_usage(), false);
        assert_eq!(complete[0].sub.len(), 1);
        assert_eq!(complete[1].sub.len(), 1);
        let no_usage = roi_cards(None, &UsageBreakdown::default(), true);
        assert!(
            no_usage
                .iter()
                .all(|c| c.sub.iter().all(|l| !l.contains("still loading")))
        );
    }

    fn roi_snapshot() -> StoreSnapshot {
        let mut snap = StoreSnapshot::default();
        Arc::make_mut(&mut snap.missions).insert(
            "m1".to_owned(),
            v1::Mission {
                root_id: "a1".to_owned(),
                ..Default::default()
            },
        );
        Arc::make_mut(&mut snap.agents).insert("a1".to_owned(), v1::Agent::default());
        Arc::make_mut(&mut snap.plan_nodes).insert("n1".to_owned(), v1::PlanNode::default());
        Arc::make_mut(&mut snap.prs).insert("p1".to_owned(), v1::PullRequest::default());
        snap
    }

    #[test]
    fn roi_fingerprint_moves_with_usage_review_and_guardrail_inputs_only() {
        let base = roi_snapshot();
        let before = roi_fingerprint(&base, "m1");
        assert_eq!(before, roi_fingerprint(&base.clone(), "m1"));
        let moved = |mutate: &dyn Fn(&mut StoreSnapshot)| {
            let mut next = base.clone();
            mutate(&mut next);
            roi_fingerprint(&next, "m1") != before
        };
        assert!(moved(&|s| {
            Arc::make_mut(&mut s.usage_samples).insert("u1".to_owned(), v1::UsageSample::default());
        }));
        assert!(moved(&|s| {
            Arc::make_mut(&mut s.plan_nodes)
                .get_mut("n1")
                .unwrap()
                .review_count += 1;
        }));
        assert!(moved(&|s| {
            Arc::make_mut(&mut s.findings).insert("f1".to_owned(), v1::Finding::default());
        }));
        assert!(moved(&|s| {
            Arc::make_mut(&mut s.receipts).insert("r1".to_owned(), v1::Receipt::default());
        }));
        assert!(moved(&|s| {
            Arc::make_mut(&mut s.prs).get_mut("p1").unwrap().r#ref = Some(v1::Ref {
                revision: 7,
                ..Default::default()
            });
        }));
        assert!(moved(&|s| {
            Arc::make_mut(&mut s.missions).get_mut("m1").unwrap().r#ref = Some(v1::Ref {
                revision: 2,
                ..Default::default()
            });
        }));
        assert!(moved(&|s| s.usage_pages_complete = true));
        let usage_at = |revision| v1::UsageSample {
            r#ref: Some(v1::Ref {
                revision,
                ..Default::default()
            }),
            agent_id: "a1".to_owned(),
            ..Default::default()
        };
        let mut with_usage = base.clone();
        Arc::make_mut(&mut with_usage.usage_samples).insert("u0".to_owned(), usage_at(1));
        let mut edited = with_usage.clone();
        Arc::make_mut(&mut edited.usage_samples).insert("u0".to_owned(), usage_at(2));
        assert_ne!(
            roi_fingerprint(&with_usage, "m1"),
            roi_fingerprint(&edited, "m1"),
            "a same-count usage edit must move the fingerprint"
        );
        assert!(!moved(&|s| {
            s.revision += 5;
            Arc::make_mut(&mut s.transcript).insert("t1".to_owned(), v1::TranscriptItem::default());
        }));
    }

    #[test]
    fn usage_breakdown_is_memoized_on_the_fingerprint_not_the_store_revision() {
        let mission = "m1";
        let sample = |output| v1::UsageSample {
            agent_id: "a1".to_owned(),
            output_tokens: output,
            ..Default::default()
        };
        let mut snap = roi_snapshot();
        snap.revision = 1;
        Arc::make_mut(&mut snap.usage_samples).insert("u1".to_owned(), sample(5));
        let (fingerprint, first) = cached_roi_inputs(&snap, mission);
        assert_eq!(first.output, 5);

        let mut unrelated = snap.clone();
        unrelated.revision = 2;
        Arc::make_mut(&mut unrelated.usage_samples)
            .get_mut("u1")
            .unwrap()
            .output_tokens = 999;
        assert_eq!(
            cached_roi_inputs(&unrelated, mission),
            (fingerprint, first),
            "an unrelated revision must reuse the memo instead of rescanning usage"
        );

        let mut changed = unrelated.clone();
        changed.revision = 3;
        Arc::make_mut(&mut changed.usage_samples).insert("u2".to_owned(), sample(1));
        let (next_fingerprint, rescanned) = cached_roi_inputs(&changed, mission);
        assert_ne!(next_fingerprint, fingerprint);
        assert_eq!(rescanned.output, 1_000);
    }

    #[test]
    fn roi_fetch_retries_a_failure_on_backoff_not_per_frame() {
        let t0 = Instant::now();
        let fp = RoiFingerprint(1);
        let secs = Duration::from_secs;
        assert_eq!(roi_fetch_due(None, "m1", fp, t0), Some(0));
        let mut slot = Some(RoiFetch {
            mission_id: "m1".to_owned(),
            fingerprint: fp,
            phase: RoiFetchPhase::InFlight,
        });
        assert_eq!(roi_fetch_due(slot.as_ref(), "m1", fp, t0 + secs(600)), None);

        assert_eq!(
            roi_fetch_settled(&mut slot, "m1", fp, Some(0), t0),
            Some(secs(2))
        );
        for frame in [0, 1, 1999] {
            assert_eq!(
                roi_fetch_due(slot.as_ref(), "m1", fp, t0 + Duration::from_millis(frame)),
                None,
                "frame at +{frame}ms must not refetch"
            );
        }
        assert_eq!(
            roi_fetch_due(slot.as_ref(), "m1", fp, t0 + secs(2)),
            Some(1)
        );

        let delays: Vec<u64> = (1..=8).map(|n| roi_retry_delay(n).as_secs()).collect();
        assert_eq!(delays, [2, 4, 8, 16, 32, 60, 60, 60]);

        assert_eq!(
            roi_fetch_due(slot.as_ref(), "m1", RoiFingerprint(2), t0),
            Some(0)
        );
        assert_eq!(roi_fetch_due(slot.as_ref(), "m2", fp, t0), Some(0));

        slot = Some(RoiFetch {
            mission_id: "m1".to_owned(),
            fingerprint: RoiFingerprint(2),
            phase: RoiFetchPhase::InFlight,
        });
        assert_eq!(
            roi_fetch_settled(&mut slot, "m1", fp, Some(3), t0),
            None,
            "stale completion"
        );
        assert_eq!(
            slot.as_ref().map(|f| f.phase),
            Some(RoiFetchPhase::InFlight)
        );
        assert_eq!(
            roi_fetch_settled(&mut slot, "m1", RoiFingerprint(2), None, t0),
            None
        );
        assert_eq!(slot.as_ref().map(|f| f.phase), Some(RoiFetchPhase::Done));
        assert_eq!(
            roi_fetch_due(slot.as_ref(), "m1", RoiFingerprint(2), t0 + secs(3_600)),
            None
        );
    }

    #[test]
    fn roi_drawer_shows_counterfactual_range_and_gates_strata_on_sample_size() {
        let drawer = roi_drawer(Some(&populated_roi()));
        assert_eq!(
            drawer.counterfactuals,
            [
                ("Compacting at 200K tokens (low)", "$60.00".to_owned()),
                ("Growing to 367K tokens (middle)", "$75.00".to_owned()),
                ("Using a 1M window (high)", "$90.00".to_owned()),
            ]
        );
        let lookup = |label: &str| {
            drawer
                .guardrails
                .iter()
                .find(|(l, _)| l == label)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(
            lookup("Saved by reviewing only changes"),
            Some("31.5% (paired)")
        );
        assert_eq!(lookup("File conflicts prevented"), Some("4"));
        assert_eq!(
            lookup("Approved on first review, 4-10 files"),
            Some("Planned 9/12, ad-hoc —")
        );
        assert_eq!(lookup("Approved on first review, 1-3 files"), None);

        let empty = roi_drawer(None);
        assert_eq!(
            lookup_in(&empty, "Approved on first review"),
            Some("— (needs n ≥ 10 per side)")
        );
        assert!(empty.guardrails.iter().all(|(_, v)| v.starts_with('—')));
    }

    fn lookup_in<'a>(drawer: &'a RoiDrawer, label: &str) -> Option<&'a str> {
        drawer
            .guardrails
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn usage_breakdown_splits_cache_writes_into_5m_and_1h_segments() {
        let segments = populated_usage().segments();
        assert_eq!(
            segments.iter().map(|s| s.label).collect::<Vec<_>>(),
            [
                "Cache read",
                "Cache write 5m",
                "Cache write 1h",
                "Uncached",
                "Output"
            ]
        );
        let total_frac: f32 = segments.iter().map(|s| s.frac).sum();
        assert!((total_frac - 1.0).abs() < 1e-4);
        assert_eq!(segments[1].tokens, 2_000_000);
        assert_eq!(segments[2].tokens, 1_000_000);
        assert!(
            UsageBreakdown::default()
                .segments()
                .iter()
                .all(|s| s.frac == 0.0)
        );
    }

    #[test]
    fn mission_usage_breakdown_sums_only_the_active_mission_samples() {
        let mut snap = StoreSnapshot::default();
        let mission = |root: &str| v1::Mission {
            root_id: root.to_owned(),
            ..Default::default()
        };
        Arc::make_mut(&mut snap.missions).insert("m1".to_owned(), mission("a1"));
        Arc::make_mut(&mut snap.missions).insert("m2".to_owned(), mission("a2"));
        for id in ["a1", "a2"] {
            Arc::make_mut(&mut snap.agents).insert(
                id.to_owned(),
                v1::Agent {
                    ..Default::default()
                },
            );
        }
        let sample = |agent: &str| v1::UsageSample {
            agent_id: agent.to_owned(),
            input_tokens: 10,
            output_tokens: 5,
            cached_tokens: 100,
            cache_write_5m_tokens: 7,
            cache_write_1h_tokens: 3,
            ..Default::default()
        };
        Arc::make_mut(&mut snap.usage_samples).insert("u1".to_owned(), sample("a1"));
        Arc::make_mut(&mut snap.usage_samples).insert("u2".to_owned(), sample("a2"));
        assert_eq!(
            mission_usage_breakdown(&snap, "m1"),
            UsageBreakdown {
                cache_read: 100,
                cache_write_5m: 7,
                cache_write_1h: 3,
                uncached: 10,
                output: 5,
            }
        );
        assert_eq!(
            mission_usage_breakdown(&snap, "missing"),
            UsageBreakdown::default()
        );
    }

    #[test]
    fn non_tree_scopes_keep_existing_four_metrics() {
        let eff = DelegationEfficiency {
            actual_total_tokens: 1_000,
            actual_cached_tokens: 250,
            active_agent_count: 2,
            ..Default::default()
        };
        let cards = scoped_usage_metrics(&eff, "This agent");
        assert_eq!(
            cards.each_ref().map(|c| c.label),
            [
                "Tokens",
                "Prompt cache",
                "Spend",
                "Saved by delegating (estimate)"
            ]
        );
        assert_eq!(cards[0].value, "1.0K total");
        assert_eq!(cards[0].sub, ["2 agents"]);
        assert_eq!(cards[1].value, "25% cached");
        assert_eq!(cards[2].value, "—");
    }
}
