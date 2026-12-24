//! Accounts, Models and Usage: accounts, capability matrix, registry, roles, usage and MCP servers.

mod account_rows;
mod account_setup;
pub(in crate::views) mod accounts;
mod accounts_model;
mod accounts_table;
pub(in crate::views) mod add_account;
mod add_account_sign_in;
mod add_account_ways;
mod add_source;
mod add_source_draft;
mod add_source_submit;
mod cooldown;
pub(in crate::views) mod fault_simulator;
mod frame;
mod local_login;
pub(in crate::views) mod matrix;
mod matrix_data;
pub(in crate::views) mod mcp;
pub(in crate::views) mod models;
pub(in crate::views) mod models_menu;
mod models_rules;
mod models_state;
mod models_text;
mod pins;
mod pool_account;
mod pools;
pub(in crate::views) mod provider;
mod provider_supports;
mod providers;
pub(in crate::views) mod registry;
mod roi_cards;
mod roi_usage;
mod role_chain;
mod role_draft;
mod role_entries;
mod role_save;
mod roles;
#[cfg(test)]
mod safety_tests;
pub(in crate::views) mod search_facts;
mod sources;
mod state;
pub(in crate::views) mod usage;
mod usage_detail;
mod usage_metrics;
mod usage_subject;

pub use crate::mcp_servers::invalidate_mcp_cache;
pub(crate) use crate::providers::provider_title;
pub use account_rows::{
    QuotaBarModel, UnifiedAccountRow, build_unified_account_row, move_source_by_delta,
    reorder_source_ids, unified_account_rows_for_harness,
};
pub(in crate::views) use accounts_model::now_unix_secs;
pub(crate) use add_account_sign_in::capture_open_sign_in;
pub(crate) use add_source::{id_taken, prefill_account_name};
pub use add_source::{open_add_source_form, reset_add_account_for_test};
pub use add_source_draft::{AddSourceDraft, build_new_account_source};
pub use add_source_submit::{
    AddSourceSubmissionState, add_source_submission_state, reset_add_source_submission_state,
    submit_add_account_source,
};
pub use cooldown::{
    COOLDOWN_TICK_INTERVAL, cooldown_remaining_secs, ensure_cooldown_ticker,
    format_cooldown_countdown, reset_cooldown_ticker_for_test, rows_have_active_countdown,
    should_advance_cooldown_tick,
};
pub use local_login::{
    LocalLoginUiState, clear_local_login_state, local_login_state, trigger_local_account_login,
};
pub use mcp::{
    McpServerRow, build_mcp_server_rows, cached_mcp_servers_for_session, dismiss_mcp_toggle_error,
    mcp_fetch_count_for_session, mcp_pending_toggles_for_session, mcp_toggle_error_for_session,
    reset_mcp_cache_for_test, toggle_mcp_server_state,
};
pub use models_text::role_chain_text;
pub use pins::{RouteHistoryRow, build_route_history_rows};
pub(in crate::views) use providers::provider_name;
pub(in crate::views) use role_draft::has_unsaved_roles;
pub use role_draft::hydrate_role_fallback_chain;
pub use roles::{MODELS_COLUMNS, ModelsRow, models_rows};
pub use search_facts::UsageBy;
pub use state::set_selected_harness;

use std::collections::{HashMap, HashSet};
use std::path::Component;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use akort_client::shadow::atlas::{
    ACCOUNT_NORTH, AGENT_EVENTS, AGENT_MAP_VIEW, ENV_LOCAL, HARNESS_CLAUDE, HARNESS_CODEX,
    HARNESS_LOCAL_V1,
};
use akort_client::{Command, DelegationEfficiency, ScenarioInput, StoreSnapshot};
use chrono::DateTime;
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, CursorStyle, Div, EmptyView, Entity,
    EntityId, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px, relative,
};
use parking_lot::Mutex;

use account_rows::{account_pool_key, account_quota_display, account_source_kind};
use add_source::AddSourceForm;
use add_source_submit::{AddSourceSubmissionEntry, fail_add_source};
use cooldown::CooldownTickerState;
use local_login::LocalLoginEntry;
use matrix_data::{
    CapLevel, MATRIX_COLS, MatrixRowData, build_matrix_rows, built_in_notice, cap_level_glyph,
    ensure_capabilities_fetched,
};
use models_state::models_ui;
use roi_cards::{ROI_COUNTERFACTUAL_NOTE, RoiCard, RoiDrawer, roi_cards, roi_drawer};
use roi_usage::{
    RoiFetch, RoiFingerprint, UsageBreakdown, UsageSegment, cached_roi_inputs, ensure_roi_fetched,
    roi_fetch_failed,
};
use role_draft::{
    ChainDraft, PolicyDraft, chain_draft_to_route, chain_edits_ready, find_policy_for_role,
    ordered_chain, role_policy_base,
};
use role_entries::{
    CachedFallbackEntries, RouteList, apply_cached_fallback_entries,
    ensure_fallback_entries_fetched, route_list,
};
use state::{MatrixFilter, PoolsSubTab, UsageScope, ui_state};
use usage_metrics::{
    format_cost_micros, format_efficiency_estimated_cost, format_efficiency_recorded_cost,
    format_first_pass_approval, format_spec_decisions_summary, format_tokens,
    format_verified_lanes_and_locks, scoped_delegation_efficiency, scoped_usage_metrics,
    usage_scope_label,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::providers::normalize_account_harness;
use crate::session::{
    DesktopSession, ManagementView, PanelTab, ReceiptOutcome, SettingsPage, classify_receipt,
};
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme::{self, Token};
use crate::v1;
use crate::views::settings::approvals;
use crate::views::settings::widgets::{
    col, divided, notice, row, rows_card, setting_row, title_block,
};

// Matches `akort_proto::MIN_OUTAGE_FAILOVER_SECS`.
const MIN_OUTAGE_FAILOVER_SECS: u64 = 45;
