mod effort_row;
#[cfg(test)]
mod effort_tests;
mod view;

pub(super) use view::render_route_picker;

use std::time::{SystemTime, UNIX_EPOCH};

use akort_client::StoreSnapshot;
use gpui::{
    Context, Entity, EntityId, InteractiveElement, ScrollHandle, SharedString, Styled, Subscription,
};

use crate::v1;
use akort_ui_kit::layout::{LayoutMode, LayoutRects, Rect};
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::effort;
use akort_ui_session::session::{
    DesktopSession, HandoffContextMode, HandoffTiming, StagedHandoff, default_context_mode,
    resolve_agent_route_view,
};

use super::{OverlayUiStore, ROUTE_PICKER_H, ROUTE_PICKER_W, route_picker_rect};

/// Rendered height of an idle composer card, so the picker sits above it.
const COMPOSER_CARD_H: f32 = 104.0;
const HEADER_H: f32 = 42.0;
const SEARCH_H: f32 = 36.0;
const FOOTER_H: f32 = 112.0;
const EFFORT_H: f32 = 40.0;
const LIST_PAD: f32 = 8.0;
const LABEL_H: f32 = 26.0;
const ROW_H: f32 = 33.0;

pub(super) const ROUTE_PICKER_INPUT_KEY: &str = "route-picker-search";

pub(super) struct RoutePickerState {
    pub(super) was_open: bool,
    pub(super) pending_focus: bool,
    pub(super) search_query: String,
    pub(super) selected_index: usize,
    pub(super) timing: HandoffTiming,
    pub(super) context_mode: HandoffContextMode,
    /// Kept when the route changes; one its model does not publish is marked and blocks the switch.
    pub(super) effort: Option<String>,
    pub(super) open_gen: u64,
    pub(super) scroll_handle: ScrollHandle,
    pub(super) sub: Option<(EntityId, Subscription)>,
}

impl Default for RoutePickerState {
    fn default() -> Self {
        Self {
            was_open: false,
            pending_focus: false,
            search_query: String::new(),
            selected_index: 0,
            timing: HandoffTiming::default(),
            context_mode: HandoffContextMode::default(),
            effort: None,
            open_gen: 0,
            scroll_handle: ScrollHandle::new(),
            sub: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct RouteCandidate {
    pub(super) id: String,
    pub(super) harness_key: String,
    pub(super) harness_label: String,
    pub(super) model_key: String,
    pub(super) model_label: String,
    pub(super) account_key: String,
    pub(super) account_label: String,
    pub(super) pool_key: String,
    pub(super) environment_id: String,
    pub(super) execution_mode: v1::RouteExecutionMode,
    pub(super) effort_key: Option<String>,
    pub(super) quota_remaining_pct: Option<u8>,
    pub(super) quota_label: String,
    pub(super) env_badge: Option<String>,
    pub(super) health_color: theme::Token,
    pub(super) selectable: bool,
    pub(super) is_current: bool,
}

impl RouteCandidate {
    pub(super) fn display_label(&self) -> String {
        if self.account_label.is_empty() {
            self.model_label.clone()
        } else {
            format!("{} · {}", self.model_label, self.account_label)
        }
    }

    fn with_effort(&self, effort: Option<&str>) -> Self {
        Self {
            effort_key: effort.map(str::to_owned),
            ..self.clone()
        }
    }

    pub(super) fn to_route_target(&self) -> v1::RouteTarget {
        v1::RouteTarget {
            environment_id: self.environment_id.clone(),
            harness_key: self.harness_key.clone(),
            model_key: self.model_key.clone(),
            pool_key: self.pool_key.clone(),
            effort_key: self.effort_key.clone(),
            execution_mode: Some(self.execution_mode as i32),
        }
    }
}

pub(super) fn format_quota_window(
    quota: &v1::QuotaWindow,
    _account_measured_secs: Option<i64>,
) -> (u8, String) {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    format_quota_window_at(quota, now_secs)
}

pub(super) fn format_quota_window_at(quota: &v1::QuotaWindow, now_secs: i64) -> (u8, String) {
    let remaining_pct = ((1.0 - quota.used_fraction).clamp(0.0, 1.0) * 100.0).round() as u8;
    let reset_text = quota.resets_at.as_ref().map(|reset| {
        if reset.seconds > now_secs {
            let delta = reset.seconds - now_secs;
            if delta >= 3600 {
                format!("resets {}h {:02}m", delta / 3600, (delta % 3600) / 60)
            } else if delta >= 60 {
                format!("resets {}m", delta / 60)
            } else {
                "resets <1m".to_owned()
            }
        } else {
            chrono::DateTime::from_timestamp(reset.seconds, reset.nanos.max(0) as u32).map_or_else(
                || "reset due".to_owned(),
                |dt| format!("resets {}", dt.format("%H:%M UTC")),
            )
        }
    });
    let label = match reset_text {
        Some(reset) => format!("{remaining_pct}% left · {reset}"),
        None => format!("{remaining_pct}% left"),
    };
    (remaining_pct, label)
}

pub(super) fn clamped_route_picker_rect(layout: &LayoutRects) -> Rect {
    let window = layout.window;
    if layout.mode != LayoutMode::Portrait
        && layout.management_list.is_none()
        && layout.coordinator.w >= 360.0
    {
        let coord = layout.coordinator;
        let max_w = (coord.w - 32.0).max(320.0);
        let w = ROUTE_PICKER_W.min(max_w).min((window.w - 32.0).max(320.0));
        let h = ROUTE_PICKER_H.min((window.h - 96.0).max(280.0));
        let x = (coord.x + 12.0)
            .max(16.0)
            .min((coord.right() - w - 12.0).max(16.0))
            .min((window.w - w - 16.0).max(16.0));
        let composer_top = layout
            .composer
            .y
            .min(layout.composer.bottom() - COMPOSER_CARD_H);
        let y = (composer_top - h - 8.0)
            .max(layout.chrome.bottom() + 12.0)
            .min((window.h - h - 16.0).max(12.0));
        return Rect::new(x.round(), y.round(), w.round(), h.round());
    }
    route_picker_rect(layout)
}

/// Sizes the picker to its unfiltered list, growing upward, so rows are only cut when the window is too short.
fn fitted_route_picker_rect(
    layout: &LayoutRects,
    routes: &[RouteCandidate],
    effort_h: f32,
) -> Rect {
    let base = clamped_route_picker_rect(layout);
    let Some(last_child) = route_list_child_index(routes, routes.len().saturating_sub(1)) else {
        return base;
    };
    let labels = (last_child + 1 - routes.len()) as f32;
    let list_h = labels * LABEL_H + routes.len() as f32 * ROW_H + 2.0 * LIST_PAD;
    let borders = 2.0;
    let wanted = HEADER_H + SEARCH_H + effort_h + FOOTER_H + list_h + borders;
    let available = base.bottom() - layout.chrome.bottom() - 12.0;
    let h = wanted.min(available).max(280.0);
    Rect::new(base.x, base.bottom() - h, base.w, h)
}

pub(super) fn route_list_child_index(
    candidates: &[RouteCandidate],
    selected_idx: usize,
) -> Option<usize> {
    if selected_idx >= candidates.len() {
        return None;
    }
    let mut child_ix = 0usize;
    let mut last_harness = "";
    for (idx, candidate) in candidates.iter().enumerate() {
        if candidate.harness_key != last_harness {
            child_ix += 1;
            last_harness = candidate.harness_key.as_str();
        }
        if idx == selected_idx {
            return Some(child_ix);
        }
        child_ix += 1;
    }
    None
}

fn account_status_health(account: &v1::Account) -> (theme::Token, Option<&'static str>, bool) {
    let status = account
        .status
        .and_then(|s| v1::AccountLifecycleStatus::try_from(s).ok());
    let health = account
        .health
        .and_then(|h| v1::AccountHealth::try_from(h).ok());
    match (status, health) {
        (Some(v1::AccountLifecycleStatus::AccountStatusDisabled), _) => {
            (AgentState::Failed.color(), Some("Disabled"), false)
        }
        (Some(v1::AccountLifecycleStatus::AccountStatusDisconnected), _) => {
            (AgentState::Failed.color(), Some("Disconnected"), false)
        }
        (_, Some(v1::AccountHealth::Unhealthy)) => {
            (AgentState::Failed.color(), Some("Unhealthy"), false)
        }
        (Some(v1::AccountLifecycleStatus::AccountStatusCooldown), _) => {
            (AgentState::NeedsYou.color(), Some("Cooldown"), false)
        }
        (Some(v1::AccountLifecycleStatus::AccountStatusDraining), _) => {
            (AgentState::NeedsYou.color(), Some("Draining"), true)
        }
        (_, Some(v1::AccountHealth::Degraded)) => {
            (AgentState::NeedsYou.color(), Some("Degraded"), true)
        }
        (
            Some(v1::AccountLifecycleStatus::AccountStatusActive),
            Some(v1::AccountHealth::Healthy),
        ) => (AgentState::Running.color(), None, true),
        (Some(v1::AccountLifecycleStatus::AccountStatusActive), _) => {
            (AgentState::Running.color(), None, true)
        }
        _ => (theme::TERTIARY, None, true),
    }
}

pub(super) fn build_route_candidates(
    snapshot: &StoreSnapshot,
    target_agent_id: Option<&str>,
    query: &str,
) -> Vec<RouteCandidate> {
    let current = target_agent_id.map(|id| resolve_agent_route_view(snapshot, id));
    let agent_exec_env = target_agent_id
        .and_then(|id| snapshot.agents.get(id))
        .map(|a| a.execution_environment_id.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(snapshot.environment_id.as_str());

    let terms: Vec<String> = query
        .split_whitespace()
        .map(|t| t.to_ascii_lowercase())
        .collect();

    let mut harnesses: Vec<&v1::Harness> = snapshot
        .harnesses
        .values()
        .filter(|h| h.connection == Some(v1::HarnessConnection::Connected as i32))
        .collect();
    harnesses.sort_by(|a, b| {
        a.label
            .cmp(&b.label)
            .then_with(|| a.harness_key.cmp(&b.harness_key))
    });

    let mut out = Vec::new();
    for harness in harnesses {
        let h_key = harness.harness_key.as_str();
        let h_label = if harness.label.is_empty() {
            h_key
        } else {
            harness.label.as_str()
        };

        let mut models: Vec<&v1::Model> = snapshot
            .models
            .values()
            .filter(|m| m.harness_key == h_key)
            .collect();
        models.sort_by(|a, b| {
            a.label
                .cmp(&b.label)
                .then_with(|| a.model_key.cmp(&b.model_key))
        });
        if models.is_empty() {
            continue;
        }

        let pool = snapshot.pools.values().find(|p| p.harness_key == h_key);
        let pool_key = pool.map_or("", |p| p.pool_key.as_str());
        let pool_label = pool.map_or("", |p| p.label.as_str());

        let mut accounts: Vec<(&str, &v1::Account, Option<&v1::QuotaWindow>)> = snapshot
            .accounts
            .iter()
            .filter(|(_, acc)| acc.harness_key == h_key)
            .map(|(acc_id, acc)| {
                let worst_quota = snapshot
                    .quotas
                    .values()
                    .filter(|q| q.account_key == *acc_id)
                    .max_by(|a, b| a.used_fraction.total_cmp(&b.used_fraction));
                (acc_id.as_str(), acc, worst_quota)
            })
            .collect();
        accounts.sort_by(|(a_id, a, aq), (b_id, b, bq)| {
            let a_active = a.status == Some(v1::AccountLifecycleStatus::AccountStatusActive as i32);
            let b_active = b.status == Some(v1::AccountLifecycleStatus::AccountStatusActive as i32);
            let a_used = aq.map_or(0.0, |q| q.used_fraction);
            let b_used = bq.map_or(0.0, |q| q.used_fraction);
            b_active
                .cmp(&a_active)
                .then_with(|| a_used.total_cmp(&b_used))
                .then_with(|| a.label.cmp(&b.label))
                .then_with(|| a_id.cmp(b_id))
        });

        for model in models {
            // The same model on another host is another route.
            let route_key = if [snapshot.environment_id.as_str(), ""]
                .contains(&model.host_environment_id.as_str())
            {
                model.model_key.clone()
            } else {
                format!("{}@{}", model.model_key, model.host_environment_id)
            };
            let m_label = if model.label.is_empty() {
                model.model_key.as_str()
            } else {
                model.label.as_str()
            };
            let env_id = if model.host_environment_id.is_empty() {
                snapshot.environment_id.as_str()
            } else {
                model.host_environment_id.as_str()
            };
            let execution_mode = if env_id == agent_exec_env || agent_exec_env.is_empty() {
                v1::RouteExecutionMode::LocalExecution
            } else {
                v1::RouteExecutionMode::RemoteInferenceLocalExecution
            };
            let env_record = snapshot.environments.get(env_id);
            let env_name = env_record.map_or("", |e| e.name.as_str());
            let env_badge = env_record.and_then(|e| {
                if !snapshot.is_online(env_id) {
                    Some(format!("{} · offline", e.name))
                } else if env_id != snapshot.environment_id {
                    match e.latency_ms {
                        Some(ms) => Some(format!("{} · {ms}ms", e.name)),
                        None => Some(e.name.clone()),
                    }
                } else {
                    None
                }
            });

            if accounts.is_empty() {
                let haystack = format!(
                    "{h_label} {h_key} {m_label} {} {pool_label} {env_name}",
                    model.model_key
                )
                .to_ascii_lowercase();
                if terms.iter().all(|t| haystack.contains(t.as_str())) {
                    out.push(RouteCandidate {
                        id: format!("route-{h_key}-{route_key}-none"),
                        harness_key: h_key.to_owned(),
                        harness_label: h_label.to_owned(),
                        model_key: model.model_key.clone(),
                        model_label: m_label.to_owned(),
                        account_key: String::new(),
                        account_label: String::new(),
                        pool_key: pool_key.to_owned(),
                        environment_id: env_id.to_owned(),
                        execution_mode,
                        effort_key: None,
                        quota_remaining_pct: None,
                        quota_label: "No account linked".to_owned(),
                        env_badge: env_badge.clone(),
                        health_color: theme::TERTIARY,
                        selectable: false,
                        is_current: false,
                    });
                }
                continue;
            }

            for &(acc_key, acc, worst_quota) in &accounts {
                let acc_label = if acc.label.is_empty() {
                    acc_key
                } else {
                    acc.label.as_str()
                };
                let haystack = format!(
                    "{h_label} {h_key} {m_label} {} {acc_label} {acc_key} {pool_label} {env_name}",
                    model.model_key
                )
                .to_ascii_lowercase();
                if !terms.iter().all(|t| haystack.contains(t.as_str())) {
                    continue;
                }

                let (health_color, status_note, selectable_account) = account_status_health(acc);
                let (quota_remaining_pct, quota_label) = if let Some(q) = worst_quota {
                    let (pct, text) =
                        format_quota_window(q, acc.measured_at.as_ref().map(|t| t.seconds));
                    let label = match status_note {
                        Some(note) => format!("{note} · {text}"),
                        None => text,
                    };
                    (Some(pct), label)
                } else if let (Some(used), Some(total)) = (acc.slots_used, acc.slots_total) {
                    (None, format!("{used}/{total} slots"))
                } else if let Some(note) = status_note {
                    (None, note.to_owned())
                } else {
                    (None, "Ready".to_owned())
                };

                let is_current = current.as_ref().is_some_and(|cur| {
                    cur.harness_key == h_key
                        && cur.model_key == model.model_key
                        && cur.account_key == acc_key
                });

                out.push(RouteCandidate {
                    id: format!("route-{h_key}-{route_key}-{acc_key}"),
                    harness_key: h_key.to_owned(),
                    harness_label: h_label.to_owned(),
                    model_key: model.model_key.clone(),
                    model_label: m_label.to_owned(),
                    account_key: acc_key.to_owned(),
                    account_label: acc_label.to_owned(),
                    pool_key: pool_key.to_owned(),
                    environment_id: env_id.to_owned(),
                    execution_mode,
                    effort_key: None,
                    quota_remaining_pct,
                    quota_label,
                    env_badge: env_badge.clone(),
                    health_color,
                    selectable: selectable_account && !pool_key.is_empty(),
                    is_current,
                });
            }
        }
    }
    out
}

fn route_picker_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    input_for(
        ROUTE_PICKER_INPUT_KEY,
        TextInputConfig::single_line("Search models, harnesses, or accounts…"),
        cx,
    )
}

fn target_agent_and_harness(session: &DesktopSession) -> (Option<String>, String) {
    let target_id = session
        .route_picker_target_agent
        .clone()
        .or_else(|| session.composer_target_agent_id());
    let current_harness = target_id
        .as_deref()
        .map(|id| resolve_agent_route_view(&session.snapshot, id).harness_key)
        .unwrap_or_default();
    (target_id, current_harness)
}

fn sync_context_mode_for_index(
    session: &DesktopSession,
    candidates: &[RouteCandidate],
    selected_index: usize,
    current_harness: &str,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let mode = candidates
        .get(selected_index)
        .map(|cand| default_context_mode(current_harness, &cand.harness_key))
        .unwrap_or_else(|| {
            let fallback_harness = session
                .route_picker_target_agent
                .as_deref()
                .map(|id| resolve_agent_route_view(&session.snapshot, id).harness_key)
                .unwrap_or_default();
            default_context_mode(&fallback_harness, "")
        });
    let store = cx.default_global::<OverlayUiStore>();
    store
        .sessions
        .entry(session_id)
        .or_default()
        .route_picker
        .context_mode = mode;
}

pub(super) fn sync_route_picker_lifecycle(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let input = route_picker_input(cx);
    let input_id = input.entity_id();

    let need_sub = {
        let store = cx.default_global::<OverlayUiStore>();
        let state = store.sessions.entry(session_id).or_default();
        state
            .route_picker
            .sub
            .as_ref()
            .is_none_or(|(id, _)| *id != input_id)
    };
    if need_sub {
        let sub = cx.subscribe(&input, |session, _input, event: &TextInputEvent, cx| {
            if !session.route_picker_open {
                return;
            }
            let session_id = cx.entity_id();
            let (target_id, current_harness) = target_agent_and_harness(session);
            match event {
                TextInputEvent::Change(text) => {
                    let candidates =
                        build_route_candidates(&session.snapshot, target_id.as_deref(), text);
                    {
                        let store = cx.default_global::<OverlayUiStore>();
                        let st = &mut store.sessions.entry(session_id).or_default().route_picker;
                        st.search_query = text.clone();
                        st.selected_index = 0;
                        if let Some(child_ix) = route_list_child_index(&candidates, 0) {
                            st.scroll_handle.scroll_to_item(child_ix);
                        }
                    }
                    sync_context_mode_for_index(session, &candidates, 0, &current_harness, cx);
                    cx.notify();
                }
                TextInputEvent::Up => {
                    let query = cx
                        .default_global::<OverlayUiStore>()
                        .sessions
                        .entry(session_id)
                        .or_default()
                        .route_picker
                        .search_query
                        .clone();
                    let candidates =
                        build_route_candidates(&session.snapshot, target_id.as_deref(), &query);
                    if !candidates.is_empty() {
                        let next_idx = {
                            let store = cx.default_global::<OverlayUiStore>();
                            let st =
                                &mut store.sessions.entry(session_id).or_default().route_picker;
                            let cur = st.selected_index.min(candidates.len() - 1);
                            st.selected_index = if cur == 0 {
                                candidates.len() - 1
                            } else {
                                cur - 1
                            };
                            if let Some(child_ix) =
                                route_list_child_index(&candidates, st.selected_index)
                            {
                                st.scroll_handle.scroll_to_item(child_ix);
                            }
                            st.selected_index
                        };
                        sync_context_mode_for_index(
                            session,
                            &candidates,
                            next_idx,
                            &current_harness,
                            cx,
                        );
                        cx.notify();
                    }
                }
                TextInputEvent::Down => {
                    let query = cx
                        .default_global::<OverlayUiStore>()
                        .sessions
                        .entry(session_id)
                        .or_default()
                        .route_picker
                        .search_query
                        .clone();
                    let candidates =
                        build_route_candidates(&session.snapshot, target_id.as_deref(), &query);
                    if !candidates.is_empty() {
                        let next_idx = {
                            let store = cx.default_global::<OverlayUiStore>();
                            let st =
                                &mut store.sessions.entry(session_id).or_default().route_picker;
                            let cur = st.selected_index.min(candidates.len() - 1);
                            st.selected_index = (cur + 1) % candidates.len();
                            if let Some(child_ix) =
                                route_list_child_index(&candidates, st.selected_index)
                            {
                                st.scroll_handle.scroll_to_item(child_ix);
                            }
                            st.selected_index
                        };
                        sync_context_mode_for_index(
                            session,
                            &candidates,
                            next_idx,
                            &current_harness,
                            cx,
                        );
                        cx.notify();
                    }
                }
                TextInputEvent::Submit | TextInputEvent::SecondarySubmit => {
                    confirm_selected_route(session, cx);
                }
                TextInputEvent::TertiarySubmit | TextInputEvent::Tab(_) => {}
            }
        });
        let store = cx.default_global::<OverlayUiStore>();
        store
            .sessions
            .entry(session_id)
            .or_default()
            .route_picker
            .sub = Some((input_id, sub));
    }

    let was_open = cx
        .default_global::<OverlayUiStore>()
        .sessions
        .entry(session_id)
        .or_default()
        .route_picker
        .was_open;

    if session.route_picker_open && !was_open {
        input.update(cx, |i, cx| i.sync_external("", cx));
        let (target_id, current_harness) = target_agent_and_harness(session);
        let candidates = build_route_candidates(&session.snapshot, target_id.as_deref(), "");
        let initial_mode = candidates
            .first()
            .map(|c| default_context_mode(&current_harness, &c.harness_key))
            .unwrap_or(HandoffContextMode::SmartSummary);
        let store = cx.default_global::<OverlayUiStore>();
        let st = &mut store.sessions.entry(session_id).or_default().route_picker;
        st.was_open = true;
        st.pending_focus = true;
        st.search_query.clear();
        st.selected_index = 0;
        st.timing = HandoffTiming::AfterCurrentTurn;
        st.context_mode = initial_mode;
        st.effort = None;
        st.open_gen = st.open_gen.wrapping_add(1);
        if let Some(child_ix) = route_list_child_index(&candidates, 0) {
            st.scroll_handle.scroll_to_item(child_ix);
        }
    } else if !session.route_picker_open && was_open {
        input.update(cx, |i, cx| i.sync_external("", cx));
        let store = cx.default_global::<OverlayUiStore>();
        let st = &mut store.sessions.entry(session_id).or_default().route_picker;
        st.was_open = false;
        st.pending_focus = false;
        st.search_query.clear();
        st.selected_index = 0;
    }
}

pub(super) fn confirm_candidate(
    session: &mut DesktopSession,
    candidate: &RouteCandidate,
    timing: HandoffTiming,
    context_mode: HandoffContextMode,
    cx: &mut Context<DesktopSession>,
) {
    let Some(target_agent_id) = session
        .route_picker_target_agent
        .clone()
        .or_else(|| session.composer_target_agent_id())
    else {
        session.route_picker_open = false;
        session.route_picker_target_agent = None;
        session.push_error_toast("No target agent selected for handoff", None, cx);
        return;
    };
    if !candidate.selectable {
        session.push_error_toast(
            format!("{} is currently unavailable", candidate.display_label()),
            Some(SharedString::from(candidate.quota_label.clone())),
            cx,
        );
        return;
    }
    if let Some(refusal) = effort::refusal(&session.snapshot, &candidate.to_route_target()) {
        session.push_error_toast(refusal, None, cx);
        return;
    }
    let session_id = cx.entity_id();
    let input = route_picker_input(cx);
    input.update(cx, |i, cx| i.sync_external("", cx));
    {
        let store = cx.default_global::<OverlayUiStore>();
        let st = &mut store.sessions.entry(session_id).or_default().route_picker;
        st.was_open = false;
        st.pending_focus = false;
        st.search_query.clear();
    }
    session.handoff_agent_route(
        &target_agent_id,
        StagedHandoff {
            target_route: candidate.to_route_target(),
            account_key: candidate.account_key.clone(),
            display_label: candidate.display_label(),
            context_mode,
            timing,
        },
        cx,
    );
}

fn confirm_selected_route(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let (query, selected_idx, timing, context_mode, effort) = {
        let store = cx.default_global::<OverlayUiStore>();
        let st = &store.sessions.entry(session_id).or_default().route_picker;
        (
            st.search_query.clone(),
            st.selected_index,
            st.timing,
            st.context_mode,
            st.effort.clone(),
        )
    };
    let (target_id, _) = target_agent_and_harness(session);
    let candidates = build_route_candidates(&session.snapshot, target_id.as_deref(), &query);
    if let Some(candidate) = candidates.get(selected_idx.min(candidates.len().saturating_sub(1))) {
        let candidate = candidate.with_effort(effort.as_deref());
        confirm_candidate(session, &candidate, timing, context_mode, cx);
    }
}
