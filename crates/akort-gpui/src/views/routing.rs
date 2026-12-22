//! Routing & Accounts: pools, 9-column capability matrix, registry, roles/fallback, usage and MCP.

use std::collections::{HashMap, HashSet};
use std::path::Component;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use akort_client::shadow::atlas::{
    ACCOUNT_NORTH, AGENT_EVENTS, AGENT_MAP_VIEW, ENV_LOCAL, HARNESS_ANTIGRAVITY, HARNESS_CLAUDE,
    HARNESS_CODEX, HARNESS_LOCAL_V1,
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
use crate::layout::{LayoutRects, MANAGEMENT_LIST_W};
use crate::session::{
    DesktopSession, ManagementView, PanelTab, ReceiptOutcome, RoutingTab, classify_receipt,
};
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme::{self, Token};
use crate::v1;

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
enum RegistryFilter {
    All,
    Official,
    Community,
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
    Overview,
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
    registry_filter: RegistryFilter,
    acp_test_status: Option<String>,
    selected_role: String,
    guidelines_scope: GuidelinesScope,
    role_drafts: HashMap<String, PolicyDraft>,
    fallback_entries_cache: HashMap<String, CachedFallbackEntries>,
    fallback_entries_fetching: HashSet<(String, u64)>,
    pool_sticky_cache: bool,
    pool_keep_brief_rate_limit: bool,
    pool_exhaust_tier1: bool,
    dev_sim_open: bool,
    usage_scope: UsageScope,
    mcp_servers_cache: HashMap<EntityId, CachedMcpServers>,
    pi_enabled: bool,
    roi_fetch: Option<RoiFetch>,
    roi_drawer_open: bool,
    roi_fingerprint_cache: Option<(String, u64, RoiFingerprint)>,
    usage_breakdown_cache: Option<(String, RoiFingerprint, UsageBreakdown)>,
    add_source_panel_open: bool,
    add_source_kind: v1::AccountSourceKind,
    add_source_harness: String,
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
            registry_filter: RegistryFilter::All,
            acp_test_status: None,
            selected_role: "Implementer".to_owned(),
            guidelines_scope: GuidelinesScope::Repository,
            role_drafts: HashMap::new(),
            fallback_entries_cache: HashMap::new(),
            fallback_entries_fetching: HashSet::new(),
            pool_sticky_cache: true,
            pool_keep_brief_rate_limit: true,
            pool_exhaust_tier1: true,
            dev_sim_open: false,
            usage_scope: UsageScope::Tree,
            mcp_servers_cache: HashMap::new(),
            pi_enabled: false,
            roi_fetch: None,
            roi_drawer_open: false,
            roi_fingerprint_cache: None,
            usage_breakdown_cache: None,
            add_source_panel_open: false,
            add_source_kind: v1::AccountSourceKind::Local,
            add_source_harness: HARNESS_CLAUDE.to_owned(),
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
    let mut st = ui_state().lock();
    st.selected_harness = harness_key.to_owned();
    st.add_source_harness = harness_key.to_owned();
}

pub fn set_add_source_panel_open(open: bool) {
    let mut st = ui_state().lock();
    st.add_source_panel_open = open;
    if open {
        st.add_source_harness = st.selected_harness.clone();
    }
}

const ACCOUNT_PROVIDERS: [&str; 5] = ["claude", "codex", "antigravity", "opencode", "local_v1"];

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
    if !ACCOUNT_PROVIDERS.contains(&harness_key.as_str()) {
        return Err(format!(
            "Harness key must be one of {}.",
            ACCOUNT_PROVIDERS.join(", ")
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
            Self::Full => "Full",
            Self::Partial => "Partial",
            Self::None => "None",
            Self::Unverified => "Unverified",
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
        return "Unverified — connect harness to probe capabilities.".to_owned();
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
        CapLevel::Unverified => "Unverified — connect harness to probe capabilities.".to_owned(),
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

/// Fills the management area: `layout.management_list` + `layout.management_detail` (a sheet in portrait).
pub fn render_routing(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let tab = match session.active_management {
        Some(ManagementView::Routing(t)) => t,
        _ => RoutingTab::Pools,
    };
    let bump = layout.type_bump;
    let show_master =
        layout.management_list.is_some() && !matches!(tab, RoutingTab::Matrix | RoutingTab::Roles);

    let header = render_header(tab, bump, cx);
    let detail = match tab {
        RoutingTab::Pools => render_pools(session, bump, cx),
        RoutingTab::Matrix => render_matrix(session, bump, cx),
        RoutingTab::Registry => render_registry(bump, cx),
        RoutingTab::Roles => render_roles(session, bump, cx),
        RoutingTab::Usage => render_usage(session, bump, cx),
        RoutingTab::Mcp => render_mcp(session, bump, cx),
    };

    let mut body = div().flex().flex_row().flex_1().min_h_0().w_full();
    if show_master {
        body = body.child(render_master_list(bump, cx));
    }
    body = body.child(
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme::BG)
            .child(detail),
    );

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .child(header)
        .child(body)
        .into_any_element()
}

fn icon_button(
    id: impl Into<gpui::ElementId>,
    icon_name: &'static str,
    tooltip: &'static str,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .h(px(24.0))
        .px(px(7.0))
        .rounded(px(7.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .cursor_pointer()
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .tooltip(components::text_tooltip(tooltip))
        .child(components::icon(icon_name, 12.0, theme::BODY))
}

fn disabled_icon_button(
    id: impl Into<gpui::ElementId>,
    icon_name: &'static str,
    tooltip: &'static str,
) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .h(px(24.0))
        .px(px(7.0))
        .rounded(px(7.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .cursor_not_allowed()
        .tooltip(components::text_tooltip(tooltip))
        .child(components::icon(icon_name, 12.0, theme::DISABLED))
}

fn render_header(tab: RoutingTab, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let tabs: [(RoutingTab, &'static str); 6] = [
        (RoutingTab::Pools, "Account pools"),
        (RoutingTab::Matrix, "Capabilities"),
        (RoutingTab::Roles, "Roles & guidelines"),
        (RoutingTab::Usage, "Usage"),
        (RoutingTab::Mcp, "MCP servers"),
        (RoutingTab::Registry, "Registry"),
    ];

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(48.0))
        .px(px(16.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(18.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::icon("sliders-horizontal", 16.0, theme::INK))
                        .child(
                            components::text(18.0 + bump, theme::INK, "Routing & Accounts")
                                .font_weight(FontWeight::SEMIBOLD),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .children(tabs.into_iter().map(|(target, label)| {
                            let active = tab == target;
                            let btn = div()
                                .id(SharedString::from(format!("routing-tab-{label}")))
                                .flex()
                                .items_center()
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
                                .child(label)
                                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                    s.open_management(Some(ManagementView::Routing(target)), cx);
                                }));
                            if active {
                                btn.bg(theme::RAISED)
                            } else {
                                btn.hover(|s| s.text_color(theme::BODY))
                            }
                        })),
                ),
        )
        .child(
            components::secondary_button("routing-close", "Close")
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.open_management(None, cx))),
        )
}

fn render_master_list(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let (selected, show_all, pi_enabled) = {
        let st = ui_state().lock();
        (
            st.selected_harness.clone(),
            st.show_all_available,
            st.pi_enabled,
        )
    };

    let connected: [(&str, &str, &str); 7] = [
        (HARNESS_CLAUDE, "Claude", "3/5"),
        (HARNESS_CODEX, "Codex", "2/3"),
        ("opencode", "OpenCode", "2/2"),
        (HARNESS_ANTIGRAVITY, "Antigravity", "1/1"),
        ("lab-runner", "Lab runner ACP", "1/1"),
        ("docs-bot", "Docs bot ACP", "1/1"),
        (HARNESS_LOCAL_V1, "Local /v1 [vLLM]", "3/4 slots"),
    ];
    let available: [(&str, &str); 9] = [
        ("cursor", "Cursor"),
        ("grok", "Grok"),
        ("kiro", "Kiro"),
        ("muse-code", "Muse Code"),
        ("sample-01", "Sample adapter 01"),
        ("sample-02", "Sample adapter 02"),
        ("sample-03", "Sample adapter 03"),
        ("sample-04", "Sample adapter 04"),
        ("sample-05", "Sample adapter 05"),
    ];
    let visible_available = if show_all { 9 } else { 4 };

    let mut list = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .py(px(8.0))
        .gap(px(2.0))
        .child(
            components::section_label("CONNECTED · 7")
                .px(px(14.0))
                .py(px(4.0)),
        );

    for (key, label, stat) in connected {
        let active = selected == key;
        let key_owned = key.to_owned();
        let row = div()
            .id(SharedString::from(format!("master-{key}")))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .h(px(40.0))
            .mx(px(8.0))
            .px(px(10.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(if active { theme::RAISED } else { theme::NAV })
            .border_1()
            .border_color(if active { theme::CARD_EDGE } else { theme::NAV })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().size(px(6.0)).rounded_full().bg(theme::RUNNING_DOT))
                    .child(
                        components::text(
                            theme::size::CHROME + bump,
                            if active { theme::INK } else { theme::BODY },
                            label,
                        )
                        .font_weight(if active {
                            FontWeight::MEDIUM
                        } else {
                            FontWeight::NORMAL
                        }),
                    ),
            )
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::MUTED,
                stat,
            ))
            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                let mut st = ui_state().lock();
                st.selected_harness = key_owned.clone();
                st.pools_show_all_pins = false;
                st.force_migrate_target = None;
                cx.notify();
            }));
        list = list.child(row);
    }

    list = list.child(
        components::section_label("AVAILABLE · 9")
            .px(px(14.0))
            .pt(px(10.0))
            .pb(px(4.0)),
    );

    for (key, label) in available.into_iter().take(visible_available) {
        let key_owned = key.to_owned();
        list = list.child(
            div()
                .id(SharedString::from(format!("master-avail-{key}")))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(40.0))
                .mx(px(8.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme::PANEL))
                .child(components::text(
                    theme::size::CHROME + bump,
                    theme::MUTED,
                    label,
                ))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::TERTIARY,
                    "Add",
                ))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    ui_state().lock().selected_harness = key_owned.clone();
                    s.open_management(Some(ManagementView::Routing(RoutingTab::Registry)), cx);
                })),
        );
    }

    list = list.child(
        div()
            .id("master-show-all-available")
            .flex()
            .items_center()
            .h(px(30.0))
            .mx(px(8.0))
            .px(px(10.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .hover(|s| s.bg(theme::PANEL))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::ACCENT,
                if show_all { "Show fewer" } else { "Show all 9" },
            ))
            .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                let mut st = ui_state().lock();
                st.show_all_available = !st.show_all_available;
                cx.notify();
            })),
    );

    list = list
        .child(
            components::section_label("DISABLED · 1")
                .px(px(14.0))
                .pt(px(10.0))
                .pb(px(4.0)),
        )
        .child(
            div()
                .id("master-disabled-pi")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(40.0))
                .mx(px(8.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::text(
                            theme::size::CHROME + bump,
                            theme::DISABLED,
                            "Pi",
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::DISABLED,
                            if pi_enabled { "On" } else { "Off" },
                        )),
                )
                .child(
                    components::secondary_button(
                        "pi-toggle",
                        if pi_enabled { "Turn off" } else { "Turn on" },
                    )
                    .h(px(24.0))
                    .px(px(8.0))
                    .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                        let mut st = ui_state().lock();
                        st.pi_enabled = !st.pi_enabled;
                        cx.notify();
                    })),
                ),
        );

    div()
        .flex()
        .flex_col()
        .flex_none()
        .w(px(MANAGEMENT_LIST_W))
        .h_full()
        .bg(theme::NAV)
        .border_r_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .items_center()
                .flex_none()
                .h(px(36.0))
                .m(px(8.0))
                .px(px(10.0))
                .rounded(px(7.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::TERTIARY,
                    "Search 17 harnesses",
                )),
        )
        .child(list)
        .child(
            div()
                .flex_none()
                .p(px(10.0))
                .border_t_1()
                .border_color(theme::HAIRLINE)
                .child(
                    components::secondary_button("add-harness-footer", "Add harness / Custom ACP")
                        .w_full()
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.open_management(
                                Some(ManagementView::Routing(RoutingTab::Registry)),
                                cx,
                            );
                        })),
                ),
        )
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
    match build_new_account_source(&draft, next_priority) {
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

fn render_add_source_panel(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let session_id = cx.entity_id();
    let (kind, harness, submission_state) = {
        let st = ui_state().lock();
        (
            st.add_source_kind,
            st.add_source_harness.clone(),
            st.add_source_submissions
                .get(&session_id)
                .map(|entry| entry.state.clone())
                .unwrap_or_default(),
        )
    };
    let id_input = add_source_input(
        ADD_SOURCE_ID_KEY,
        "Source ID (e.g. claude-local)",
        |st| &mut st.add_source_id,
        cx,
    );
    let label_input = add_source_input(
        ADD_SOURCE_LABEL_KEY,
        "Label (e.g. Claude Team)",
        |st| &mut st.add_source_label,
        cx,
    );
    let upstream_input = add_source_input(
        ADD_SOURCE_UPSTREAM_KEY,
        "Upstream identity (e.g. team@example)",
        |st| &mut st.add_source_upstream,
        cx,
    );
    let endpoint_placeholder = match kind {
        v1::AccountSourceKind::Local => "<state_dir>/accounts/<provider>/<source_id>",
        _ => "https://proxy.example",
    };
    let endpoint_input = add_source_input(
        ADD_SOURCE_ENDPOINT_KEY,
        endpoint_placeholder,
        |st| &mut st.add_source_endpoint,
        cx,
    );
    let secret_input = add_source_input(
        ADD_SOURCE_SECRET_KEY,
        "keychain: or vault: reference (never a raw token)",
        |st| &mut st.add_source_secret_ref,
        cx,
    );

    let kind_pill = |target: v1::AccountSourceKind, label: &'static str| {
        div()
            .id(SharedString::from(format!("add-source-kind-{label}")))
            .cursor_pointer()
            .child(components::pill_chip(label, kind == target))
            .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                ui_state().lock().add_source_kind = target;
                cx.notify();
            }))
    };

    let harness_pills = ["claude", "codex", "antigravity", "opencode", "local_v1"]
        .into_iter()
        .map(|key| {
            let active = harness == key;
            let label = match key {
                "local_v1" => "Local /v1",
                other => other,
            };
            div()
                .id(SharedString::from(format!("add-source-harness-{key}")))
                .cursor_pointer()
                .child(components::pill_chip(label, active))
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().add_source_harness = key.to_owned();
                    cx.notify();
                }))
        });

    let secret_scheme = ui_state().lock().add_source_secret_scheme.clone();
    let scheme_pills = [("keychain", "Keychain"), ("vault", "Vault")]
        .into_iter()
        .map(|(key, label)| {
            let active = secret_scheme.as_deref() == Some(key);
            div()
                .id(SharedString::from(format!("add-source-scheme-{key}")))
                .cursor_pointer()
                .child(components::pill_chip(label, active))
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    let mut st = ui_state().lock();
                    st.add_source_secret_scheme =
                        if st.add_source_secret_scheme.as_deref() == Some(key) {
                            None
                        } else {
                            Some(key.to_owned())
                        };
                    cx.notify();
                }))
        });

    let input_box = |label: &'static str, input: Entity<TextInput>| {
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .flex_1()
            .min_w_0()
            .child(components::section_label(label))
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(30.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .bg(theme::RAISED)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .child(input),
            )
    };

    let endpoint_label = match kind {
        v1::AccountSourceKind::Local => "ISOLATED HOME PATH",
        v1::AccountSourceKind::Cliproxy | v1::AccountSourceKind::Custom => "BASE URL",
    };

    let next_priority = session
        .snapshot
        .account_sources_for_harness(&harness)
        .iter()
        .map(|src| src.priority)
        .max()
        .map_or(0, |p| p.saturating_add(1));

    let mut panel = div()
        .mx(px(20.0))
        .mt(px(12.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("ADD ACCOUNT SOURCE"))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "Credentials are keychain: or vault: references only.",
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::section_label("KIND").w(px(44.0)))
                .child(kind_pill(v1::AccountSourceKind::Local, "Local"))
                .child(kind_pill(v1::AccountSourceKind::Cliproxy, "CLIProxy"))
                .child(kind_pill(
                    v1::AccountSourceKind::Custom,
                    "Custom / Local /v1",
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::section_label("HARNESS").w(px(60.0)))
                .children(harness_pills),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(10.0))
                .child(input_box("SOURCE ID", id_input))
                .child(input_box("LABEL", label_input)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(10.0))
                .child(input_box("UPSTREAM IDENTITY", upstream_input))
                .child(input_box(endpoint_label, endpoint_input)),
        );

    if kind != v1::AccountSourceKind::Local {
        panel = panel.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(components::section_label("SECRET SCHEME"))
                        .children(scheme_pills),
                )
                .child(input_box("SECRET REFERENCE", secret_input)),
        );
    }

    let is_submitting = matches!(submission_state, AddSourceSubmissionState::Pending { .. });
    match submission_state {
        AddSourceSubmissionState::Idle => {}
        AddSourceSubmissionState::Pending { source_id, .. } => {
            panel = panel.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .bg(theme::STATUS_WARN)
                    .border_1()
                    .border_color(theme::RECONNECT)
                    .child(components::icon("arrow-up", 13.0, theme::RECONNECT))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::RECONNECT,
                        format!("Submitting source {source_id} — awaiting daemon confirmation"),
                    )),
            );
        }
        AddSourceSubmissionState::Succeeded {
            source_id,
            harness_key,
            kind: added_kind,
            message,
        } => {
            let mut banner = div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(6.0))
                .bg(theme::STATUS_POSITIVE)
                .border_1()
                .border_color(theme::RUNNING_DOT)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::icon("shield-check", 13.0, theme::RUNNING_DOT))
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::RUNNING_DOT,
                            message,
                        )),
                );
            if added_kind == v1::AccountSourceKind::Local {
                let login_source = source_id.clone();
                let login_harness = harness_key.clone();
                banner = banner.child(
                    components::secondary_button("add-source-post-cli-login", "Sign in via CLI")
                        .h(px(24.0))
                        .px(px(8.0))
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            trigger_local_account_login(
                                s,
                                &login_source,
                                &login_harness,
                                None,
                                None,
                                cx,
                            );
                        })),
                );
            }
            panel = panel.child(banner);
        }
        AddSourceSubmissionState::Failed { message } => {
            panel = panel.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .bg(theme::STATUS_RED)
                    .border_1()
                    .border_color(theme::DANGER)
                    .child(components::icon("circle-x", 13.0, theme::DANGER))
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::DANGER,
                        message,
                    )),
            );
        }
    }

    let mut action_buttons = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(
            components::secondary_button("add-source-cancel", "Cancel")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                    let session_id = cx.entity_id();
                    let mut st = ui_state().lock();
                    st.add_source_panel_open = false;
                    let entry = st.add_source_submissions.entry(session_id).or_default();
                    entry.req_seq = entry.req_seq.wrapping_add(1);
                    entry.state = AddSourceSubmissionState::Idle;
                    cx.notify();
                })),
        )
        .child(
            components::secondary_button("add-source-clear", "Clear")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                    reset_add_source_submission_state(cx.entity_id());
                    clear_add_source_inputs(cx);
                    cx.notify();
                })),
        );

    if kind == v1::AccountSourceKind::Local {
        let cli_harness = harness.clone();
        action_buttons = action_buttons.child(
            components::secondary_button("add-source-cli-login", "Sign in via CLI")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    let entered_id = ui_state().lock().add_source_id.trim().to_owned();
                    let exists = !entered_id.is_empty()
                        && s.snapshot.account_sources.contains_key(&entered_id);
                    if exists {
                        trigger_local_account_login(s, &entered_id, &cli_harness, None, None, cx);
                    } else {
                        let profile = (!entered_id.is_empty()).then_some(entered_id);
                        trigger_local_account_login(s, "", &cli_harness, profile, None, cx);
                    }
                })),
        );
    }

    action_buttons = action_buttons.child(if is_submitting {
        components::disabled_cta(
            "add-source-submit",
            "Adding…",
            "Waiting for daemon confirmation",
        )
        .into_any_element()
    } else {
        components::primary_button("add-source-submit", "Add source")
            .h(px(26.0))
            .px(px(10.0))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let draft = {
                    let st = ui_state().lock();
                    let endpoint = st.add_source_endpoint.trim().to_owned();
                    AddSourceDraft {
                        source_id: st.add_source_id.clone(),
                        harness_key: st.add_source_harness.clone(),
                        kind: st.add_source_kind,
                        label: st.add_source_label.clone(),
                        upstream_identity: st.add_source_upstream.clone(),
                        base_url: if st.add_source_kind == v1::AccountSourceKind::Local {
                            String::new()
                        } else {
                            endpoint.clone()
                        },
                        secret_scheme: st.add_source_secret_scheme.clone(),
                        secret_ref_override: st.add_source_secret_ref.clone(),
                        home_path: if st.add_source_kind == v1::AccountSourceKind::Local {
                            endpoint
                        } else {
                            String::new()
                        },
                    }
                };
                submit_add_account_source(s, draft, next_priority, cx);
            }))
            .into_any_element()
    });

    panel.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                format!("Priority #{next_priority} · Refresh owner follows the source kind."),
            ))
            .child(action_buttons),
    )
}

fn quota_bar_cell(label: &'static str, model: Option<&QuotaBarModel>, bump: f32) -> Div {
    let mut cell = div()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .w(px(118.0))
        .flex_none()
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            label,
        ));
    if let Some(model) = model {
        let fill = if model.used_fraction >= 0.95 {
            theme::DANGER
        } else if model.used_fraction >= 0.6 {
            theme::NEEDS_YOU_DOT
        } else {
            theme::RUNNING_DOT
        };
        cell = cell
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        model.pct_label.clone(),
                    ))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::MUTED,
                        model.resets_label.clone(),
                    )),
            )
            .child(components::progress_bar(model.used_fraction, fill));
    } else {
        cell = cell.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            "—",
        ));
    }
    cell
}

fn render_unified_account_sources(
    session: &DesktopSession,
    selected_harness: &str,
    now_unix_secs: i64,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let harness_rows =
        unified_account_rows_for_harness(&session.snapshot, selected_harness, now_unix_secs);
    let (rows, fallback_all) = if harness_rows.is_empty() {
        let all: Vec<UnifiedAccountRow> = session
            .account_sources()
            .into_iter()
            .map(|source| build_unified_account_row(&session.snapshot, source, now_unix_secs))
            .collect();
        (all, true)
    } else {
        (harness_rows, false)
    };
    let any_countdown = rows_have_active_countdown(&rows);
    ensure_cooldown_ticker(any_countdown, cx);

    let session_id = cx.entity_id();
    let current_local_login = local_login_state(session_id);
    let add_local_harness = normalize_account_harness(selected_harness);

    let mut section = div()
        .mx(px(20.0))
        .mt(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .h(px(34.0))
                .px(px(14.0))
                .border_b_1()
                .border_color(theme::HAIRLINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::section_label(
                            "UNIFIED ACCOUNT SOURCES (PRIORITY ORDER)",
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            if fallback_all {
                                format!("{} sources · all harnesses", rows.len())
                            } else {
                                format!("{} sources · {selected_harness}", rows.len())
                            },
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            components::secondary_button("unified-sources-refresh", "Refresh")
                                .h(px(24.0))
                                .px(px(8.0))
                                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                    s.refresh_account_sources(cx);
                                })),
                        )
                        .child(
                            components::secondary_button(
                                "unified-sources-add-local-cli",
                                "Add Local Account",
                            )
                            .h(px(24.0))
                            .px(px(8.0))
                            .on_click(cx.listener(
                                move |s, _: &ClickEvent, _, cx| {
                                    trigger_local_account_login(
                                        s,
                                        "",
                                        &add_local_harness,
                                        None,
                                        None,
                                        cx,
                                    );
                                },
                            )),
                        )
                        .child(
                            components::primary_button("unified-sources-add", "+ Add source")
                                .h(px(24.0))
                                .px(px(8.0))
                                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                                    let session_id = cx.entity_id();
                                    let mut st = ui_state().lock();
                                    st.add_source_panel_open = true;
                                    st.add_source_harness = st.selected_harness.clone();
                                    let entry =
                                        st.add_source_submissions.entry(session_id).or_default();
                                    entry.req_seq = entry.req_seq.wrapping_add(1);
                                    entry.state = AddSourceSubmissionState::Idle;
                                    cx.notify();
                                })),
                        ),
                ),
        );

    match current_local_login {
        LocalLoginUiState::Idle => {}
        LocalLoginUiState::Launching { target_label, .. } => {
            section = section.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .py(px(8.0))
                    .bg(theme::STATUS_WARN)
                    .border_b_1()
                    .border_color(theme::HAIRLINE)
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::RECONNECT,
                        format!("Launching CLI login for {target_label}…"),
                    ))
                    .child(
                        components::secondary_button("local-login-dismiss-pending", "Dismiss")
                            .h(px(22.0))
                            .px(px(8.0))
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                clear_local_login_state(cx.entity_id());
                                cx.notify();
                            })),
                    ),
            );
        }
        LocalLoginUiState::Launched {
            target_label,
            session_id,
        } => {
            section = section.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .py(px(8.0))
                    .bg(theme::STATUS_POSITIVE)
                    .border_b_1()
                    .border_color(theme::HAIRLINE)
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::RUNNING_DOT,
                        format!(
                            "CLI login launched for {target_label} ({session_id}). Complete sign-in in your CLI/browser; the account updates once verified by daemon."
                        ),
                    ))
                    .child(
                        components::secondary_button("local-login-dismiss", "Dismiss")
                            .h(px(22.0))
                            .px(px(8.0))
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                clear_local_login_state(cx.entity_id());
                                cx.notify();
                            })),
                    ),
            );
        }
        LocalLoginUiState::Failed {
            target_label,
            message,
        } => {
            section = section.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(14.0))
                    .py(px(8.0))
                    .bg(theme::STATUS_RED)
                    .border_b_1()
                    .border_color(theme::HAIRLINE)
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::DANGER,
                        format!("CLI login for {target_label} failed: {message}"),
                    ))
                    .child(
                        components::secondary_button("local-login-dismiss-err", "Dismiss")
                            .h(px(22.0))
                            .px(px(8.0))
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                clear_local_login_state(cx.entity_id());
                                cx.notify();
                            })),
                    ),
            );
        }
    }

    if rows.is_empty() {
        section = section.child(
            div().px(px(14.0)).py(px(12.0)).child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "No unified account sources yet. Use + Add source to register a Local, CLIProxy, or Custom endpoint.",
            )),
        );
        return section;
    }

    for (idx, row) in rows.iter().enumerate() {
        let row_harness = row.harness_key.clone();
        let row_harness_for_ids = row.harness_key.clone();
        let source_id = row.source_id.clone();
        let source_clone = row.source_id.clone();
        let can_up = idx > 0 && !fallback_all;
        let can_down = idx + 1 < rows.len() && !fallback_all;

        let mut rank_badge = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .h(px(22.0))
            .px(px(6.0))
            .rounded(px(5.0))
            .bg(theme::RAISED)
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::BODY,
                format!("#{}", row.priority + 1),
            ));
        if fallback_all {
            rank_badge = rank_badge.child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                format!(" · {}", row.harness_key),
            ));
        }

        let mut status_badge = div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(22.0))
            .px(px(8.0))
            .rounded(px(5.0))
            .bg(if row.enabled {
                theme::STATUS_POSITIVE
            } else {
                theme::STATUS_RED
            })
            .child(components::text(
                theme::size::TRAY_LABEL + bump,
                if row.enabled {
                    theme::RUNNING_DOT
                } else {
                    theme::DANGER
                },
                if row.enabled { "Enabled" } else { "Disabled" },
            ));
        if row.in_cooldown {
            status_badge = status_badge.bg(theme::STATUS_WARN).child(components::text(
                theme::size::TRAY_LABEL + bump,
                theme::NEEDS_YOU_DOT,
                row.cooldown_label
                    .clone()
                    .unwrap_or_else(|| "Cooldown".to_owned()),
            ));
        }

        let accessible_reorder = {
            let mut left = div().flex().flex_row().items_center().gap(px(2.0));
            if can_up {
                let up_harness = row_harness.clone();
                let up_source = source_id.clone();
                left = left.child(
                    icon_button(
                        SharedString::from(format!("source-move-up-{source_id}")),
                        "arrow-up",
                        "Move up",
                    )
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        let ids: Vec<String> = s
                            .account_sources_for_harness(&up_harness)
                            .into_iter()
                            .filter_map(|src| src.r#ref.as_ref().map(|r| r.id.clone()))
                            .collect();
                        if let Some(next) = move_source_by_delta(&ids, &up_source, -1) {
                            s.reorder_account_sources(&up_harness, next, cx);
                        }
                    })),
                );
            }
            if can_down {
                let down_harness = row_harness.clone();
                let down_source = source_id.clone();
                left = left.child(
                    icon_button(
                        SharedString::from(format!("source-move-down-{source_id}")),
                        "arrow-down",
                        "Move down",
                    )
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        let ids: Vec<String> = s
                            .account_sources_for_harness(&down_harness)
                            .into_iter()
                            .filter_map(|src| src.r#ref.as_ref().map(|r| r.id.clone()))
                            .collect();
                        if let Some(next) = move_source_by_delta(&ids, &down_source, 1) {
                            s.reorder_account_sources(&down_harness, next, cx);
                        }
                    })),
                );
            }
            left
        };

        let drag_handle = div()
            .id(SharedString::from(format!("source-drag-{source_id}")))
            .flex()
            .items_center()
            .justify_center()
            .size(px(22.0))
            .rounded(px(5.0))
            .cursor(CursorStyle::OpenHand)
            .hover(|s| s.bg(theme::RAISED))
            .tooltip(components::text_tooltip("Drag to reorder priority"))
            .child(components::icon("grip-vertical", 13.0, theme::MUTED))
            .on_drag(
                SourceDragItem {
                    source_id: source_clone.clone(),
                    harness_key: row.harness_key.clone(),
                },
                |_, _, _, cx| cx.new(|_| EmptyView),
            );

        let current_source = session
            .snapshot
            .account_sources
            .get(&row.source_id)
            .cloned();
        let enable_target = current_source.clone().map(|mut source| {
            source.enabled = !source.enabled;
            source
        });
        let enable_label = if row.enabled { "Disable" } else { "Enable" };

        let account_id_for_drain = row.account_id.clone();
        let harness_for_drain = row.harness_key.clone();
        let drain_next =
            if row.account_status == Some(v1::AccountLifecycleStatus::AccountStatusDraining) {
                v1::AccountLifecycleStatus::AccountStatusActive
            } else {
                v1::AccountLifecycleStatus::AccountStatusDraining
            };
        let drain_label = if drain_next == v1::AccountLifecycleStatus::AccountStatusActive {
            "Resume"
        } else {
            "Drain"
        };

        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_none()
            .child(
                components::secondary_button(
                    SharedString::from(format!("source-toggle-{source_id}")),
                    enable_label,
                )
                .h(px(24.0))
                .px(px(8.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if let Some(source) = enable_target.clone() {
                        s.update_account_source(source, cx);
                    }
                })),
            );

        if row.kind == v1::AccountSourceKind::Local {
            let login_source_id = row.source_id.clone();
            let login_provider = row.harness_key.clone();
            actions = actions.child(
                components::secondary_button(
                    SharedString::from(format!("source-cli-login-{source_id}")),
                    "Sign in via CLI",
                )
                .h(px(24.0))
                .px(px(8.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    trigger_local_account_login(
                        s,
                        &login_source_id,
                        &login_provider,
                        None,
                        None,
                        cx,
                    );
                })),
            );
        }

        if let Some(account_id) = account_id_for_drain.clone() {
            actions = actions.child(
                components::secondary_button(
                    SharedString::from(format!("source-drain-{source_id}")),
                    drain_label,
                )
                .h(px(24.0))
                .px(px(8.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.set_account_status(
                        &harness_for_drain,
                        &account_id,
                        drain_next,
                        v1::AccountDrainPolicy::AccountDrainKeepPins,
                        cx,
                    );
                })),
            );
        }

        let remove_id = row.source_id.clone();
        actions = actions.child(
            icon_button(
                SharedString::from(format!("source-remove-{source_id}")),
                "trash",
                "Remove account source",
            )
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.remove_account_source(&remove_id, cx);
            })),
        );

        let row_element = div()
            .id(SharedString::from(format!("unified-source-{source_id}")))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .min_h(px(54.0))
            .px(px(14.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(theme::HAIRLINE)
            .child(drag_handle)
            .child(accessible_reorder)
            .child(rank_badge)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                components::text(
                                    theme::size::CHROME + bump,
                                    theme::INK,
                                    row.label.clone(),
                                )
                                .font_weight(FontWeight::MEDIUM)
                                .truncate(),
                            )
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::ACCENT,
                                row.kind_label,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::TERTIARY,
                                format!(
                                    "{} · owner {}",
                                    row.upstream_identity, row.refresh_owner_label
                                ),
                            ))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::MUTED,
                                row.endpoint_or_home
                                    .clone()
                                    .unwrap_or_else(|| "—".to_owned()),
                            ))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::TERTIARY,
                                if row.secret_ref_configured {
                                    "secret ref"
                                } else {
                                    "no secret"
                                },
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .flex_none()
                    .child(quota_bar_cell("5h", row.quota_5h.as_ref(), bump))
                    .child(quota_bar_cell("7d", row.quota_7d.as_ref(), bump)),
            )
            .child(status_badge)
            .child(actions);

        let drop_target_id = row.source_id.clone();
        let drop_harness = row_harness_for_ids.clone();
        section = section.child(
            div()
                .id(SharedString::from(format!("unified-drop-{source_id}")))
                .on_drop(cx.listener(move |s, item: &SourceDragItem, _, cx| {
                    if item.harness_key != drop_harness {
                        return;
                    }
                    let ids: Vec<String> = s
                        .account_sources_for_harness(&drop_harness)
                        .into_iter()
                        .filter_map(|src| src.r#ref.as_ref().map(|r| r.id.clone()))
                        .collect();
                    let Some(from_idx) = ids.iter().position(|id| id == &item.source_id) else {
                        return;
                    };
                    let Some(to_idx) = ids.iter().position(|id| id == &drop_target_id) else {
                        return;
                    };
                    if let Some(next) = reorder_source_ids(&ids, from_idx, to_idx) {
                        s.reorder_account_sources(&drop_harness, next, cx);
                    }
                }))
                .child(row_element),
        );
    }

    section
}

fn lifecycle_badge(
    status: v1::AccountLifecycleStatus,
    pending: Option<v1::AccountLifecycleStatus>,
    resets_str: &str,
    bump: f32,
) -> Div {
    let (label, fill, text) = match status {
        v1::AccountLifecycleStatus::AccountStatusActive => (
            "Active".to_owned(),
            theme::STATUS_POSITIVE,
            theme::RUNNING_DOT,
        ),
        v1::AccountLifecycleStatus::AccountStatusDraining => {
            ("Draining".to_owned(), theme::STATUS_WARN, theme::RECONNECT)
        }
        v1::AccountLifecycleStatus::AccountStatusCooldown => (
            format!("Cooldown {resets_str}"),
            theme::STATUS_WARN,
            theme::NEEDS_YOU_DOT,
        ),
        v1::AccountLifecycleStatus::AccountStatusDisabled => {
            ("Disabled".to_owned(), theme::RAISED, theme::MUTED)
        }
        v1::AccountLifecycleStatus::AccountStatusDisconnected => {
            ("Disconnected".to_owned(), theme::STATUS_RED, theme::DANGER)
        }
    };
    let text_str: SharedString = match pending {
        Some(v1::AccountLifecycleStatus::AccountStatusDisconnected) => {
            format!("{label} → Disconnect").into()
        }
        _ => label.into(),
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(px(22.0))
        .px(px(8.0))
        .rounded(px(5.0))
        .bg(fill)
        .child(
            components::text(theme::size::TRAY_LABEL + bump, text, text_str)
                .font_weight(FontWeight::MEDIUM),
        )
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

fn render_pools(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (
        selected_harness,
        handoff_mode,
        pools_sub_tab,
        pools_show_all_pins,
        expanded_actions,
        force_target,
    ) = {
        let st = ui_state().lock();
        (
            st.selected_harness.clone(),
            st.handoff_mode,
            st.pools_sub_tab,
            st.pools_show_all_pins,
            st.expanded_account_actions.clone(),
            st.force_migrate_target.clone(),
        )
    };
    let modal_open = force_target.is_some();

    let mut effective_harness = selected_harness.clone();
    let mut accounts: Vec<&v1::Account> = session
        .snapshot
        .accounts
        .values()
        .filter(|a| a.harness_key == effective_harness)
        .collect();
    if accounts.is_empty() {
        effective_harness = HARNESS_CODEX.to_owned();
        accounts = session
            .snapshot
            .accounts
            .values()
            .filter(|a| a.harness_key == HARNESS_CODEX)
            .collect();
    }
    accounts.sort_by(|a, b| {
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

    let harness_label = session
        .snapshot
        .harnesses
        .get(&effective_harness)
        .map_or(effective_harness.as_str(), |h| h.label.as_str());
    let account_count = accounts.len();

    let account_meta: HashMap<String, (String, String)> = accounts
        .iter()
        .map(|a| {
            let id = a
                .r#ref
                .as_ref()
                .map_or_else(|| a.label.clone(), |r| r.id.clone());
            let cache_pct = a.cache_rate.map_or_else(
                || "—".to_owned(),
                |rate| format!("{}% cache", (rate * 100.0).round() as u32),
            );
            (id, (a.label.clone(), cache_pct))
        })
        .collect();

    let mut live_pins: Vec<&v1::Pin> = session
        .snapshot
        .pins
        .values()
        .filter(|pin| account_meta.contains_key(&pin.account_key))
        .collect();
    live_pins.sort_by(|a, b| {
        let rank = |id: &str| match id {
            AGENT_MAP_VIEW => 0,
            AGENT_EVENTS => 1,
            other if !other.starts_with("agent-w") => 2,
            _ => 3,
        };
        rank(&a.agent_id)
            .cmp(&rank(&b.agent_id))
            .then_with(|| a.agent_id.cmp(&b.agent_id))
    });
    let pinned_display = live_pins.len();

    let add_source_panel_open = ui_state().lock().add_source_panel_open;
    let add_btn = if modal_open {
        components::secondary_button("pools-add-source", "+ Add source")
    } else if add_source_panel_open {
        components::secondary_button("pools-add-source", "Close add source")
    } else {
        components::primary_button("pools-add-source", "+ Add source")
    };
    let add_btn = add_btn.on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
        let session_id = cx.entity_id();
        let mut st = ui_state().lock();
        let next_open = !st.add_source_panel_open;
        st.add_source_panel_open = next_open;
        if next_open {
            st.add_source_harness = st.selected_harness.clone();
        }
        let entry = st.add_source_submissions.entry(session_id).or_default();
        entry.req_seq = entry.req_seq.wrapping_add(1);
        if next_open || matches!(entry.state, AddSourceSubmissionState::Failed { .. }) {
            entry.state = AddSourceSubmissionState::Idle;
        }
        cx.notify();
    }));

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(20.0))
        .py(px(14.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(components::heading(
                    theme::size::HEADING + bump,
                    format!("{harness_label} · Account pool"),
                ))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    format!(
                        "{account_count} {} · Native steer · Cache stats",
                        if account_count == 1 {
                            "account"
                        } else {
                            "accounts"
                        }
                    ),
                )),
        )
        .child(add_btn);

    let sticky_bar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(20.0))
        .py(px(10.0))
        .bg(theme::PANEL)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::BODY,
            "Sticky: one account per subagent. It hands off only when that account runs out of quota.",
        ))
        .child(
            components::secondary_button("handoff-mode", handoff_mode)
                .gap(px(5.0))
                .h(px(24.0))
                .child(components::icon("chevron-down", 12.0, theme::MUTED))
                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                    let mut st = ui_state().lock();
                    st.handoff_mode = if st.handoff_mode == "Handoff by headroom" {
                        "Handoff by reset time"
                    } else {
                        "Handoff by headroom"
                    };
                    cx.notify();
                })),
        );

    let table_header = div()
        .flex()
        .flex_row()
        .items_center()
        .h(px(32.0))
        .px(px(20.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(components::section_label("ACCOUNT").w(px(116.0)))
        .child(components::section_label("PINNED").w(px(80.0)))
        .child(components::section_label("QUOTA · 5H WINDOW").flex_1())
        .child(components::section_label("RESETS").w(px(90.0)))
        .child(components::section_label("CACHE READS").w(px(96.0)))
        .child(components::section_label("STATUS").w(px(136.0)))
        .child(components::section_label("ACTION").w(px(116.0)));

    let mut rows = div().flex().flex_col();
    for account in accounts {
        let account_id = account
            .r#ref
            .as_ref()
            .map_or_else(|| account.label.clone(), |r| r.id.clone());
        let harness_id = account.harness_key.clone();
        let pool_key = account_pool_key(&session.snapshot, &harness_id);
        let label = account.label.clone();
        let pins = session.snapshot.pins_on(&account_id);
        let status = account
            .status
            .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok())
            .unwrap_or(v1::AccountLifecycleStatus::AccountStatusActive);
        let pending = account
            .pending_status
            .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok());
        let is_disconnected = status == v1::AccountLifecycleStatus::AccountStatusDisconnected;

        let (quota_pct, resets_str, cache_str) =
            account_quota_display(&session.snapshot, account, &account_id);

        let is_draining = status == v1::AccountLifecycleStatus::AccountStatusDraining;
        let drain_label = if is_draining { "Resume" } else { "Drain" };
        let drain_next = if is_draining {
            v1::AccountLifecycleStatus::AccountStatusActive
        } else {
            v1::AccountLifecycleStatus::AccountStatusDraining
        };
        let menu_open = expanded_actions.as_deref() == Some(account_id.as_str());

        let toggle_id = account_id.clone();
        let h_drain = harness_id.clone();
        let a_drain = account_id.clone();
        let h_disc = harness_id.clone();
        let a_disc = account_id.clone();
        let h_reconn_row = harness_id.clone();
        let a_reconn_row = account_id.clone();
        let p_reconn_row = pool_key.clone();
        let h_reconn_menu = harness_id.clone();
        let a_reconn_menu = account_id.clone();
        let p_reconn_menu = pool_key.clone();
        let h_force = harness_id.clone();
        let a_force = account_id.clone();
        let l_force = label.clone();

        let quota_cell = if let Some(pct) = quota_pct {
            let bar_fill = if pct >= 0.95 {
                theme::DANGER
            } else if pct >= 0.6 {
                theme::NEEDS_YOU_DOT
            } else {
                theme::RUNNING_DOT
            };
            div()
                .flex_1()
                .min_w_0()
                .pr(px(18.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::BODY,
                    format!("{}%", (pct * 100.0).round() as u32),
                ))
                .child(components::progress_bar(pct, bar_fill))
        } else {
            div()
                .flex_1()
                .min_w_0()
                .pr(px(18.0))
                .flex()
                .items_center()
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    "—",
                ))
        };

        let action_cell = if is_disconnected {
            div()
                .w(px(116.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(6.0))
                .child(
                    components::secondary_button(
                        SharedString::from(format!("reconnect-{account_id}")),
                        "Reconnect",
                    )
                    .h(px(24.0))
                    .px(px(8.0))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        ui_state().lock().expanded_account_actions = None;
                        s.reconnect_account(&h_reconn_row, &a_reconn_row, p_reconn_row.clone(), cx);
                    })),
                )
        } else {
            div().w(px(116.0)).flex().justify_end().child({
                let btn_id = SharedString::from(format!("acct-menu-{account_id}"));
                let btn = if menu_open {
                    components::secondary_button(btn_id, "Close")
                        .gap(px(4.0))
                        .h(px(24.0))
                        .px(px(8.0))
                        .child(components::icon("x", 12.0, theme::BODY))
                } else {
                    icon_button(btn_id, "ellipsis", "Account lifecycle actions").px(px(10.0))
                };
                btn.on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    let mut st = ui_state().lock();
                    st.selected_account = Some(toggle_id.clone());
                    if st.expanded_account_actions.as_deref() == Some(toggle_id.as_str()) {
                        st.expanded_account_actions = None;
                    } else {
                        st.expanded_account_actions = Some(toggle_id.clone());
                    }
                    cx.notify();
                }))
            })
        };

        let row = div()
            .flex()
            .flex_row()
            .items_center()
            .h(px(48.0))
            .px(px(20.0))
            .border_b_1()
            .border_color(theme::HAIRLINE)
            .child(
                div()
                    .w(px(116.0))
                    .child(components::title(theme::size::CHROME + bump, label.clone())),
            )
            .child(div().w(px(80.0)).child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::BODY,
                format!("{pins} pins"),
            )))
            .child(quota_cell)
            .child(div().w(px(90.0)).child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::MUTED,
                resets_str.clone(),
            )))
            .child(div().w(px(96.0)).child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::BODY,
                cache_str,
            )))
            .child(
                div()
                    .w(px(136.0))
                    .flex()
                    .items_center()
                    .child(lifecycle_badge(status, pending, &resets_str, bump)),
            )
            .child(action_cell);
        rows = rows.child(row);

        if menu_open && !is_disconnected {
            rows = rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(20.0))
                    .py(px(8.0))
                    .bg(theme::PANEL)
                    .border_b_1()
                    .border_color(theme::HAIRLINE)
                    .child(components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        format!("{label} lifecycle actions · {pins} active pins"),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                components::secondary_button(
                                    SharedString::from(format!("drain-{account_id}")),
                                    drain_label,
                                )
                                .h(px(24.0))
                                .px(px(8.0))
                                .on_click(cx.listener(
                                    move |s, _: &ClickEvent, _, cx| {
                                        ui_state().lock().expanded_account_actions = None;
                                        s.set_account_status(
                                            &h_drain,
                                            &a_drain,
                                            drain_next,
                                            v1::AccountDrainPolicy::AccountDrainKeepPins,
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                components::secondary_button(
                                    SharedString::from(format!("disconnect-{account_id}")),
                                    "Disconnect",
                                )
                                .h(px(24.0))
                                .px(px(8.0))
                                .on_click(cx.listener(
                                    move |s, _: &ClickEvent, _, cx| {
                                        ui_state().lock().expanded_account_actions = None;
                                        s.set_account_status(
                                            &h_disc,
                                            &a_disc,
                                            v1::AccountLifecycleStatus::AccountStatusDisconnected,
                                            v1::AccountDrainPolicy::AccountDrainKeepPins,
                                            cx,
                                        );
                                    },
                                )),
                            )
                            .child(
                                components::danger_button(
                                    SharedString::from(format!("force-migrate-{account_id}")),
                                    "Force migrate",
                                )
                                .h(px(24.0))
                                .px(px(8.0))
                                .on_click(cx.listener(
                                    move |_s, _: &ClickEvent, _, cx| {
                                        let mut st = ui_state().lock();
                                        st.expanded_account_actions = None;
                                        st.force_migrate_target = Some((
                                            h_force.clone(),
                                            a_force.clone(),
                                            l_force.clone(),
                                            pins,
                                        ));
                                        cx.notify();
                                    },
                                )),
                            ),
                    ),
            );
        } else if menu_open && is_disconnected {
            rows = rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px(px(20.0))
                    .py(px(8.0))
                    .bg(theme::PANEL)
                    .border_b_1()
                    .border_color(theme::HAIRLINE)
                    .child(components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        format!("{label} is disconnected"),
                    ))
                    .child(
                        components::secondary_button(
                            SharedString::from(format!("reconnect-menu-{account_id}")),
                            "Reconnect",
                        )
                        .h(px(24.0))
                        .px(px(8.0))
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, _, cx| {
                                ui_state().lock().expanded_account_actions = None;
                                s.reconnect_account(
                                    &h_reconn_menu,
                                    &a_reconn_menu,
                                    p_reconn_menu.clone(),
                                    cx,
                                );
                            },
                        )),
                    ),
            );
        }
    }

    let now_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let unified_sources =
        render_unified_account_sources(session, &selected_harness, now_unix_secs, bump, cx);
    let add_source_panel = if ui_state().lock().add_source_panel_open {
        Some(render_add_source_panel(session, bump, cx))
    } else {
        None
    };
    let runtime_table_heading = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(20.0))
        .pt(px(16.0))
        .pb(px(8.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(components::section_label(format!(
            "RUNTIME ACCOUNTS · {harness_label}"
        )))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            format!("{account_count} runtime accounts"),
        ));

    let mut content = div()
        .id("pools-detail-scroll")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .pb(px(16.0))
        .child(header)
        .child(sticky_bar)
        .child(unified_sources);
    if let Some(panel) = add_source_panel {
        content = content.child(panel);
    }
    content = content
        .child(runtime_table_heading)
        .child(table_header)
        .child(rows);

    if let Some((h_id, a_id, a_label, pin_count)) = force_target {
        content = content.child(
            div()
                .mx(px(20.0))
                .mt(px(14.0))
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(theme::PALETTE)
                .border_1()
                .border_color(theme::DANGER)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(components::heading(
                            theme::size::CHROME + bump,
                            format!("Force migrate {a_label} ({pin_count} active pins)?"),
                        ))
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            "Draining with force migrate moves pinned subagents to another account and may forfeit warm prompt cache.",
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_none()
                        .gap(px(8.0))
                        .child(
                            components::secondary_button("force-cancel", "Cancel")
                                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                                    ui_state().lock().force_migrate_target = None;
                                    cx.notify();
                                })),
                        )
                        .child(
                            components::primary_button("force-confirm", "Confirm force migrate")
                                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                    ui_state().lock().force_migrate_target = None;
                                    s.set_account_status(
                                        &h_id,
                                        &a_id,
                                        v1::AccountLifecycleStatus::AccountStatusDraining,
                                        v1::AccountDrainPolicy::AccountDrainForceMigratePins,
                                        cx,
                                    );
                                })),
                        ),
                ),
        );
    }

    let sub_tabs = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(20.0))
        .pt(px(16.0))
        .pb(px(10.0))
        .children(
            [
                (PoolsSubTab::Overview, "Overview".to_owned()),
                (
                    PoolsSubTab::PinnedSubagents,
                    format!("Pinned subagents ({pinned_display})"),
                ),
                (PoolsSubTab::HandoffLog, "Context handoff log".to_owned()),
            ]
            .into_iter()
            .map(|(target, label)| {
                div()
                    .id(SharedString::from(format!("pools-subtab-{label}")))
                    .cursor_pointer()
                    .child(components::pill_chip(label, pools_sub_tab == target))
                    .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                        ui_state().lock().pools_sub_tab = target;
                        cx.notify();
                    }))
            }),
        );

    let visible_pin_count = if pools_show_all_pins {
        live_pins.len()
    } else {
        live_pins.len().min(4)
    };

    let mut pinned_table = div()
        .mx(px(20.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(30.0))
                .px(px(14.0))
                .border_b_1()
                .border_color(theme::HAIRLINE)
                .child(components::section_label(format!(
                    "PINNED SUBAGENTS ({pinned_display})"
                )))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    "Click row to inspect agent",
                )),
        )
        .children(live_pins.iter().take(visible_pin_count).map(|pin| {
            let target_id = pin.agent_id.clone();
            let fb_id = pin.agent_id.clone();
            let can_switch_back = session
                .snapshot
                .agent_route_state(&pin.agent_id)
                .can_failback;
            let name = session
                .snapshot
                .agents
                .get(&pin.agent_id)
                .map_or_else(|| pin.agent_id.clone(), |a| a.title.clone());
            let (acct, cache) = account_meta
                .get(&pin.account_key)
                .cloned()
                .unwrap_or_else(|| (pin.account_key.clone(), "—".to_owned()));
            let pin_label = if can_switch_back {
                format!("{acct} · handed off")
            } else {
                acct
            };
            let mut right_side =
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::RUNNING_DOT,
                        cache,
                    ));
            if can_switch_back {
                right_side = right_side.child(
                    components::secondary_button(
                        SharedString::from(format!("pin-switch-back-{}", pin.agent_id)),
                        "Switch back",
                    )
                    .h(px(24.0))
                    .px(px(8.0))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        s.failback_agent(&fb_id, cx);
                    })),
                );
            }
            div()
                .id(SharedString::from(format!("pinned-row-{}", pin.agent_id)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(36.0))
                .px(px(14.0))
                .border_b_1()
                .border_color(theme::HAIRLINE)
                .cursor_pointer()
                .hover(|s| s.bg(theme::RAISED))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::title(theme::size::CHROME_SMALL + bump, name))
                        .child(components::icon("arrow-right", 12.0, theme::MUTED))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::MUTED,
                            pin_label,
                        )),
                )
                .child(right_side)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    if !s.open_agent_inline_by_id(&target_id, cx) {
                        s.selected_agent_id = Some(target_id.clone());
                        s.active_management = None;
                        s.set_tab(PanelTab::Tree, cx);
                    }
                }))
        }));

    if live_pins.is_empty() {
        pinned_table =
            pinned_table.child(div().px(px(14.0)).py(px(12.0)).child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "No subagents pinned to this pool.",
            )));
    } else if live_pins.len() > 4 {
        let toggle_label = if pools_show_all_pins {
            "Show fewer pinned subagents".to_owned()
        } else {
            format!("Show all {} pinned subagents", live_pins.len())
        };
        pinned_table = pinned_table.child(
            div()
                .id("pools-toggle-all-pins")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(34.0))
                .px(px(14.0))
                .cursor_pointer()
                .hover(|s| s.bg(theme::RAISED))
                .child({
                    let mut row = div().flex().flex_row().items_center().gap(px(5.0)).child(
                        components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::ACCENT,
                            toggle_label,
                        ),
                    );
                    if !pools_show_all_pins {
                        row = row.child(components::icon("arrow-right", 12.0, theme::ACCENT));
                    }
                    row
                })
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    format!("Showing {visible_pin_count} of {}", live_pins.len()),
                ))
                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                    let mut st = ui_state().lock();
                    st.pools_show_all_pins = !st.pools_show_all_pins;
                    cx.notify();
                })),
        );
    }

    let route_history = build_route_history_rows(&session.snapshot, Some(&effective_harness));
    let render_history_row =
        |entry: &RouteHistoryRow, idx: usize, cx: &mut Context<DesktopSession>| {
            let target_agent = entry.agent_id.clone();
            let mut row = div()
                .id(SharedString::from(format!(
                    "pools-handoff-{}-{idx}",
                    entry.event_id
                )))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .mx(px(20.0))
                .mt(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::NEEDS_YOU_DOT,
                            format!("{} {}", entry.timestamp_label, entry.kind_label),
                        ))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::BODY,
                                entry.summary.clone(),
                            )
                            .truncate(),
                        ),
                );
            if !target_agent.is_empty() {
                let label = format!("Open {}", entry.agent_label);
                row = row
                    .cursor_pointer()
                    .hover(|s| s.border_color(theme::HOVER_EDGE).bg(theme::RAISED))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .child(components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::ACCENT,
                                label,
                            ))
                            .child(components::icon("arrow-right", 12.0, theme::ACCENT)),
                    )
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        if !s.open_agent_inline_by_id(&target_agent, cx) {
                            s.selected_agent_id = Some(target_agent.clone());
                            s.active_management = None;
                            s.set_tab(PanelTab::Tree, cx);
                        }
                    }));
            } else {
                row = row.child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    entry.badge.clone(),
                ));
            }
            row
        };
    let empty_handoff_card = || {
        div()
            .mx(px(20.0))
            .mt(px(12.0))
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "No context handoffs recorded yet.",
            ))
    };

    let sub_body = match pools_sub_tab {
        PoolsSubTab::Overview | PoolsSubTab::PinnedSubagents => {
            let mut body = div().flex().flex_col().child(pinned_table);
            if let Some(latest) = route_history.first() {
                body = body.child(render_history_row(latest, 0, cx));
            }
            body
        }
        PoolsSubTab::HandoffLog => {
            let mut body = div().flex().flex_col();
            if route_history.is_empty() {
                body = body.child(empty_handoff_card());
            } else {
                for (idx, entry) in route_history.iter().enumerate() {
                    body = body.child(render_history_row(entry, idx, cx));
                }
            }
            body
        }
    };

    content.child(sub_tabs).child(sub_body).into_any_element()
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

fn render_matrix(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    ensure_capabilities_fetched(session, cx);

    let mut search_cfg = TextInputConfig::single_line("Search harnesses or capabilities…");
    search_cfg.font_size = theme::size::CHROME_SMALL + bump;
    search_cfg.line_height = theme::size::CHROME_SMALL + bump + 6.0;
    search_cfg.submit_on_enter = false;
    let search_input = text_input::input_for("routing-matrix-search", search_cfg, cx);
    let search_input_id = search_input.entity_id();

    let (filter, show_all, selected_cell, capabilities_cache, need_subscribe) = {
        let mut st = ui_state().lock();
        let need_sub = st.matrix_search_subscribed != Some(search_input_id);
        if need_sub {
            st.matrix_search_subscribed = Some(search_input_id);
        }
        (
            st.matrix_filter,
            st.matrix_show_all,
            st.selected_cell.clone(),
            st.capabilities_cache.clone(),
            need_sub,
        )
    };
    if need_subscribe {
        cx.subscribe(
            &search_input,
            |_session, _input, event: &TextInputEvent, cx| {
                if matches!(event, TextInputEvent::Change(_)) {
                    cx.notify();
                }
            },
        )
        .detach();
    }

    let search_query = search_input.read(cx).text().to_owned();
    let all_rows = build_matrix_rows(&session.snapshot, &capabilities_cache);

    let connected_count = all_rows
        .iter()
        .filter(|r| matches!(r.group, MatrixFilter::Connected | MatrixFilter::CustomAcp))
        .count();
    let acp_count = all_rows
        .iter()
        .filter(|r| r.group == MatrixFilter::CustomAcp)
        .count();
    let avail_count = all_rows
        .iter()
        .filter(|r| r.group == MatrixFilter::Available)
        .count();
    let disabled_count = all_rows
        .iter()
        .filter(|r| r.group == MatrixFilter::Disabled)
        .count();

    let filters: [(MatrixFilter, String); 5] = [
        (MatrixFilter::All, format!("All {}", all_rows.len())),
        (
            MatrixFilter::Connected,
            format!("Connected {connected_count}"),
        ),
        (MatrixFilter::CustomAcp, format!("Custom ACP {acp_count}")),
        (MatrixFilter::Available, format!("Available {avail_count}")),
        (MatrixFilter::Disabled, format!("Disabled {disabled_count}")),
    ];

    let search_clear_input = search_input.clone();
    let empty_clear_input = search_input.clone();
    let mut search_bar = div()
        .id("matrix-harness-search")
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(4.0))
        .w(px(240.0))
        .h(px(28.0))
        .px(px(8.0))
        .rounded(px(6.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if search_query.is_empty() {
            theme::INPUT_EDGE
        } else {
            theme::PRIMARY
        })
        .child(div().flex_1().min_w_0().child(search_input.clone()));

    if !search_query.is_empty() {
        search_bar = search_bar.child(
            div()
                .id("matrix-harness-search-clear")
                .flex()
                .flex_none()
                .items_center()
                .px(px(4.0))
                .cursor_pointer()
                .text_color(theme::MUTED)
                .hover(|s| s.text_color(theme::INK))
                .tooltip(components::text_tooltip("Clear search"))
                .child(components::icon("x", 12.0, theme::MUTED))
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    search_clear_input.update(cx, |ti, cx| ti.clear(cx));
                    cx.notify();
                })),
        );
    }

    let top_bar = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .gap(px(12.0))
        .px(px(20.0))
        .py(px(10.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .children(filters.into_iter().map(|(f, label)| {
                    div()
                        .id(SharedString::from(format!("matrix-filter-{label}")))
                        .cursor_pointer()
                        .child(components::pill_chip(label, filter == f))
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            ui_state().lock().matrix_filter = f;
                            cx.notify();
                        }))
                })),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(12.0))
                .child(search_bar)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(cap_level_glyph(
                                    CapLevel::Full,
                                    12.0,
                                    CapLevel::Full.color(),
                                ))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::MUTED,
                                    "Full",
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(cap_level_glyph(
                                    CapLevel::Partial,
                                    12.0,
                                    CapLevel::Partial.color(),
                                ))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::MUTED,
                                    "Partial",
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(cap_level_glyph(
                                    CapLevel::None,
                                    12.0,
                                    CapLevel::None.color(),
                                ))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::MUTED,
                                    "None",
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(cap_level_glyph(
                                    CapLevel::Unverified,
                                    12.0,
                                    CapLevel::Unverified.color(),
                                ))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::MUTED,
                                    "Unverified",
                                )),
                        ),
                ),
        );

    let mut sticky_header = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_none()
        .h(px(36.0))
        .px(px(20.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            components::section_label("HARNESS")
                .w(px(196.0))
                .flex_none()
                .whitespace_nowrap(),
        );
    for (_, col_label) in MATRIX_COLS {
        sticky_header = sticky_header.child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .justify_center()
                .px(px(2.0))
                .child(components::section_label(col_label).whitespace_nowrap()),
        );
    }

    let needle = search_query.trim().to_ascii_lowercase();
    let filtered: Vec<&MatrixRowData> = all_rows
        .iter()
        .filter(|row| {
            let group_ok = match filter {
                MatrixFilter::All => true,
                MatrixFilter::Connected => {
                    matches!(row.group, MatrixFilter::Connected | MatrixFilter::CustomAcp)
                }
                other => row.group == other,
            };
            if !group_ok {
                return false;
            }
            if needle.is_empty() {
                return true;
            }
            row.label.to_ascii_lowercase().contains(&needle)
                || row.harness_key.to_ascii_lowercase().contains(&needle)
                || MATRIX_COLS.iter().enumerate().any(|(idx, (k, lbl))| {
                    k.contains(&needle)
                        || lbl.to_ascii_lowercase().contains(&needle)
                        || row.caps[idx].reason.to_ascii_lowercase().contains(&needle)
                })
        })
        .collect();
    let limit = if show_all || !needle.is_empty() {
        filtered.len()
    } else {
        12
    };

    let mut table_rows = div().flex().flex_col().flex_none();
    if filtered.is_empty() {
        table_rows = table_rows.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(20.0))
                .py(px(16.0))
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    format!("No harnesses or capabilities match \"{search_query}\"."),
                ))
                .child(
                    components::secondary_button("matrix-clear-empty-search", "Clear search")
                        .h(px(24.0))
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            empty_clear_input.update(cx, |ti, cx| ti.clear(cx));
                            cx.notify();
                        })),
                ),
        );
    }
    for row in filtered.iter().take(limit) {
        let is_local = row.harness_key == HARNESS_LOCAL_V1;
        let mut r = div()
            .flex()
            .flex_row()
            .items_center()
            .h(px(34.0))
            .px(px(20.0))
            .border_b_1()
            .border_color(theme::HAIRLINE)
            .child(
                div().w(px(196.0)).flex_none().pr(px(8.0)).child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        if is_local { theme::INK } else { theme::BODY },
                        row.label.clone(),
                    )
                    .font_weight(if is_local {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    })
                    .truncate(),
                ),
            );
        for (col_idx, cell) in row.caps.iter().enumerate() {
            let is_sel = selected_cell.0 == row.harness_key && selected_cell.1 == col_idx;
            let row_key = row.harness_key.clone();
            let col_label = MATRIX_COLS[col_idx].1;
            let tip = format!(
                "{} · {} ({}) — {}",
                row.label,
                col_label,
                cell.level.label(),
                cell.reason
            );
            r = r.child(
                div()
                    .id(SharedString::from(format!(
                        "cell-{}-{col_idx}",
                        row.harness_key
                    )))
                    .flex_1()
                    .min_w_0()
                    .h(px(28.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(5.0))
                    .cursor_pointer()
                    .bg(if is_sel { theme::TINT } else { theme::BG })
                    .border_1()
                    .border_color(if is_sel { theme::PRIMARY } else { theme::BG })
                    .tooltip(components::text_tooltip(tip))
                    .child(cap_level_glyph(
                        cell.level,
                        13.0,
                        cell.level.cell_color(is_sel),
                    ))
                    .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                        ui_state().lock().selected_cell = (row_key.clone(), col_idx);
                        cx.notify();
                    })),
            );
        }
        table_rows = table_rows.child(r);
    }

    if filtered.len() > 12 {
        table_rows = table_rows.child(
            div().px(px(20.0)).py(px(8.0)).child(
                components::secondary_button(
                    "matrix-show-all-17",
                    if show_all {
                        "Show 12 harnesses".to_owned()
                    } else {
                        format!("Show all {} harnesses", filtered.len())
                    },
                )
                .h(px(26.0))
                .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                    let mut st = ui_state().lock();
                    st.matrix_show_all = !st.matrix_show_all;
                    cx.notify();
                })),
            ),
        );
    }

    let sel_row = all_rows
        .iter()
        .find(|r| r.harness_key == selected_cell.0)
        .or_else(|| all_rows.first());
    let sel_col_idx = selected_cell.1.min(MATRIX_COLS.len() - 1);
    let col_name = MATRIX_COLS[sel_col_idx].1;
    let (sel_label, sel_level, sel_reason) = sel_row.map_or_else(
        || {
            (
                selected_cell.0.clone(),
                CapLevel::None,
                "Select a capability cell to inspect its details.".to_owned(),
            )
        },
        |r| {
            let cell = &r.caps[sel_col_idx];
            (r.label.clone(), cell.level, cell.reason.clone())
        },
    );

    let inspector = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .mx(px(20.0))
        .mt(px(10.0))
        .px(px(14.0))
        .py(px(10.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(cap_level_glyph(sel_level, 13.0, sel_level.color()))
                .child(
                    components::title(
                        theme::size::CHROME_SMALL + bump,
                        format!("{sel_label} · {col_name} · {}", sel_level.label()),
                    )
                    .flex_none(),
                )
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    sel_reason,
                )),
        );

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(top_bar)
        .child(sticky_header)
        .child(
            div()
                .id("matrix-scroll")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .pb(px(16.0))
                .child(table_rows)
                .child(inspector),
        )
        .into_any_element()
}

fn render_registry(bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    let (filter, test_status) = {
        let st = ui_state().lock();
        (st.registry_filter, st.acp_test_status.clone())
    };

    let cards: [(&str, &str, &str, RegistryFilter); 4] = [
        ("Cursor", "Official", "8/8", RegistryFilter::Official),
        ("Grok", "Official", "6/8", RegistryFilter::Official),
        ("Kiro", "Official", "7/8", RegistryFilter::Official),
        ("Muse Code", "Community", "4/8", RegistryFilter::Community),
    ];

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(20.0))
        .py(px(14.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(components::section_label("REGISTRY · 9 AVAILABLE"))
        .child(
            div().flex().flex_row().gap(px(6.0)).children(
                [
                    (RegistryFilter::All, "All"),
                    (RegistryFilter::Official, "Official"),
                    (RegistryFilter::Community, "Community"),
                ]
                .into_iter()
                .map(|(f, label)| {
                    div()
                        .id(SharedString::from(format!("reg-filter-{label}")))
                        .cursor_pointer()
                        .child(components::pill_chip(label, filter == f))
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            ui_state().lock().registry_filter = f;
                            cx.notify();
                        }))
                }),
            ),
        );

    let grid = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(10.0))
        .px(px(20.0))
        .pt(px(14.0))
        .children(
            cards
                .into_iter()
                .filter(|(_, _, _, kind)| filter == RegistryFilter::All || filter == *kind)
                .map(|(name, tier, score, _)| {
                    div()
                        .w(px(210.0))
                        .p(px(12.0))
                        .rounded(px(8.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    components::text(theme::size::CHROME + bump, theme::INK, name)
                                        .font_weight(FontWeight::MEDIUM),
                                )
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::MUTED,
                                    score,
                                )),
                        )
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::TERTIARY,
                            tier,
                        ))
                        .child(
                            components::secondary_button(
                                SharedString::from(format!("reg-connect-{name}")),
                                "Connect",
                            )
                            .h(px(24.0)),
                        )
                }),
        );

    let custom_acp = div()
        .mx(px(20.0))
        .mt(px(16.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(components::section_label("CUSTOM ACP CONNECTION"))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(12.0))
                .child(field_box("NAME", "Lab runner", bump).flex_1())
                .child(field_box("HOST", "This Mac · Local", bump).flex_1()),
        )
        .child(field_box("COMMAND", "lab-acp --stdio --workspace .", bump))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    test_status
                        .unwrap_or_else(|| "Handshake and permission review required.".to_owned()),
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(8.0))
                        .child(
                            components::secondary_button("acp-test", "Test connection").on_click(
                                cx.listener(|_s, _: &ClickEvent, _, cx| {
                                    ui_state().lock().acp_test_status =
                                        Some("Handshake OK · stdio ready on This Mac".to_owned());
                                    cx.notify();
                                }),
                            ),
                        )
                        .child(
                            components::primary_button("acp-connect", "Connect harness").on_click(
                                cx.listener(|_s, _: &ClickEvent, _, cx| {
                                    ui_state().lock().acp_test_status =
                                        Some("Connected Lab runner · 1/1 account".to_owned());
                                    cx.notify();
                                }),
                            ),
                        ),
                ),
        );

    let local_v1 = div()
        .mx(px(20.0))
        .mt(px(14.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    components::text(
                        theme::size::NODE_TITLE + bump,
                        theme::INK,
                        "Local Endpoint (/v1)",
                    )
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::RUNNING_DOT,
                    "OpenAI /v1 · Anthropic /v1/messages",
                )),
        )
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "llama-server · vLLM · SGLang · MLX · LM Studio · Ollama",
        ))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::BODY,
            "vLLM · Studio (Tailscale) · Qwen4-35B-A3B · 3/4 slots · 89% cache",
        ))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            "/v1/models auto-discovery · No cloud sign-in",
        ));

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(header)
        .child(grid)
        .child(custom_acp)
        .child(local_v1)
        .into_any_element()
}

fn field_box(label: &'static str, value: &'static str, bump: f32) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(components::section_label(label))
        .child(
            div()
                .flex()
                .items_center()
                .h(px(32.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .bg(theme::RAISED)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::mono(
                    theme::size::MONO_LOG + bump,
                    theme::INK,
                    value,
                )),
        )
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

fn render_roles(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let roles: [&str; 12] = [
        "Coordinator",
        "Lead",
        "Implementer",
        "Reviewer",
        "Tester",
        "Watcher",
        "Probe",
        "Research",
        "Architect",
        "Release",
        "Docs",
        "Security",
    ];

    let selected_role_initial = ui_state().lock().selected_role.clone();
    let selected_role_key_initial = selected_role_initial.to_ascii_lowercase();
    if let Some(pol) = find_policy_for_role(&session.snapshot, &selected_role_key_initial) {
        ensure_fallback_entries_fetched(session, pol, cx);
    }

    let (
        selected_role,
        scope,
        draft,
        chain_fetching,
        pool_sticky,
        pool_brief_limit,
        pool_tier1,
        dev_sim_open,
    ) = {
        let mut st = ui_state().lock();
        let role = st.selected_role.clone();
        let role_key = role.to_ascii_lowercase();
        let role_pol = find_policy_for_role(&session.snapshot, &role_key);
        let snap_rev = role_pol
            .and_then(|p| p.r#ref.as_ref())
            .map_or(0, |r| r.revision);
        let policy_id = role_pol
            .and_then(|p| p.r#ref.as_ref())
            .map(|r| r.id.clone());
        let fetching = policy_id.as_ref().is_some_and(|id| {
            st.fallback_entries_fetching
                .contains(&(id.clone(), snap_rev))
        });
        let cached_for_policy = policy_id
            .as_deref()
            .and_then(|id| st.fallback_entries_cache.get(id))
            .filter(|c| c.revision == snap_rev)
            .cloned();
        let needs_hydrate = match st.role_drafts.get(&role_key) {
            None => true,
            Some(d) => !d.dirty && d.loaded_revision != snap_rev,
        };
        if needs_hydrate {
            st.role_drafts.insert(
                role_key.clone(),
                hydrate_policy_draft_with_entries(
                    &session.snapshot,
                    &role_key,
                    cached_for_policy.as_ref(),
                ),
            );
        } else if let (Some(pol), Some(cached)) = (role_pol, cached_for_policy.as_ref())
            && let Some(d) = st.role_drafts.get_mut(&role_key)
            && !d.chain_dirty
            && d.entries_loaded_revision != Some(cached.revision)
        {
            apply_cached_fallback_entries(&session.snapshot, pol, cached, d);
        }
        let current_draft = st.role_drafts.get(&role_key).cloned().unwrap_or_default();
        (
            role,
            st.guidelines_scope,
            current_draft,
            fetching,
            st.pool_sticky_cache,
            st.pool_keep_brief_rate_limit,
            st.pool_exhaust_tier1,
            st.dev_sim_open,
        )
    };

    let selected_role_key = selected_role.to_ascii_lowercase();
    let chain_ready = chain_edits_ready(&session.snapshot, &selected_role_key, &draft);
    let disabled_chain_tip = chain_disabled_tooltip(chain_fetching);
    let policy_rev = find_policy_for_role(&session.snapshot, &selected_role_key)
        .and_then(|p| p.r#ref.as_ref())
        .map_or(draft.loaded_revision.max(1), |r| r.revision.max(1));

    let chain = draft.chain.clone();
    let on_macro_quota = draft.on_macro_quota;
    let outage_after_secs = draft.outage_after_secs;
    let on_model_error = draft.on_model_error;
    let on_offline_use_local = draft.on_offline_use_local;
    let failback_policy = draft.failback_policy;

    let role_list = div()
        .flex()
        .flex_col()
        .flex_none()
        .w(px(220.0))
        .h_full()
        .bg(theme::NAV)
        .border_r_1()
        .border_color(theme::HAIRLINE)
        .py(px(10.0))
        .gap(px(2.0))
        .child(
            components::section_label("ROLES · 12")
                .px(px(14.0))
                .pb(px(6.0)),
        )
        .children(roles.into_iter().map(|role| {
            let active = selected_role == role;
            let role_owned = role.to_owned();
            let role_key = role.to_ascii_lowercase();
            div()
                .id(SharedString::from(format!("role-item-{role}")))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .h(px(32.0))
                .mx(px(8.0))
                .px(px(10.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .bg(if active { theme::RAISED } else { theme::NAV })
                .border_1()
                .border_color(if active { theme::CARD_EDGE } else { theme::NAV })
                .child(components::icon(
                    theme::role_icon_name(&role_key),
                    14.0,
                    if active { theme::INK } else { theme::TERTIARY },
                ))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        if active { theme::INK } else { theme::MUTED },
                        role,
                    )
                    .font_weight(if active {
                        FontWeight::MEDIUM
                    } else {
                        FontWeight::NORMAL
                    }),
                )
                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                    ui_state().lock().selected_role = role_owned.clone();
                    cx.notify();
                }))
        }));

    let can_add_fallback =
        chain_ready && next_snapshot_fallback_candidate(&session.snapshot, &draft).is_some();
    let has_saveable_route = !draft.chain.is_empty()
        || find_policy_for_role(&session.snapshot, &selected_role_key)
            .and_then(|p| p.primary.as_ref())
            .is_some();
    let add_role_key = selected_role_key.clone();
    let save_role_name = selected_role.clone();
    let save_role_key = selected_role_key.clone();
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .pb(px(10.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .min_w_0()
                .child(components::role_tile(&selected_role_key))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(components::heading(
                                    theme::size::HEADING + bump,
                                    selected_role.clone(),
                                ))
                                .child(components::pill_chip("High · Native steer", true)),
                        )
                        .child(components::metadata(
                            theme::size::CHROME_SMALL + bump,
                            format!("Thread → Role → Pool · Revision {policy_rev}"),
                        )),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .gap(px(8.0))
                .child(if can_add_fallback {
                    components::secondary_button("chain-add", "Add fallback")
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            let d = st.role_drafts.entry(add_role_key.clone()).or_default();
                            if try_add_fallback_entry(&s.snapshot, &add_role_key, d) {
                                cx.notify();
                            }
                        }))
                        .into_any_element()
                } else {
                    let tip = if !chain_ready {
                        disabled_chain_tip
                    } else {
                        "No additional discovered model routes available"
                    };
                    components::disabled_cta("chain-add-loading", "Add fallback", tip)
                        .into_any_element()
                })
                .child(if has_saveable_route {
                    components::primary_button("chain-save", "Save")
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            let current_draft = {
                                let mut st = ui_state().lock();
                                let d = st.role_drafts.entry(save_role_key.clone()).or_default();
                                let snap = d.clone();
                                d.dirty = false;
                                d.chain_dirty = false;
                                snap
                            };
                            let (policy, entries) = build_fallback_policy_save(
                                &s.snapshot,
                                &save_role_name,
                                &current_draft,
                            );
                            s.set_fallback_policy(policy, entries, cx);
                        }))
                        .into_any_element()
                } else {
                    components::disabled_cta(
                        "chain-save-empty",
                        "Save",
                        "Add a route before saving this role policy",
                    )
                    .into_any_element()
                }),
        );

    let chain_role_key = selected_role_key.clone();
    let mut chain_list = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(components::section_label("TIER 2 · ORDERED FALLBACK CHAIN"));
    if chain.is_empty() {
        chain_list = chain_list.child(
            div()
                .px(px(12.0))
                .py(px(10.0))
                .rounded(px(7.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    "No fallback routes configured for this role yet.",
                )),
        );
    } else {
        chain_list = chain_list.children(chain.into_iter().enumerate().map(|(idx, entry)| {
            let rk_up = chain_role_key.clone();
            let rk_down = chain_role_key.clone();
            let rk_rm = chain_role_key.clone();
            let mode_tag = match entry.execution_mode {
                v1::RouteExecutionMode::LocalExecution => "Local execution",
                v1::RouteExecutionMode::RemoteInferenceLocalExecution => {
                    "Remote inference · Local execution"
                }
            };
            let meter_color = entry
                .health_meter
                .strip_suffix('%')
                .and_then(|raw| raw.parse::<u32>().ok())
                .map_or(theme::MUTED, |pct| {
                    if pct >= 95 {
                        theme::DANGER
                    } else if pct >= 60 {
                        theme::NEEDS_YOU_DOT
                    } else {
                        theme::RUNNING_DOT
                    }
                });
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(10.0))
                .h(px(40.0))
                .px(px(12.0))
                .rounded(px(7.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .min_w_0()
                        .flex_1()
                        .overflow_hidden()
                        .child(
                            components::mono(
                                theme::size::MONO_COUNTER + bump,
                                theme::ACCENT,
                                format!("{}.", idx + 1),
                            )
                            .flex_none(),
                        )
                        .child(
                            components::title(theme::size::CHROME + bump, entry.display_label)
                                .truncate(),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_none()
                                .items_center()
                                .gap(px(5.0))
                                .h(px(20.0))
                                .px(px(7.0))
                                .rounded(px(5.0))
                                .bg(theme::RAISED)
                                .border_1()
                                .border_color(theme::HAIRLINE)
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::BODY,
                                    entry.pool_badge,
                                ))
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    meter_color,
                                    entry.health_meter,
                                )),
                        )
                        .child(
                            components::metadata(theme::size::CHROME_SMALL + bump, mode_tag)
                                .truncate(),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .flex_none()
                        .gap(px(4.0))
                        .child(if chain_ready {
                            icon_button(
                                SharedString::from(format!("chain-up-{idx}")),
                                "arrow-up",
                                "Move fallback up",
                            )
                            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                let mut st = ui_state().lock();
                                let d = st.role_drafts.entry(rk_up.clone()).or_default();
                                if try_move_fallback_up(&s.snapshot, &rk_up, d, idx) {
                                    cx.notify();
                                }
                            }))
                            .into_any_element()
                        } else {
                            disabled_icon_button(
                                SharedString::from(format!("chain-up-loading-{idx}")),
                                "arrow-up",
                                disabled_chain_tip,
                            )
                            .into_any_element()
                        })
                        .child(if chain_ready {
                            icon_button(
                                SharedString::from(format!("chain-down-{idx}")),
                                "arrow-down",
                                "Move fallback down",
                            )
                            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                let mut st = ui_state().lock();
                                let d = st.role_drafts.entry(rk_down.clone()).or_default();
                                if try_move_fallback_down(&s.snapshot, &rk_down, d, idx) {
                                    cx.notify();
                                }
                            }))
                            .into_any_element()
                        } else {
                            disabled_icon_button(
                                SharedString::from(format!("chain-down-loading-{idx}")),
                                "arrow-down",
                                disabled_chain_tip,
                            )
                            .into_any_element()
                        })
                        .child(if chain_ready {
                            icon_button(
                                SharedString::from(format!("chain-remove-{idx}")),
                                "x",
                                "Remove fallback",
                            )
                            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                let mut st = ui_state().lock();
                                let d = st.role_drafts.entry(rk_rm.clone()).or_default();
                                if try_remove_fallback_entry(&s.snapshot, &rk_rm, d, idx) {
                                    cx.notify();
                                }
                            }))
                            .into_any_element()
                        } else {
                            disabled_icon_button(
                                SharedString::from(format!("chain-remove-loading-{idx}")),
                                "x",
                                disabled_chain_tip,
                            )
                            .into_any_element()
                        }),
                )
        }));
    }

    let rk_macro = selected_role_key.clone();
    let rk_outage = selected_role_key.clone();
    let rk_model = selected_role_key.clone();
    let rk_offline = selected_role_key.clone();
    let triggers = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(components::section_label("TRIGGER RULES"))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.0))
                .child(
                    div()
                        .id("trig-macro")
                        .cursor_pointer()
                        .child(components::pill_chip(
                            "Macro quota exhausted",
                            on_macro_quota,
                        ))
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            let d = st.role_drafts.entry(rk_macro.clone()).or_default();
                            d.on_macro_quota = !d.on_macro_quota;
                            d.dirty = true;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("trig-outage")
                        .cursor_pointer()
                        .child(components::pill_chip(
                            match outage_after_secs {
                                Some(s) => format!("Provider outage · {s}s"),
                                None => "Provider outage · Off".to_owned(),
                            },
                            outage_after_secs.is_some(),
                        ))
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            let d = st.role_drafts.entry(rk_outage.clone()).or_default();
                            d.outage_after_secs = next_outage_secs(d.outage_after_secs);
                            d.dirty = true;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("trig-model-err")
                        .cursor_pointer()
                        .child(components::pill_chip("Model error", on_model_error))
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            let d = st.role_drafts.entry(rk_model.clone()).or_default();
                            d.on_model_error = !d.on_model_error;
                            d.dirty = true;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("trig-offline")
                        .cursor_pointer()
                        .child(components::pill_chip(
                            "Offline → Local GPU",
                            on_offline_use_local,
                        ))
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            let d = st.role_drafts.entry(rk_offline.clone()).or_default();
                            d.on_offline_use_local = !d.on_offline_use_local;
                            d.dirty = true;
                            cx.notify();
                        })),
                ),
        );

    let failback_options: [(v1::FailbackPolicy, &'static str); 3] = [
        (
            v1::FailbackPolicy::FailbackNewAgentsImmediately,
            "New agents immediately",
        ),
        (v1::FailbackPolicy::FailbackNextTurn, "Next safe turn"),
        (v1::FailbackPolicy::FailbackManual, "Manual confirm"),
    ];
    let rk_fb_base = selected_role_key.clone();
    let switch_back_bar = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(components::section_label("SWITCH BACK POLICY"))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .children(failback_options.into_iter().map(|(fp, label)| {
                    let rk_fb = rk_fb_base.clone();
                    div()
                        .id(SharedString::from(format!("switch-back-{label}")))
                        .cursor_pointer()
                        .child(components::pill_chip(label, failback_policy == fp))
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            let d = st.role_drafts.entry(rk_fb.clone()).or_default();
                            d.failback_policy = fp;
                            d.dirty = true;
                            cx.notify();
                        }))
                })),
        )
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            match failback_policy {
                v1::FailbackPolicy::FailbackNewAgentsImmediately => {
                    "New spawns return to primary on green while active fallback pins stay intact for prompt cache."
                }
                v1::FailbackPolicy::FailbackNextTurn => {
                    "Eligible work switches back at the next safe turn boundary."
                }
                v1::FailbackPolicy::FailbackManual => {
                    "Fallback pins remain until you confirm switching back."
                }
            },
        ));

    let pool_rules = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(components::section_label("POOL RULES"))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(6.0))
                .child(
                    div()
                        .id("pool-rule-sticky")
                        .cursor_pointer()
                        .child(components::pill_chip(
                            "Sticky pin per subagent",
                            pool_sticky,
                        ))
                        .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            st.pool_sticky_cache = !st.pool_sticky_cache;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("pool-rule-brief-limit")
                        .cursor_pointer()
                        .child(components::pill_chip(
                            "Retain pin on brief rate limits",
                            pool_brief_limit,
                        ))
                        .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            st.pool_keep_brief_rate_limit = !st.pool_keep_brief_rate_limit;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("pool-rule-tier1")
                        .cursor_pointer()
                        .child(components::pill_chip(
                            "Exhaust pool before Tier 2",
                            pool_tier1,
                        ))
                        .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                            let mut st = ui_state().lock();
                            st.pool_exhaust_tier1 = !st.pool_exhaust_tier1;
                            cx.notify();
                        })),
                ),
        );

    let guidelines_preview = match scope {
        GuidelinesScope::Global => {
            "Prefer smallest diff that satisfies the contract. Keep prompt cache warm across follow-ups."
        }
        GuidelinesScope::Repository => {
            "Run targeted crate checks before handback. Keep WAL ownership strictly on the origin machine."
        }
        GuidelinesScope::RootTree => {
            "Coordinate file ownership with sibling lanes before modifying shared routing contracts."
        }
    };

    let guidelines = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .pt(px(4.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label("GUIDELINES"))
                .child(
                    div().flex().flex_row().gap(px(6.0)).children(
                        [
                            (GuidelinesScope::Global, "Global"),
                            (GuidelinesScope::Repository, "Repository"),
                            (GuidelinesScope::RootTree, "Root tree"),
                        ]
                        .into_iter()
                        .map(|(sc, label)| {
                            div()
                                .id(SharedString::from(format!("guide-scope-{label}")))
                                .cursor_pointer()
                                .child(components::pill_chip(label, scope == sc))
                                .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                                    ui_state().lock().guidelines_scope = sc;
                                    cx.notify();
                                }))
                        }),
                    ),
                ),
        )
        .child(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::BODY,
                            format!("Atlas · Revision {policy_rev}"),
                        ))
                        .child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(4.0))
                                .bg(theme::STATUS_POSITIVE)
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    theme::RUNNING_DOT,
                                    "+2 / −1 vs Global",
                                )),
                        ),
                )
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    guidelines_preview,
                )),
        );

    let mut right = div()
        .id("roles-editor-scroll")
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .overflow_y_scroll()
        .p(px(18.0))
        .gap(px(12.0))
        .child(header)
        .child(chain_list)
        .child(triggers)
        .child(switch_back_bar)
        .child(pool_rules)
        .child(guidelines);

    if session.dev_mode && session.is_shadow() {
        let mut disclosure = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .pt(px(6.0))
            .border_t_1()
            .border_color(theme::HAIRLINE)
            .child(
                div()
                    .id("dev-sim-disclosure")
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .h(px(28.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::PANEL))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .child(components::icon(
                                if dev_sim_open {
                                    "chevron-down"
                                } else {
                                    "chevron-right"
                                },
                                12.0,
                                theme::MUTED,
                            ))
                            .child(components::metadata(
                                theme::size::CHROME_SMALL + bump,
                                "Dev fault simulator",
                            )),
                    )
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::TERTIARY,
                        "--dev",
                    ))
                    .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
                        let mut st = ui_state().lock();
                        st.dev_sim_open = !st.dev_sim_open;
                        cx.notify();
                    })),
            );

        if dev_sim_open {
            disclosure = disclosure.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .p(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme::STATUS_WARN)
                    .border_1()
                    .border_color(theme::RECONNECT)
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::RECONNECT,
                        "FAULT INJECTION",
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(
                                components::secondary_button("sim-outage", "Outage")
                                    .h(px(24.0))
                                    .px(px(8.0))
                                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                        s.inject_scenario(
                                            ScenarioInput::ProviderOutage {
                                                account_key: ACCOUNT_NORTH.to_owned(),
                                            },
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                components::secondary_button("sim-429", "Brief rate limit")
                                    .h(px(24.0))
                                    .px(px(8.0))
                                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                        s.inject_scenario(
                                            ScenarioInput::MicroRateLimit {
                                                account_key: ACCOUNT_NORTH.to_owned(),
                                                retry_after_ms: 4_000,
                                            },
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                components::secondary_button("sim-macro", "Macro Quota")
                                    .h(px(24.0))
                                    .px(px(8.0))
                                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                        s.inject_scenario(
                                            ScenarioInput::MacroQuotaExhausted {
                                                account_key: ACCOUNT_NORTH.to_owned(),
                                            },
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                components::secondary_button("sim-restore", "Restore Green")
                                    .h(px(24.0))
                                    .px(px(8.0))
                                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                                        s.inject_scenario(
                                            ScenarioInput::ProviderRecovered {
                                                account_key: ACCOUNT_NORTH.to_owned(),
                                            },
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            );
        }
        right = right.child(disclosure);
    }

    div()
        .flex()
        .flex_row()
        .flex_1()
        .min_h_0()
        .child(role_list)
        .child(right)
        .into_any_element()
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
        UsageScope::Thread => "Active thread",
        UsageScope::Tree => "Active tree",
        UsageScope::Account => "Selected account",
        UsageScope::Provider => "Selected provider",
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
        UsageScope::Thread => {
            snapshot.delegation_efficiency_scoped(None, active_agent_id, None, None)
        }
        // The Tree page renders the ROI cards instead, so it never pays for the usage scan.
        UsageScope::Tree => DelegationEfficiency::default(),
        UsageScope::Account => match selected_account_key {
            Some(account_key) => {
                snapshot.delegation_efficiency_scoped(None, None, Some(account_key), None)
            }
            None => DelegationEfficiency::default(),
        },
        UsageScope::Provider => snapshot.delegation_efficiency_scoped(
            None,
            None,
            None,
            (!selected_harness.is_empty()).then_some(selected_harness),
        ),
    }
}

fn render_delegation_efficiency_card(eff: &DelegationEfficiency, bump: f32) -> gpui::Stateful<Div> {
    let empty = eff.actual_total_tokens == 0
        && eff.planned_lane_count == 0
        && eff.adhoc_lane_count == 0
        && eff.resolved_spec_decisions == 0
        && eff.open_spec_decisions == 0;
    let card = div()
        .id("usage-delegation-efficiency-card")
        .mx(px(20.0))
        .mt(px(16.0))
        .p(px(16.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label(
                    "DELEGATION & PLANNING EFFICIENCY",
                ))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    if empty {
                        "Awaiting telemetry".to_owned()
                    } else {
                        format!(
                            "{} active {} · {} planned {}",
                            eff.active_agent_count,
                            if eff.active_agent_count == 1 {
                                "agent"
                            } else {
                                "agents"
                            },
                            eff.planned_lane_count,
                            if eff.planned_lane_count == 1 {
                                "lane"
                            } else {
                                "lanes"
                            }
                        )
                    },
                )),
        );

    if empty {
        return card.child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            "No token samples or planned lane telemetry recorded yet. Efficiency metrics populate automatically as agents complete turns and review gates.",
        ));
    }

    let delegation_section = {
        let mut sec = div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .p(px(12.0))
            .rounded(px(6.0))
            .bg(theme::RAISED)
            .border_1()
            .border_color(theme::HAIRLINE)
            .child(components::section_label(
                "DELEGATION SAVINGS (COUNTERFACTUAL EST.)",
            ));
        if eff.actual_total_tokens > 0 {
            let actual_cost = format_efficiency_recorded_cost(eff);
            let actual_line = format!(
                "Recorded: {} tok ({actual_cost})",
                format_tokens(eff.actual_total_tokens),
            );
            let est_cost = format_efficiency_estimated_cost(eff);
            let counterfactual_line = format!(
                "Est. 1-thread: ~{} tok ({est_cost}) · ~{}% fewer input tokens",
                format_tokens(eff.estimated_single_thread_tokens),
                eff.input_token_savings_pct,
            );
            let footnote = if eff.usage_pages_complete {
                "Counterfactual 1-thread token estimate derived from recorded per-agent turn deltas."
            } else {
                "Counterfactual 1-thread estimate from currently loaded usage pages (more pages pending)."
            };
            sec = sec
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(10.0))
                        .child(components::mono(
                            theme::size::CHROME + bump,
                            theme::INK,
                            actual_line,
                        ))
                        .child(components::mono(
                            theme::size::CHROME_SMALL + bump,
                            theme::MUTED,
                            "vs",
                        ))
                        .child(components::mono(
                            theme::size::CHROME + bump,
                            theme::RUNNING_DOT,
                            counterfactual_line,
                        )),
                )
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    footnote,
                ));
        } else {
            sec = sec.child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "No token samples recorded yet.",
            ));
        }
        sec
    };

    let planned_pass_text = format_first_pass_approval(
        "Planned",
        eff.planned_first_pass_count,
        eff.planned_reviewed_count,
        eff.planned_first_pass_pct,
        eff.planned_avg_rounds_tenths,
    );
    let adhoc_pass_text = format_first_pass_approval(
        "Ad-hoc",
        eff.adhoc_first_pass_count,
        eff.adhoc_reviewed_count,
        eff.adhoc_first_pass_pct,
        eff.adhoc_avg_rounds_tenths,
    );

    let spec_decisions_label =
        format_spec_decisions_summary(eff.resolved_spec_decisions, eff.open_spec_decisions);
    let verified_locks_label =
        format_verified_lanes_and_locks(eff.delta_review_saves, eff.file_lock_collisions);

    let spec_row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::MUTED,
            "Spec decisions",
        ))
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            if eff.resolved_spec_decisions > 0 && eff.open_spec_decisions == 0 {
                theme::RUNNING_DOT
            } else {
                theme::BODY
            },
            spec_decisions_label,
        ));

    let planning_section = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .rounded(px(6.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::HAIRLINE)
        .child(components::section_label(
            "PLANNING EFFICIENCY (RECORDED WORKSPACE TELEMETRY)",
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "First-pass approval rate",
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            if eff.planned_reviewed_count > 0 {
                                theme::RUNNING_DOT
                            } else {
                                theme::MUTED
                            },
                            planned_pass_text,
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            theme::TERTIARY,
                            "vs",
                        ))
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            if eff.adhoc_reviewed_count > 0 {
                                theme::BODY
                            } else {
                                theme::MUTED
                            },
                            adhoc_pass_text,
                        )),
                ),
        )
        .child(spec_row)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    "Verified lanes & file locks",
                ))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::BODY,
                    verified_locks_label,
                )),
        );

    card.child(delegation_section).child(planning_section)
}

const ROI_NO_DATA: &str = "—";
const ROI_MIN_STRATUM_N: u64 = 10;
const ROI_COUNTERFACTUAL_NOTE: &str = "Counterfactuals are estimates and assume 0% compaction-amnesia rework. They need per-call usage telemetry and show — until it exists.";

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
        .then(|| format!("{} · partial", usage_scope_label(UsageScope::Tree)));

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
            label: "TOKENS & CONTEXT",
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
                label: "OBSERVED SPEND",
                value: format_cost_micros(s.observed_cost_micros),
                sub: [format!(
                    "Coord {} ({}) · Workers {}",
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
            label: "OBSERVED SPEND",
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
                label: "ROUTING SAVINGS (OBSERVED)",
                value: format!("{} {verb}{pct}", format_cost_micros(delta)),
                sub: vec!["vs running same tokens on root model".to_owned()],
            }
        }
        None => RoiCard {
            label: "ROUTING SAVINGS (OBSERVED)",
            value: ROI_NO_DATA.to_owned(),
            sub: vec!["Single-model run or no root-model pricing".to_owned()],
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
            let avoided = if s.compactions_avoided_200k > 0 {
                format!("{} compactions avoided (est.)", s.compactions_avoided_200k)
            } else {
                format!("Compactions avoided: {ROI_NO_DATA}")
            };
            let vs_one_thread = match (
                u64::try_from(s.context_counterfactual_mid_micros)
                    .ok()
                    .filter(|m| *m > 0),
                s.observed_cost_micros,
            ) {
                (Some(mid), observed) if observed > 0 => {
                    let diff = i128::from(mid) - i128::from(observed);
                    format!(
                        "Est. vs 1-thread (367k): {}{}",
                        if diff >= 0 { "+" } else { "−" },
                        format_pct(
                            u64::try_from(diff.unsigned_abs()).unwrap_or(u64::MAX),
                            observed
                        )
                    )
                }
                _ => format!("Est. vs 1-thread (367k): {ROI_NO_DATA}"),
            };
            let fix_p50 = format!(
                "Mission fix P50: {} (n={})",
                s.repo_median_fix_round_micros
                    .map_or_else(|| ROI_NO_DATA.to_owned(), format_cost_micros),
                s.repo_fix_round_sample_count
            );
            RoiCard {
                label: "CONTEXT & SPEC HEALTH",
                value: format!("{} {catches}{spend}", s.spec_catches),
                sub: vec![avoided, vs_one_thread, fix_p50],
            }
        }
        None => RoiCard {
            label: "CONTEXT & SPEC HEALTH",
            value: ROI_NO_DATA.to_owned(),
            sub: vec!["No guardrail telemetry yet".to_owned()],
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
            label: "TOKENS",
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
            label: "PROMPT CACHE",
            value: if total_tokens > 0 {
                format!("{cached_pct}% cached")
            } else {
                "—".to_owned()
            },
            sub: vec![format_tokens(eff.actual_cached_tokens)],
        },
        RoiCard {
            label: "SPEND",
            value: spend_val,
            sub: vec![spend_sub],
        },
        RoiCard {
            label: "DELEGATION SAVINGS (EST.)",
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
            "Auto-compact 200k (LB)",
            cf(|s| s.context_counterfactual_low_micros),
        ),
        (
            "Extended 367k (Mid)",
            cf(|s| s.context_counterfactual_mid_micros),
        ),
        (
            "1M Window (UB)",
            cf(|s| s.context_counterfactual_high_micros),
        ),
    ];

    let mut guardrails: Vec<(String, String)> = Vec::new();
    match summary {
        None => {
            for label in [
                "Spec pre-code catches",
                "Mission fix-round median",
                "Warm delta-review savings",
                "File-lock collisions prevented",
            ] {
                guardrails.push((label.to_owned(), ROI_NO_DATA.to_owned()));
            }
        }
        Some(s) => {
            guardrails.push((
                "Spec pre-code catches".to_owned(),
                format!(
                    "{} · {} spec spend",
                    s.spec_catches,
                    format_cost_micros(s.spec_spend_micros)
                ),
            ));
            guardrails.push((
                "Mission fix-round median".to_owned(),
                format!(
                    "{} (n={})",
                    s.repo_median_fix_round_micros
                        .map_or_else(|| ROI_NO_DATA.to_owned(), format_cost_micros),
                    s.repo_fix_round_sample_count
                ),
            ));
            guardrails.push((
                "Warm delta-review savings".to_owned(),
                s.paired_delta_review_savings_pct
                    .map_or_else(|| ROI_NO_DATA.to_owned(), |p| format!("{p:.1}% (paired)")),
            ));
            guardrails.push((
                "File-lock collisions prevented".to_owned(),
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
            "Stratified 1st-pass APPROVE".to_owned(),
            format!("{ROI_NO_DATA} (needs n ≥ {ROI_MIN_STRATUM_N} per side)"),
        ));
    }
    for b in strata {
        guardrails.push((
            format!("1st-pass APPROVE · {}", b.bucket_key),
            format!(
                "Planned {} vs Ad-hoc {}",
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

fn render_roi_drawer(
    drawer: RoiDrawer,
    open: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let toggle = div()
        .id("usage-roi-drawer-toggle")
        .cursor_pointer()
        .child(components::pill_chip("Methodology & breakdown", open))
        .on_click(cx.listener(|_s, _: &ClickEvent, _, cx| {
            let mut st = ui_state().lock();
            st.roi_drawer_open = !st.roi_drawer_open;
            drop(st);
            cx.notify();
        }));
    let mut card = div()
        .mx(px(20.0))
        .mt(px(16.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(div().flex().flex_row().child(toggle));
    if !open {
        return card;
    }
    let row = |label: String, value: String| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                label,
            ))
            .child(components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::BODY,
                value,
            ))
    };
    card = card.child(components::section_label(
        "1-THREAD COUNTERFACTUAL RANGE (EST.)",
    ));
    for (label, value) in drawer.counterfactuals {
        card = card.child(row(label.to_owned(), value));
    }
    card = card
        .child(components::metadata(
            theme::size::CHROME_SMALL + bump,
            ROI_COUNTERFACTUAL_NOTE,
        ))
        .child(components::section_label("PLAN & REVIEW GUARDRAILS"));
    for (label, value) in drawer.guardrails {
        card = card.child(row(label, value));
    }
    card
}

fn render_usage(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (scope, selected_harness, selected_account) = {
        let st = ui_state().lock();
        (
            st.usage_scope,
            st.selected_harness.clone(),
            st.selected_account.clone(),
        )
    };
    let scopes: [(UsageScope, &'static str); 4] = [
        (UsageScope::Thread, "Thread"),
        (UsageScope::Tree, "Tree"),
        (UsageScope::Account, "Account"),
        (UsageScope::Provider, "Provider"),
    ];

    let active_agent_id = session
        .inline_agent
        .as_ref()
        .map(|t| t.agent_id.clone())
        .or_else(|| session.selected_agent_id.clone())
        .or_else(|| session.coordinator_agent_id());
    let selected_account_key = resolve_selected_account_key(
        &session.snapshot,
        &selected_harness,
        selected_account.as_deref(),
    );
    let eff = scoped_delegation_efficiency(
        &session.snapshot,
        scope,
        active_agent_id.as_deref(),
        selected_account_key.as_deref(),
        &selected_harness,
    );
    let total_tokens = eff.actual_total_tokens;
    let cached_tokens = eff.actual_cached_tokens;
    let input_tokens = eff.actual_input_tokens;
    let output_tokens = total_tokens
        .saturating_sub(cached_tokens)
        .saturating_sub(input_tokens);

    let (cached_frac, input_frac, output_frac) = if total_tokens > 0 {
        let t = total_tokens as f32;
        (
            (cached_tokens as f32 / t).clamp(0.0, 1.0),
            (input_tokens as f32 / t).clamp(0.0, 1.0),
            (output_tokens as f32 / t).clamp(0.0, 1.0),
        )
    } else {
        (0.0, 0.0, 0.0)
    };
    let cached_pct = (cached_frac * 100.0).round() as u32;
    let input_pct = (input_frac * 100.0).round() as u32;
    let output_pct = (output_frac * 100.0).round() as u32;
    let spend_scope_sub = if eff.usage_pages_complete || eff.actual_total_tokens == 0 {
        usage_scope_label(scope).to_owned()
    } else {
        format!("{} · partial", usage_scope_label(scope))
    };

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .px(px(20.0))
        .py(px(14.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            components::text(theme::size::HEADING + bump, theme::INK, "Usage & cache")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(6.0))
                .children(scopes.into_iter().map(|(sc, label)| {
                    div()
                        .id(SharedString::from(format!("usage-scope-{label}")))
                        .cursor_pointer()
                        .child(components::pill_chip(label, scope == sc))
                        .on_click(cx.listener(move |_s, _: &ClickEvent, _, cx| {
                            ui_state().lock().usage_scope = sc;
                            cx.notify();
                        }))
                })),
        );

    if scope == UsageScope::Account && selected_account_key.is_none() {
        let harness_label = session
            .snapshot
            .harnesses
            .get(&selected_harness)
            .map(|h| h.label.as_str())
            .filter(|l| !l.is_empty())
            .unwrap_or("this harness");
        return div()
            .id("usage-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .pb(px(16.0))
            .child(header)
            .child(
                div()
                    .id("usage-account-empty")
                    .mx(px(20.0))
                    .mt(px(16.0))
                    .p(px(18.0))
                    .rounded(px(8.0))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(components::title(
                        theme::size::NODE_TITLE + bump,
                        "No connected accounts for this harness",
                    ))
                    .child(components::metadata(
                        theme::size::CHROME_SMALL + bump,
                        format!(
                            "Connect an account for {harness_label} or switch usage scope to inspect telemetry."
                        ),
                    )),
            )
            .into_any_element();
    }

    let roi_mode = scope == UsageScope::Tree;
    let roi_view = roi_mode.then(|| {
        let (fingerprint, breakdown) =
            cached_roi_inputs(&session.snapshot, &session.active_mission_id);
        ensure_roi_fetched(session, fingerprint, cx);
        let summary = session
            .snapshot
            .roi_summaries
            .get(&session.active_mission_id);
        (
            roi_cards(summary, &breakdown, !session.snapshot.usage_pages_complete),
            roi_drawer(summary),
            breakdown,
        )
    });

    let metrics: Vec<RoiCard> = match &roi_view {
        Some((cards, _, _)) => cards.to_vec(),
        None => scoped_usage_metrics(&eff, &spend_scope_sub).to_vec(),
    };

    let cards = div()
        .flex()
        .flex_row()
        .gap(px(12.0))
        .px(px(20.0))
        .pt(px(16.0))
        .children(metrics.into_iter().map(|card| {
            div()
                .flex_1()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(components::section_label(card.label))
                .child(
                    components::text(22.0 + bump, theme::INK, card.value)
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .children(card.sub.into_iter().map(|line| {
                    components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, line)
                }))
        }));

    let bar_segments: Vec<(Token, f32, String)> = match &roi_view {
        Some((_, _, breakdown)) => {
            let total = breakdown.total();
            breakdown
                .segments()
                .into_iter()
                .map(|seg| {
                    let text = if seg.tokens == 0 {
                        format!("{} —", seg.label)
                    } else {
                        format!(
                            "{} {}% ({})",
                            seg.label,
                            (seg.tokens as f64 * 100.0 / total.max(1) as f64).round() as u32,
                            format_tokens(seg.tokens)
                        )
                    };
                    (seg.color, seg.frac, text)
                })
                .collect()
        }
        None => vec![
            (
                theme::RUNNING_DOT,
                cached_frac,
                format!("Cached {cached_pct}% ({})", format_tokens(cached_tokens)),
            ),
            (
                theme::PRIMARY,
                input_frac,
                format!("Input {input_pct}% ({})", format_tokens(input_tokens)),
            ),
            (
                theme::ACCENT,
                output_frac,
                format!("Output {output_pct}% ({})", format_tokens(output_tokens)),
            ),
        ],
    };

    let handoff_note = session
        .snapshot
        .route_events
        .values()
        .find(|e| e.kind == Some(v1::RouteEventKind::Rollover as i32))
        .map(|e| {
            let from = session
                .snapshot
                .accounts
                .get(&e.from_account_key)
                .map_or(e.from_account_key.as_str(), |a| a.label.as_str());
            let to = session
                .snapshot
                .accounts
                .get(&e.to_account_key)
                .map_or(e.to_account_key.as_str(), |a| a.label.as_str());
            format!("Context handoff · {from} → {to}")
        })
        .unwrap_or_else(|| "No context handoffs".to_owned());

    let bar = div()
        .mx(px(20.0))
        .mt(px(16.0))
        .p(px(14.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(components::section_label(
                    "CACHE / INPUT / OUTPUT BREAKDOWN",
                ))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::NEEDS_YOU_DOT,
                    handoff_note,
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .w_full()
                .h(px(12.0))
                .rounded(px(4.0))
                .overflow_hidden()
                .bg(theme::TRACK)
                .children(
                    bar_segments
                        .iter()
                        .map(|(color, frac, _)| div().h_full().w(relative(*frac)).bg(*color)),
                ),
        )
        .child(div().flex().flex_row().flex_wrap().gap(px(16.0)).children(
            bar_segments.into_iter().map(|(color, _, text)| {
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .child(components::icon("circle-dot", 11.0, color))
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        color,
                        text,
                    ))
            }),
        ));

    let mut page = div()
        .id("usage-scroll")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .pb(px(16.0))
        .child(header)
        .child(cards)
        .child(bar);
    match roi_view {
        Some((_, drawer, _)) => {
            let open = ui_state().lock().roi_drawer_open;
            page = page.child(render_roi_drawer(drawer, open, bump, cx));
        }
        None => page = page.child(render_delegation_efficiency_card(&eff, bump)),
    }
    page.into_any_element()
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

fn render_mcp(session: &DesktopSession, bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
    ensure_mcp_servers_fetched(session, false, cx);
    let session_id = cx.entity_id();
    let (servers, loading, fetch_error, toggle_error, pending_toggles) = {
        let st = ui_state().lock();
        let entry = st.mcp_servers_cache.get(&session_id);
        (
            entry.map_or_else(Vec::new, |e| build_mcp_server_rows(&e.rows)),
            entry.is_some_and(|e| e.in_flight),
            entry.and_then(|e| e.fetch_error.clone()),
            entry.and_then(|e| e.toggle_error.clone()),
            entry.map(|e| e.pending_toggles.clone()).unwrap_or_default(),
        )
    };
    let env_id = &session.snapshot.environment_id;
    let env_label = session
        .snapshot
        .environments
        .get(env_id)
        .map(|e| e.name.clone())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| {
            if env_id.is_empty() {
                "Connected environment".to_owned()
            } else {
                env_id.clone()
            }
        });

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px(px(20.0))
        .py(px(14.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    components::text(theme::size::HEADING + bump, theme::INK, "MCP servers")
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::MUTED,
                    format!("{env_label} · {} configured", servers.len()),
                )),
        )
        .child(
            components::secondary_button("mcp-refresh", "Refresh").on_click(cx.listener(
                |s, _: &ClickEvent, _, cx| {
                    ensure_mcp_servers_fetched(s, true, cx);
                    cx.notify();
                },
            )),
        );

    let mut rows = div().flex().flex_col().p(px(20.0)).gap(px(10.0));
    if let Some(err) = fetch_error {
        rows = rows.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::STATUS_RED)
                .border_1()
                .border_color(theme::DANGER)
                .child(components::icon("circle-x", 13.0, theme::DANGER))
                .child(components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::DANGER,
                    err,
                )),
        );
    }
    if let Some(err) = toggle_error {
        rows = rows.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::STATUS_RED)
                .border_1()
                .border_color(theme::DANGER)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(components::icon("circle-x", 13.0, theme::DANGER))
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::DANGER,
                            err,
                        )),
                )
                .child(
                    components::secondary_button("mcp-toggle-error-dismiss", "Dismiss")
                        .h(px(22.0))
                        .px(px(8.0))
                        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                            dismiss_mcp_toggle_error(cx.entity_id());
                            cx.notify();
                        })),
                ),
        );
    }

    if servers.is_empty() {
        let empty_text = if loading {
            "Loading MCP servers…"
        } else {
            "No MCP servers configured on this environment."
        };
        rows = rows.child(
            div()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::metadata(
                    theme::size::CHROME_SMALL + bump,
                    empty_text,
                )),
        );
    } else {
        rows = rows.children(servers.into_iter().map(|server| {
            let toggle_key = server.server_key.clone();
            let next_enabled = !server.enabled;
            let is_toggling = pending_toggles.contains(&server.server_key);
            let toggle_label = if server.enabled { "Disable" } else { "Enable" };
            let tool_word = if server.tool_count == 1 {
                "tool"
            } else {
                "tools"
            };
            let detail = format!(
                "{} · {} {tool_word}",
                server.transport_label, server.tool_count
            );
            let toggle_action: AnyElement = if is_toggling {
                components::disabled_cta(
                    SharedString::from(format!("mcp-toggle-{}", server.server_key)),
                    "Updating…",
                    "Applying MCP server state change",
                )
                .into_any_element()
            } else {
                components::secondary_button(
                    SharedString::from(format!("mcp-toggle-{}", server.server_key)),
                    toggle_label,
                )
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    toggle_mcp_server_state(s, &toggle_key, next_enabled, cx);
                }))
                .into_any_element()
            };
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    components::text(
                                        theme::size::CHROME + bump,
                                        theme::INK,
                                        server.label,
                                    )
                                    .font_weight(FontWeight::MEDIUM),
                                )
                                .child(components::mono(
                                    theme::size::MONO_COUNTER + bump,
                                    match server.state_label {
                                        "Enabled" => theme::RUNNING_DOT,
                                        "Error" => theme::DANGER,
                                        _ => theme::DISABLED,
                                    },
                                    server.state_label,
                                )),
                        )
                        .child(components::text(
                            theme::size::CHROME_SMALL + bump,
                            theme::MUTED,
                            detail,
                        )),
                )
                .child(toggle_action)
        }));
    }

    div()
        .id("mcp-scroll")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .child(header)
        .child(rows)
        .into_any_element()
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
        assert_eq!(disc_rows[0].caps[0].level.label(), "Unverified");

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
            format_spend_metric(&tree_eff, "Active tree"),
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
            format_spend_metric(&account_eff, "Selected account"),
            ("$1.40".to_owned(), "Selected account".to_owned())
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
        assert_eq!(usage_scope_label(UsageScope::Thread), "Active thread");
        assert_eq!(usage_scope_label(UsageScope::Tree), "Active tree");
        assert_eq!(usage_scope_label(UsageScope::Account), "Selected account");
        assert_eq!(usage_scope_label(UsageScope::Provider), "Selected provider");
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
            [
                "TOKENS & CONTEXT",
                "OBSERVED SPEND",
                "ROUTING SAVINGS (OBSERVED)",
                "CONTEXT & SPEC HEALTH",
            ]
        );
        assert_eq!(cards[0].value, "151.10M in · 1.90M out");
        assert_eq!(cards[0].sub, ["96% cached · 0 compactions observed"]);
        assert_eq!(cards[1].value, "$56.45");
        assert_eq!(cards[1].sub, ["Coord $8.18 (14%) · Workers $48.27"]);
        assert_eq!(cards[2].value, "$17.83 saved (24%)");
        assert_eq!(cards[2].sub, ["vs running same tokens on root model"]);
        assert_eq!(cards[3].value, "3 spec catches ($0.52)");
        assert_eq!(
            cards[3].sub,
            [
                "22 compactions avoided (est.)",
                "Est. vs 1-thread (367k): +33%",
                "Mission fix P50: $3.51 (n=7)",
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
            [
                "Compactions avoided: —",
                "Est. vs 1-thread (367k): —",
                "Mission fix P50: $3.51 (n=7)",
            ]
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
            Some("Active tree · partial")
        );
        assert_eq!(
            partial[1].sub.last().map(String::as_str),
            Some("Active tree · partial")
        );
        let complete = roi_cards(Some(&populated_roi()), &populated_usage(), false);
        assert_eq!(complete[0].sub.len(), 1);
        assert_eq!(complete[1].sub.len(), 1);
        let no_usage = roi_cards(None, &UsageBreakdown::default(), true);
        assert!(
            no_usage
                .iter()
                .all(|c| c.sub.iter().all(|l| !l.contains("partial")))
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
                ("Auto-compact 200k (LB)", "$60.00".to_owned()),
                ("Extended 367k (Mid)", "$75.00".to_owned()),
                ("1M Window (UB)", "$90.00".to_owned()),
            ]
        );
        let lookup = |label: &str| {
            drawer
                .guardrails
                .iter()
                .find(|(l, _)| l == label)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(lookup("Warm delta-review savings"), Some("31.5% (paired)"));
        assert_eq!(lookup("File-lock collisions prevented"), Some("4"));
        assert_eq!(
            lookup("1st-pass APPROVE · 4-10"),
            Some("Planned 9/12 vs Ad-hoc —")
        );
        assert_eq!(lookup("1st-pass APPROVE · 1-3"), None);

        let empty = roi_drawer(None);
        assert_eq!(
            lookup_in(&empty, "Stratified 1st-pass APPROVE"),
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
        let cards = scoped_usage_metrics(&eff, "Active thread");
        assert_eq!(
            cards.each_ref().map(|c| c.label),
            [
                "TOKENS",
                "PROMPT CACHE",
                "SPEND",
                "DELEGATION SAVINGS (EST.)"
            ]
        );
        assert_eq!(cards[0].value, "1.0K total");
        assert_eq!(cards[0].sub, ["2 agents"]);
        assert_eq!(cards[1].value, "25% cached");
        assert_eq!(cards[2].value, "—");
    }
}
