//! Page state the routing views share, kept outside the session.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MatrixFilter {
    All,
    Connected,
    CustomAcp,
    Available,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GuidelinesScope {
    Global,
    Repository,
    RootTree,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum UsageScope {
    /// The open agent.
    Thread,
    /// The whole thread.
    #[default]
    Tree,
    Account,
    Provider,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PoolsSubTab {
    PinnedSubagents,
    HandoffLog,
}

pub(super) struct RoutingUiState {
    pub(super) selected_harness: String,
    #[allow(
        dead_code,
        reason = "the provider page still writes it; Usage has its own picker"
    )]
    pub(super) selected_account: Option<String>,
    pub(super) handoff_mode: &'static str,
    pub(super) pools_sub_tab: PoolsSubTab,
    pub(super) pools_show_all_pins: bool,
    pub(super) expanded_account_actions: Option<String>,
    pub(super) force_migrate_target: Option<(String, String, String, usize)>,
    pub(super) matrix_filter: MatrixFilter,
    pub(super) matrix_show_all: bool,
    pub(super) matrix_search_subscribed: Option<EntityId>,
    pub(super) capabilities_cache: HashMap<String, Vec<v1::Capability>>,
    pub(super) capabilities_fetched_rev: Option<u64>,
    pub(super) selected_cell: (String, usize),
    pub(super) selected_role: String,
    pub(super) guidelines_scope: GuidelinesScope,
    pub(super) role_drafts: HashMap<(EntityId, String), PolicyDraft>,
    pub(super) fallback_entries_cache: HashMap<String, CachedFallbackEntries>,
    pub(super) fallback_entries_fetching: HashSet<(String, u64)>,
    pub(super) pool_sticky_cache: bool,
    pub(super) pool_keep_brief_rate_limit: bool,
    pub(super) pool_exhaust_tier1: bool,
    pub(super) mcp_servers_cache: HashMap<EntityId, CachedMcpServers>,
    pub(super) roi_fetch: Option<RoiFetch>,
    pub(super) roi_fingerprint_cache: Option<(String, u64, RoiFingerprint)>,
    pub(super) usage_breakdown_cache: Option<(String, RoiFingerprint, UsageBreakdown)>,
    pub(super) add_source_forms: HashMap<EntityId, AddSourceForm>,
    pub(super) add_source_submissions: HashMap<EntityId, AddSourceSubmissionEntry>,
    pub(super) local_login_states: HashMap<EntityId, LocalLoginEntry>,
    pub(super) cooldown_tickers: HashMap<EntityId, CooldownTickerState>,
}

impl Default for RoutingUiState {
    fn default() -> Self {
        Self {
            selected_harness: HARNESS_CODEX.to_owned(),
            selected_account: None,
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
            mcp_servers_cache: HashMap::new(),
            roi_fetch: None,
            roi_fingerprint_cache: None,
            usage_breakdown_cache: None,
            add_source_forms: HashMap::new(),
            add_source_submissions: HashMap::new(),
            local_login_states: HashMap::new(),
            cooldown_tickers: HashMap::new(),
        }
    }
}

pub(super) fn ui_state() -> &'static Mutex<RoutingUiState> {
    static STATE: OnceLock<Mutex<RoutingUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(RoutingUiState::default()))
}

pub fn set_selected_harness(harness_key: &str) {
    ui_state().lock().selected_harness = harness_key.to_owned();
}
