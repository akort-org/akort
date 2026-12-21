//! Coordinator 24/7 surface: 32px jump strip, cached bounded transcript, and multi-line composer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_EVENTS, AGENT_LOCATION_STREAM, AGENT_MAP_VIEW, AGENT_ROUTE_REPLAY,
    WAVE_01, WAVE_02, WAVE_03,
};
use akort_client::{QueueEdit, StoreSnapshot};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EntityId, FocusHandle, Focusable as _,
    FontWeight, Global, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, div, px,
};

use crate::components;
use crate::layout::{LayoutMode, LayoutRects, Rect};
use crate::session::{
    AgentPresentation, AgentTarget, DesktopSession, PanelTab, ToastUndoAction,
    resolve_agent_route_view,
};
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::{agent_chat, local, placed, shortcuts};

const EXPANDED_WAVE_LIMIT: usize = 8;
const NEEDS_YOU_STRIP_H: f32 = 32.0;
const MESSAGE_AVATAR_SIZE: f32 = 28.0;
const MESSAGE_TEXT_SIZE: f32 = 14.0;
const MESSAGE_LINE_HEIGHT: f32 = 21.7;
const SPAWN_CARD_H: f32 = 56.0;

#[cfg(test)]
fn left_wave_gutter_width(_mode: LayoutMode) -> f32 {
    0.0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JumpFilter {
    #[default]
    Latest,
    Decisions,
    Errors,
}

#[derive(Debug, Default)]
pub struct CoordinatorUiState {
    pub expanded_waves: HashSet<String>,
    pub queue_editor_open: bool,
    pub jump_filter: JumpFilter,
    pub editing_queue_item: Option<String>,
}

impl CoordinatorUiState {
    pub fn toggle_wave(&mut self, wave_id: &str) {
        if !self.expanded_waves.remove(wave_id) {
            self.expanded_waves.insert(wave_id.to_owned());
        }
    }
}

#[derive(Default)]
struct CoordinatorComposerState {
    focus_handle: Option<FocusHandle>,
    inputs: HashMap<String, (String, Entity<TextInput>)>,
    subscriptions: HashMap<String, (EntityId, Subscription)>,
    last_synced_drafts: HashMap<String, String>,
    queue_edit_subs: HashMap<String, (EntityId, Subscription)>,
    editing_queue_fallback: Option<String>,
}

impl Global for CoordinatorComposerState {}

pub(crate) fn clear_coordinator_inputs_if_unchanged(thread_id: &str, expected: &str, cx: &mut App) {
    let targets: Vec<(String, Entity<TextInput>)> = cx
        .try_global::<CoordinatorComposerState>()
        .map(|state| {
            state
                .inputs
                .iter()
                .filter(|(_, (tid, _))| tid == thread_id)
                .map(|(k, (_, e))| (k.clone(), e.clone()))
                .collect()
        })
        .unwrap_or_default();
    for (draft_key, entity) in targets {
        if entity.read(cx).text() == expected {
            entity.update(cx, |ti, cx| ti.clear(cx));
            cx.default_global::<CoordinatorComposerState>()
                .last_synced_drafts
                .insert(draft_key, String::new());
        }
    }
}

/// Returns the persistent FocusHandle for the main Coordinator composer, creating it lazily.
pub fn coordinator_composer_focus_handle(cx: &mut App) -> FocusHandle {
    if let Some(existing) = cx
        .try_global::<CoordinatorComposerState>()
        .and_then(|s| s.focus_handle.clone())
    {
        return existing;
    }
    let input = text_input::input_for(
        "coordinator-composer:main:default",
        TextInputConfig::composer("Message Coordinator…"),
        cx,
    );
    let handle = input.focus_handle(cx);
    cx.default_global::<CoordinatorComposerState>().focus_handle = Some(handle.clone());
    handle
}

#[derive(Clone, Default)]
struct CachedThreadSummary {
    wave3_item_keys: Arc<Vec<String>>,
    spawn_agent_ids: Arc<Vec<String>>,
    total_count: usize,
}

#[derive(Default)]
struct CoordinatorTranscriptCache {
    snapshot_revision: Option<u64>,
    snapshot_transcript: Option<Arc<BTreeMap<String, v1::TranscriptItem>>>,
    threads: HashMap<String, CachedThreadSummary>,
    #[cfg(test)]
    rebuild_count: usize,
}

impl Global for CoordinatorTranscriptCache {}

fn cached_coordinator_summary(
    snapshot: &StoreSnapshot,
    thread_id: &str,
    cx: &mut App,
) -> CachedThreadSummary {
    if let Some(cache) = cx.try_global::<CoordinatorTranscriptCache>()
        && cache.snapshot_revision == Some(snapshot.revision)
        && cache
            .snapshot_transcript
            .as_ref()
            .is_some_and(|t| Arc::ptr_eq(t, &snapshot.transcript))
        && let Some(entry) = cache.threads.get(thread_id)
    {
        return entry.clone();
    }

    let mut wave3_entries: Vec<(&String, &v1::TranscriptItem)> = snapshot
        .transcript
        .iter()
        .filter(|(_, item)| {
            item.thread_id == thread_id && item.wave_id != WAVE_01 && item.wave_id != WAVE_02
        })
        .collect();
    wave3_entries.sort_by(|(_, a), (_, b)| {
        let ts_of = |item: &v1::TranscriptItem| {
            item.occurred_at
                .as_ref()
                .map_or((i64::MAX, 0i32), |t| (t.seconds, t.nanos))
        };
        let a_id = a.r#ref.as_ref().map_or("", |r| r.id.as_str());
        let b_id = b.r#ref.as_ref().map_or("", |r| r.id.as_str());
        ts_of(a)
            .cmp(&ts_of(b))
            .then_with(|| a.ordinal.cmp(&b.ordinal))
            .then_with(|| a_id.cmp(b_id))
    });
    let total_count = snapshot
        .transcript
        .values()
        .filter(|item| item.thread_id == thread_id)
        .count();
    let wave3_item_keys: Vec<String> = wave3_entries.into_iter().map(|(k, _)| k.clone()).collect();
    let spawn_agent_ids = timeline_spawn_agent_ids(snapshot, thread_id);

    let summary = CachedThreadSummary {
        wave3_item_keys: Arc::new(wave3_item_keys),
        spawn_agent_ids: Arc::new(spawn_agent_ids),
        total_count,
    };

    let cache = cx.default_global::<CoordinatorTranscriptCache>();
    let same_snap = cache.snapshot_revision == Some(snapshot.revision)
        && cache
            .snapshot_transcript
            .as_ref()
            .is_some_and(|t| Arc::ptr_eq(t, &snapshot.transcript));
    if !same_snap {
        cache.snapshot_revision = Some(snapshot.revision);
        cache.snapshot_transcript = Some(Arc::clone(&snapshot.transcript));
        cache.threads.clear();
    }
    cache.threads.insert(thread_id.to_owned(), summary.clone());
    #[cfg(test)]
    {
        cache.rebuild_count += 1;
    }
    summary
}

pub fn resolve_composer_target(session: &DesktopSession, root_id: &str) -> AgentTarget {
    let target_agent_id = session
        .coordinator_agent_id()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| {
            if root_id.is_empty() {
                AGENT_COORDINATOR.to_owned()
            } else {
                root_id.to_owned()
            }
        });
    session
        .resolve_agent_target(&target_agent_id)
        .unwrap_or_else(|| AgentTarget {
            mission_id: session.active_mission_id.clone(),
            thread_id: session
                .agent(&target_agent_id)
                .map(|a| a.thread_id.clone())
                .or_else(|| session.coordinator_thread_id())
                .unwrap_or_default(),
            agent_id: target_agent_id,
        })
}

/// Fills `layout.coordinator`; children use `jump_strip`, `reading_column` and `composer`.
pub fn render_coordinator(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_coordinator_with_state(session, layout, None, cx)
}

/// Renders Coordinator with optional interactive view-local state (expanded batches, queue editor, jump filter).
pub fn render_coordinator_with_state(
    session: &DesktopSession,
    layout: &LayoutRects,
    ui: Option<&Entity<CoordinatorUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    agent_chat::media::begin_media_frame(cx);
    agent_chat::rich_text::begin_rich_text_frame(cx);
    let bump = layout.type_bump;
    let frame = layout.coordinator;
    let jump_filter = ui.map_or(JumpFilter::Latest, |u| u.read(cx).jump_filter);
    let expanded_waves = ui
        .map(|u| u.read(cx).expanded_waves.clone())
        .unwrap_or_default();
    let queue_editor_open =
        session.queue_editor_open || ui.is_some_and(|u| u.read(cx).queue_editor_open);

    let root_id = session
        .coordinator_agent_id()
        .unwrap_or_else(|| AGENT_COORDINATOR.to_owned());
    let root_agent = session.agent(&root_id);
    let thread_id = session.coordinator_thread_id().unwrap_or_default();
    let composer_target = resolve_composer_target(session, &root_id);
    let queue_entries = session.snapshot.queue_view(&composer_target.thread_id);

    let jump = render_jump_strip(session, root_agent, jump_filter, ui, bump, cx);
    let reading = render_reading_area(
        session,
        layout,
        &thread_id,
        jump_filter,
        &expanded_waves,
        ui,
        cx,
    );
    let composer = render_composer(session, layout, &composer_target, false, cx);

    let jump_local = local(layout.jump_strip, frame);
    let body_rect = Rect::new(
        0.0,
        jump_local.bottom(),
        frame.w,
        (frame.h - jump_local.bottom()).max(0.0),
    );
    let reading_left = (layout.reading_column.x - frame.x).max(0.0);
    let reading_right = (frame.right() - layout.reading_column.right()).max(0.0);
    let composer_left = (layout.composer.x - frame.x).max(0.0);
    let composer_right = (frame.right() - layout.composer.right()).max(0.0);
    let composer_bottom = (frame.bottom() - layout.composer.bottom()).max(0.0);

    let mut bottom_dock = div()
        .id("coordinator-composer-dock")
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .pt(px(6.0))
        .pl(px(composer_left))
        .pr(px(composer_right))
        .pb(px(composer_bottom));
    if !queue_entries.is_empty() {
        bottom_dock = bottom_dock.child(render_queue_section(
            session,
            &composer_target,
            &queue_entries,
            queue_editor_open,
            ui,
            bump,
            cx,
        ));
    }
    if let Some(staged) = session.staged_handoffs.get(&composer_target.agent_id) {
        bottom_dock = bottom_dock.child(agent_chat::render_staged_handoff_pill(
            &composer_target.agent_id,
            staged,
            session.is_handoff_backend_queued(&composer_target.agent_id),
            bump,
            cx,
        ));
    }
    bottom_dock = bottom_dock.child(
        div()
            .w_full()
            .min_h(px(layout.composer.h))
            .flex_none()
            .child(composer),
    );

    let body = div()
        .flex()
        .flex_col()
        .size_full()
        .min_w_0()
        .overflow_hidden()
        .child(
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .overflow_hidden()
                .pl(px(reading_left))
                .pr(px(reading_right))
                .child(reading),
        )
        .child(bottom_dock);

    let overlay = agent_chat::overlays::render_active_media_overlay_for_window(
        session.main_window_id,
        bump,
        cx,
    );

    div()
        .relative()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .font_weight(FontWeight::NORMAL)
        .child(placed(jump_local).child(jump))
        .child(placed(body_rect).child(body))
        .children(overlay)
        .into_any_element()
}

/// Renders a focused single-agent transcript and composer for `PopoutSurface::Agent`.
pub fn render_agent_surface(
    session: &DesktopSession,
    agent_id: &str,
    area: Rect,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let agent = session.agent(agent_id);
    let title = agent.map_or(agent_id, |a| a.title.as_str()).to_owned();
    let thread_id = agent.map_or_else(String::new, |a| a.thread_id.clone());
    let state = agent
        .and_then(DesktopSession::agent_state)
        .unwrap_or(AgentState::Waiting);
    let overlay = agent.and_then(|a| theme::reconnecting_overlay(state, a.overlay.as_ref()));

    let mut header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .h(px(crate::layout::JUMP_STRIP_H))
        .px(px(16.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .child(components::role_tile(
                    agent.map_or("lead", |a| a.role_key.as_str()),
                ))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, title)
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .child(components::status_badge(state)),
        );
    if overlay.is_some() {
        let attempt = agent.and_then(|a| a.overlay.as_ref()).map(|o| o.attempt);
        header = header.child(components::reconnecting_badge(attempt));
    }

    let items: Vec<String> = session
        .snapshot
        .transcript
        .values()
        .filter(|item| item.thread_id == thread_id)
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.clone()),
            _ => None,
        })
        .collect();

    let mut transcript = div()
        .id("popout-agent-thread")
        .flex_1()
        .min_w_0()
        .w_full()
        .overflow_hidden()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(10.0))
        .px(px(20.0))
        .py(px(14.0))
        .text_size(theme::type_px(theme::size::CONVERSATION, bump))
        .line_height(px(theme::size::CONVERSATION_LINE + bump))
        .text_color(theme::BODY);

    if items.is_empty() {
        let route_view = resolve_agent_route_view(&session.snapshot, agent_id);
        transcript = transcript.child(
            div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::LINE)
                .child(components::text(
                    theme::size::CONVERSATION + bump,
                    theme::BODY,
                    format!("Active route: {}", route_view.display_full),
                )),
        );
    } else {
        transcript = transcript.children(
            items
                .into_iter()
                .map(|line| div().w_full().min_w_0().overflow_hidden().child(line)),
        );
    }

    let composer_layout = LayoutRects {
        mode: LayoutMode::Laptop,
        window: area,
        chrome: Rect::default(),
        rail: None,
        folded: false,
        coordinator: area,
        jump_strip: Rect::default(),
        reading_column: area,
        composer: Rect::new(16.0, area.h - 88.0, (area.w - 32.0).max(0.0), 72.0),
        panel: area,
        panel_toolbar: Rect::default(),
        panel_body: area,
        status: Rect::default(),
        splitter: None,
        splitter_grip: None,
        management_list: None,
        management_detail: None,
        type_bump: bump,
        composer_radius: 10.0,
    };

    let target = AgentTarget {
        mission_id: session.mission_id_for_agent(agent_id),
        agent_id: agent_id.to_owned(),
        thread_id,
    };

    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(header)
        .child(transcript)
        .child(
            div()
                .flex_none()
                .min_h(px(88.0))
                .px(px(16.0))
                .pb(px(16.0))
                .child(render_composer(
                    session,
                    &composer_layout,
                    &target,
                    true,
                    cx,
                )),
        )
        .into_any_element()
}

fn render_jump_strip(
    session: &DesktopSession,
    root_agent: Option<&v1::Agent>,
    active_filter: JumpFilter,
    ui: Option<&Entity<CoordinatorUiState>>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let state = root_agent
        .and_then(DesktopSession::agent_state)
        .unwrap_or(AgentState::Waiting);
    let wire_overlay =
        root_agent.and_then(|a| theme::reconnecting_overlay(state, a.overlay.as_ref()));
    let conn_attempt = match session.snapshot.connection {
        akort_client::ConnectionState::Reconnecting { attempt } if state.accepts_reconnecting() => {
            Some(attempt)
        }
        _ => None,
    };
    let show_reconnecting = wire_overlay.is_some() || conn_attempt.is_some();
    let reconnect_attempt = root_agent
        .and_then(|a| a.overlay.as_ref())
        .map(|o| o.attempt)
        .or(conn_attempt);

    let mut left = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            components::text(theme::size::CHROME + bump, theme::INK, "Coordinator")
                .font_weight(FontWeight::SEMIBOLD),
        )
        .child(components::status_badge(state));
    if show_reconnecting {
        left = left.child(components::reconnecting_badge(reconnect_attempt));
    }

    let pills = [
        ("jump-decisions", "Decisions", JumpFilter::Decisions),
        ("jump-errors", "Errors", JumpFilter::Errors),
        ("jump-latest", "Latest", JumpFilter::Latest),
    ];
    let right = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .children(pills.into_iter().map(|(id, label, filter)| {
            let active = active_filter == filter;
            let ui_clone = ui.cloned();
            let pill = div()
                .id(id)
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(8.0))
                .rounded(px(5.0))
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .text_color(if active { theme::INK } else { theme::MUTED })
                .cursor_pointer()
                .child(label)
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    if let Some(ui_entity) = &ui_clone {
                        ui_entity.update(cx, |s, cx| {
                            s.jump_filter = filter;
                            cx.notify();
                        });
                    }
                }));
            if active {
                pill.bg(theme::RAISED)
            } else {
                pill.hover(|s| s.text_color(theme::BODY).bg(theme::PANEL))
            }
        }));

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .size_full()
        .px(px(16.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(left)
        .child(right)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_reading_area(
    session: &DesktopSession,
    layout: &LayoutRects,
    thread_id: &str,
    jump_filter: JumpFilter,
    expanded_waves: &HashSet<String>,
    ui: Option<&Entity<CoordinatorUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let thread_col = render_thread_column(
        session,
        layout,
        thread_id,
        jump_filter,
        expanded_waves,
        ui,
        cx,
    );

    div()
        .flex()
        .flex_row()
        .size_full()
        .min_w_0()
        .bg(theme::BG)
        .overflow_hidden()
        .child(thread_col)
        .into_any_element()
}

pub(crate) fn batch_progress_label(done: u64, required: u64) -> String {
    if required > 0 && done >= required {
        format!("All {required} leads done")
    } else {
        format!("Waiting on {done}/{required} leads")
    }
}

#[allow(clippy::too_many_arguments)]
fn render_thread_column(
    session: &DesktopSession,
    layout: &LayoutRects,
    thread_id: &str,
    jump_filter: JumpFilter,
    expanded_waves: &HashSet<String>,
    ui: Option<&Entity<CoordinatorUiState>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let is_portrait = layout.mode == LayoutMode::Portrait;
    let summary = cached_coordinator_summary(&session.snapshot, thread_id, cx);
    let root_id = session
        .coordinator_agent_id()
        .unwrap_or_else(|| AGENT_COORDINATOR.to_owned());
    let coord_target = resolve_composer_target(session, &root_id);

    let mut col = div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(12.0));

    if is_portrait && let Some(bar) = render_needs_you_strip(session, bump, cx) {
        col = col.child(bar);
    }

    if jump_filter != JumpFilter::Errors {
        col = col
            .child(render_folded_wave(
                session,
                thread_id,
                WAVE_01,
                "Batch 1 · Location events · 38 turns",
                "3/3 done",
                expanded_waves.contains(WAVE_01),
                ui,
                bump,
                cx,
            ))
            .child(render_folded_wave(
                session,
                thread_id,
                WAVE_02,
                "Batch 2 · Map prototype · 62 turns",
                "4/4 done",
                expanded_waves.contains(WAVE_02),
                ui,
                bump,
                cx,
            ));
    }

    let (w3_done, w3_req) = session
        .snapshot
        .waves
        .get(WAVE_03)
        .map_or((4, 6), |w| (w.finished_count, w.required_count));
    let batch_status = batch_progress_label(w3_done, w3_req);

    col = col.child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .gap(px(8.0))
            .pt(px(2.0))
            .child(
                components::mono(theme::size::MONO_COUNTER + bump, theme::ACCENT, "Batch 3")
                    .flex_none(),
            )
            .child(
                components::text(theme::size::SECTION + bump, theme::ACCENT, "LIVE UPDATES")
                    .font_weight(FontWeight::SEMIBOLD)
                    .flex_none(),
            )
            .child(div().flex_1().min_w(px(8.0)).h(px(1.0)).bg(theme::HAIRLINE))
            .child(
                components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    batch_status,
                )
                .min_w_0()
                .truncate(),
            ),
    );

    if jump_filter == JumpFilter::Errors {
        if let Some(divider) = render_latest_handoff_divider(session, &root_id, thread_id, bump, cx)
        {
            col = col.child(divider);
        } else {
            col = col.child(components::metadata(
                theme::size::CHROME + bump,
                "No errors or handoffs recorded in this thread.",
            ));
        }
    } else {
        col = col
            .child(render_message_block(
                "You",
                "10:23",
                "Ship live courier tracking on iOS and Android without breaking offline replay. Keep the map responsive when pings spike.",
                SpeakerStyle::Owner,
                None,
                bump,
            ))
            .child(render_message_block(
                "Coordinator",
                "10:24",
                "Splitting into Batch 3: Location stream, Map view, Client, Events, and Replay tests. I'll wait for all leads to report back and flag any API contract questions.",
                SpeakerStyle::Coordinator,
                None,
                bump,
            ));

        if jump_filter != JumpFilter::Decisions {
            for agent_id in summary.spawn_agent_ids.iter() {
                if let Some(card) = render_spawn_card(session, agent_id, bump, cx) {
                    col = col.child(card);
                }
            }
        }

        let pending_jump = if cx.has_global::<agent_chat::citations::TranscriptCitationUiState>() {
            cx.global_mut::<agent_chat::citations::TranscriptCitationUiState>()
                .take_pending_jump(thread_id)
        } else {
            None
        };
        let mut resolved_highlight_id: Option<String> = None;

        let timeline = ordered_coordinator_timeline(
            &session.snapshot,
            &root_id,
            &summary.wave3_item_keys,
            jump_filter != JumpFilter::Decisions,
        );
        for (idx, entry) in timeline.iter().enumerate() {
            match entry {
                CoordinatorTimelineEntry::Transcript { key, .. } => {
                    let Some(item) = session.snapshot.transcript.get(key) else {
                        continue;
                    };
                    let time = agent_chat::format_timestamp(
                        item.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)),
                    );
                    let item_key = item
                        .r#ref
                        .as_ref()
                        .map(|r| r.id.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(key.as_str());
                    let body_element: Option<AnyElement> = match item.body.as_ref() {
                        Some(v1::transcript_item::Body::Text(seg)) => {
                            if seg.text.starts_with("Wave 03 · Live updates") {
                                let clean_body = format!(
                                    "Batch 3 · {}. Map view handed off cleanly to North; Location stream is waiting on the refresh cadence.",
                                    batch_progress_label(w3_done, w3_req)
                                );
                                Some(render_message_block(
                                    "Coordinator",
                                    if time.is_empty() { "10:47" } else { &time },
                                    &clean_body,
                                    SpeakerStyle::Coordinator,
                                    Some("Replay evidence · 8 cases"),
                                    bump,
                                ))
                            } else {
                                Some(render_attributed_text_segment(
                                    session,
                                    thread_id,
                                    item_key,
                                    seg,
                                    &item.citations,
                                    &time,
                                    bump,
                                    cx,
                                ))
                            }
                        }
                        Some(v1::transcript_item::Body::Handoff(notice)) => {
                            Some(agent_chat::render_handoff_divider_concise(
                                session, &root_id, item_key, notice, &time, bump, cx,
                            ))
                        }
                        Some(v1::transcript_item::Body::Tool(tool)) => {
                            Some(agent_chat::render_tool_item(tool, &time, bump))
                        }
                        Some(v1::transcript_item::Body::Approval(notice)) => Some(
                            agent_chat::render_approval_item(session, notice, &time, idx, bump, cx),
                        ),
                        Some(v1::transcript_item::Body::Marker(notice)) => {
                            Some(agent_chat::render_marker_item(notice, bump))
                        }
                        Some(v1::transcript_item::Body::Evidence(ev)) => {
                            Some(agent_chat::render_evidence_item(ev, &time, bump))
                        }
                        Some(v1::transcript_item::Body::Spawn(_)) | None => None,
                    };
                    let attachments = if item.attachments.is_empty() {
                        None
                    } else {
                        agent_chat::media::render_item_attachments_for_window(
                            session,
                            &coord_target,
                            item,
                            item_key,
                            bump,
                            session.main_window_id,
                            cx,
                        )
                    };
                    let is_jump_target = pending_jump
                        .as_deref()
                        .is_some_and(|src| src == item_key || src == key);
                    if is_jump_target {
                        resolved_highlight_id = Some(item_key.to_owned());
                    }
                    let highlighted = is_jump_target
                        || cx
                            .try_global::<agent_chat::citations::TranscriptCitationUiState>()
                            .is_some_and(|s| s.is_highlighted(thread_id, item_key));
                    let item_el = match (body_element, attachments) {
                        (Some(body), Some(attachments)) => Some(
                            div()
                                .flex()
                                .flex_col()
                                .w_full()
                                .min_w_0()
                                .gap(px(6.0))
                                .child(body)
                                .child(attachments)
                                .into_any_element(),
                        ),
                        (Some(body), None) => Some(body),
                        (None, Some(attachments)) => Some(attachments),
                        (None, None) => None,
                    };
                    if let Some(el) = item_el {
                        if highlighted {
                            col = col.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .rounded(px(8.0))
                                    .bg(theme::ACCENT.alpha(0.10))
                                    .border_1()
                                    .border_color(theme::ACCENT)
                                    .p(px(6.0))
                                    .child(el),
                            );
                        } else {
                            col = col.child(el);
                        }
                    }
                }
                CoordinatorTimelineEntry::FallbackHandoff {
                    agent_id,
                    key,
                    notice,
                    occurred_at,
                    ..
                } => {
                    let time = agent_chat::format_timestamp(*occurred_at);
                    col = col.child(agent_chat::render_handoff_divider_concise(
                        session, agent_id, key, notice, &time, bump, cx,
                    ));
                }
            }
        }
        if let Some(item_id) = resolved_highlight_id {
            cx.default_global::<agent_chat::citations::TranscriptCitationUiState>()
                .mark_highlighted(thread_id, &item_id);
            agent_chat::citations::schedule_highlight_expiry_refresh(cx);
        }
    }

    let scroll_key = format!("coordinator:{thread_id}");
    let (scroll_handle, show_jump_pill, unread_count) =
        agent_chat::sync_transcript_scroll(&scroll_key, summary.total_count, cx);

    let scroll_view = div()
        .id("coordinator-thread")
        .size_full()
        .min_w_0()
        .overflow_hidden()
        .overflow_y_scroll()
        .track_scroll(&scroll_handle)
        .child(col);

    let mut wrapper = div()
        .relative()
        .flex_1()
        .min_w_0()
        .w_full()
        .h_full()
        .overflow_hidden()
        .child(scroll_view);

    if show_jump_pill {
        wrapper = wrapper.child(agent_chat::render_new_messages_pill(
            &scroll_key,
            unread_count,
            bump,
            cx,
        ));
    }

    wrapper.into_any_element()
}

fn render_needs_you_strip(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let open = session.snapshot.open_requests();
    let count = open.len();
    let request = open.into_iter().next()?;
    let source = session
        .agent(&request.source_id)
        .map_or("Location stream", |a| a.title.as_str());
    let summary = format!("{count} Needs you · {source}");
    let amber = AgentState::NeedsYou.color();

    Some(
        div()
            .id("coordinator-needs-you-strip")
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .justify_between()
            .w_full()
            .min_w_0()
            .h(px(NEEDS_YOU_STRIP_H))
            .overflow_hidden()
            .gap(px(8.0))
            .px(px(10.0))
            .rounded(px(6.0))
            .bg(theme::STATUS_WARN)
            .border_1()
            .border_color(amber.alpha(0.45))
            .hover(|s| s.border_color(amber))
            .cursor_pointer()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .overflow_hidden()
                    .child(components::icon(
                        AgentState::NeedsYou.icon_name(),
                        13.0,
                        amber,
                    ))
                    .child(
                        components::text(theme::size::CHROME_SMALL + bump, theme::INK, summary)
                            .font_weight(FontWeight::MEDIUM)
                            .flex_1()
                            .min_w_0()
                            .truncate(),
                    ),
            )
            .child(components::icon("chevron-right", 14.0, amber))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                s.set_tab(PanelTab::NeedsYou, cx);
            }))
            .into_any_element(),
    )
}

#[allow(clippy::too_many_arguments)]
fn render_folded_wave(
    session: &DesktopSession,
    thread_id: &str,
    wave_id: &str,
    title: &str,
    summary: &str,
    expanded: bool,
    ui: Option<&Entity<CoordinatorUiState>>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let ui_clone = ui.cloned();
    let wid = wave_id.to_owned();
    let row = div()
        .id(SharedString::from(format!("folded-wave-{wave_id}")))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(8.0))
        .h(px(29.0))
        .px(px(10.0))
        .rounded(px(6.0))
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::HAIRLINE)
        .hover(|s| s.border_color(theme::LINE))
        .cursor_pointer()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .overflow_hidden()
                .gap(px(8.0))
                .child(components::icon(
                    if expanded {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    13.0,
                    theme::TERTIARY,
                ))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        title.to_owned(),
                    )
                    .min_w_0()
                    .truncate(),
                ),
        )
        .child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                summary.to_owned(),
            )
            .flex_none(),
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            if let Some(ui_entity) = &ui_clone {
                ui_entity.update(cx, |s, cx| {
                    s.toggle_wave(&wid);
                    cx.notify();
                });
            }
        }));

    if !expanded {
        return row.into_any_element();
    }

    let mut turns: Vec<String> = session
        .snapshot
        .transcript
        .values()
        .filter(|item| item.thread_id == thread_id && item.wave_id == wave_id)
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Text(seg)) => Some(seg.text.clone()),
            _ => None,
        })
        .collect();
    let total = turns.len();
    let truncated = total.saturating_sub(EXPANDED_WAVE_LIMIT);
    turns.truncate(EXPANDED_WAVE_LIMIT);

    let mut list =
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .pl(px(18.0))
            .pr(px(10.0))
            .py(px(8.0))
            .rounded(px(6.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::HAIRLINE)
            .children(turns.into_iter().map(|line| {
                components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, line)
            }));
    if truncated > 0 {
        list = list.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            format!("{truncated} more earlier turns"),
        ));
    }

    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(row)
        .child(list)
        .into_any_element()
}

#[derive(Clone, Copy)]
enum SpeakerStyle<'a> {
    Owner,
    Coordinator,
    Agent(&'a str),
    System,
}

#[allow(clippy::too_many_arguments)]
fn render_attributed_text_segment(
    session: &DesktopSession,
    thread_id: &str,
    item_key: &str,
    seg: &v1::TextSegment,
    item_citations: &[v1::MessageCitation],
    time: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let identity = agent_chat::resolve_text_author(session, None, None, seg);
    let (author, style) = match identity {
        agent_chat::AuthorIdentity::Owner => ("You".to_owned(), SpeakerStyle::Owner),
        agent_chat::AuthorIdentity::Coordinator(name) => {
            (name.to_owned(), SpeakerStyle::Coordinator)
        }
        agent_chat::AuthorIdentity::Agent { role_key, title } => {
            (title.to_owned(), SpeakerStyle::Agent(role_key))
        }
        agent_chat::AuthorIdentity::System(name) => (name.to_owned(), SpeakerStyle::System),
    };
    let is_assistant = !matches!(style, SpeakerStyle::Owner);
    let body_color = match style {
        SpeakerStyle::Owner => theme::INK,
        SpeakerStyle::Coordinator | SpeakerStyle::Agent(_) => theme::BODY,
        SpeakerStyle::System => theme::MUTED,
    };
    let show_quote_pill = is_assistant
        && cx
            .try_global::<agent_chat::selectable_text::AssistantSelectionState>()
            .and_then(|s| s.active.as_ref())
            .is_some_and(|a| {
                a.thread_id == thread_id
                    && a.source_item_id == item_key
                    && a.selected_range().is_some()
            });
    let quote_pill = show_quote_pill.then(|| {
        agent_chat::selectable_text::render_floating_quote_pill(
            SharedString::from(format!("coord-quote-pill-{thread_id}-{item_key}")),
            Some(agent_chat::QUOTE_SHORTCUT_HINT),
            move |_, window, cx| {
                agent_chat::quote_active_assistant_selection(window, cx);
            },
        )
        .into_any_element()
    });
    let citation_cards =
        agent_chat::citations::render_message_citations(thread_id, item_key, item_citations, cx)
            .map(IntoElement::into_any_element);
    let message_key = format!("{thread_id}:{}:{item_key}", seg.author_id);
    let body_element = if is_assistant {
        agent_chat::rich_text::render_selectable_assistant_body_for_window(
            session,
            &message_key,
            thread_id,
            item_key,
            &seg.text,
            body_color,
            bump,
            session.main_window_id,
            cx,
        )
    } else {
        agent_chat::rich_text::render_rich_message_body_for_window(
            session,
            &message_key,
            &seg.text,
            body_color,
            bump,
            session.main_window_id,
            cx,
        )
    };
    render_message_block_with_body(
        &author,
        time,
        body_element,
        style,
        None,
        quote_pill,
        citation_cards,
        bump,
    )
}

fn render_message_block(
    author: &str,
    time: &str,
    body: &str,
    style: SpeakerStyle<'_>,
    evidence_chip: Option<&str>,
    bump: f32,
) -> AnyElement {
    let body_color = match style {
        SpeakerStyle::Owner => theme::INK,
        SpeakerStyle::Coordinator | SpeakerStyle::Agent(_) => theme::BODY,
        SpeakerStyle::System => theme::MUTED,
    };
    let body_element = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .text_size(px(MESSAGE_TEXT_SIZE + bump))
        .line_height(px(MESSAGE_LINE_HEIGHT + bump))
        .text_color(body_color)
        .child(body.to_owned())
        .into_any_element();
    render_message_block_with_body(
        author,
        time,
        body_element,
        style,
        evidence_chip,
        None,
        None,
        bump,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_message_block_with_body(
    author: &str,
    time: &str,
    body_element: AnyElement,
    style: SpeakerStyle<'_>,
    evidence_chip: Option<&str>,
    quote_pill: Option<AnyElement>,
    citation_cards: Option<AnyElement>,
    bump: f32,
) -> AnyElement {
    let (avatar, author_color, _body_color) = match style {
        SpeakerStyle::Owner => (
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(MESSAGE_AVATAR_SIZE))
                .rounded_full()
                .bg(theme::RAISED)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .font_family(theme::FONT_SANS)
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::INK)
                .child("JD"),
            theme::INK,
            theme::INK,
        ),
        SpeakerStyle::Coordinator => (
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(MESSAGE_AVATAR_SIZE))
                .rounded_full()
                .bg(theme::STATUS_PURPLE)
                .border_1()
                .border_color(theme::ACCENT.alpha(0.35))
                .child(components::icon("orbit", 15.0, theme::ACCENT)),
            theme::ACCENT,
            theme::BODY,
        ),
        SpeakerStyle::Agent(role_key) => (
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(MESSAGE_AVATAR_SIZE))
                .rounded(px(7.0))
                .bg(theme::TILE)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .child(components::icon(
                    theme::role_icon_name(role_key),
                    14.0,
                    theme::BODY,
                )),
            theme::INK,
            theme::BODY,
        ),
        SpeakerStyle::System => (
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(px(MESSAGE_AVATAR_SIZE))
                .rounded(px(7.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::hairline_rgba())
                .child(components::icon("info", 13.0, theme::MUTED)),
            theme::MUTED,
            theme::MUTED,
        ),
    };

    let mut header_left = div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(8.0))
        .child(
            components::text(theme::size::CHROME + bump, author_color, author.to_owned())
                .font_weight(FontWeight::SEMIBOLD),
        );
    if !time.is_empty() {
        header_left = header_left.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            time.to_owned(),
        ));
    }
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .child(header_left)
        .children(quote_pill);

    let mut content = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .overflow_hidden()
        .gap(px(4.0))
        .child(header)
        .children(citation_cards)
        .child(body_element);

    if let Some(chip) = evidence_chip {
        content = content.child(
            div().flex().flex_row().items_center().pt(px(2.0)).child(
                div()
                    .flex()
                    .items_center()
                    .h(px(22.0))
                    .px(px(8.0))
                    .rounded(px(5.0))
                    .bg(theme::RAISED)
                    .border_1()
                    .border_color(theme::LINE)
                    .child(components::mono(
                        theme::size::MONO_COUNTER + bump,
                        theme::BODY,
                        chip.to_owned(),
                    )),
            ),
        );
    }

    div()
        .flex()
        .flex_row()
        .items_start()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(10.0))
        .child(avatar)
        .child(content)
        .into_any_element()
}

fn timeline_spawn_agent_ids(snapshot: &StoreSnapshot, thread_id: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut spawns: Vec<(u64, &str)> = snapshot
        .transcript
        .values()
        .filter(|item| item.thread_id == thread_id && item.wave_id == WAVE_03)
        .filter_map(|item| match &item.body {
            Some(v1::transcript_item::Body::Spawn(notice)) => {
                Some((item.ordinal, notice.child_agent_id.as_str()))
            }
            _ => None,
        })
        .collect();
    spawns.sort_by_key(|(ordinal, _)| *ordinal);

    for (_, child_id) in spawns {
        if snapshot.agents.contains_key(child_id) && !ids.iter().any(|id| id == child_id) {
            ids.push(child_id.to_owned());
        }
    }
    if ids.is_empty() {
        for fallback in [
            AGENT_LOCATION_STREAM,
            AGENT_MAP_VIEW,
            AGENT_EVENTS,
            AGENT_ROUTE_REPLAY,
        ] {
            if snapshot.agents.contains_key(fallback) && !ids.iter().any(|id| id == fallback) {
                ids.push(fallback.to_owned());
            }
        }
    } else if snapshot.agents.contains_key(AGENT_LOCATION_STREAM)
        && !ids.iter().any(|id| id == AGENT_LOCATION_STREAM)
    {
        ids.insert(0, AGENT_LOCATION_STREAM.to_owned());
    }
    ids.truncate(4);
    ids
}

fn spawn_card_progress(state: AgentState) -> f32 {
    match state {
        AgentState::Done => 1.0,
        AgentState::Running => 0.68,
        AgentState::NeedsYou => 0.72,
        AgentState::Waiting => 0.50,
        AgentState::Queued => 0.15,
        AgentState::Failed | AgentState::Stopped => 0.25,
    }
}

fn render_spawn_card(
    session: &DesktopSession,
    agent_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let agent = session.agent(agent_id)?;
    let state = DesktopSession::agent_state(agent).unwrap_or(AgentState::Waiting);
    let selected = session.selected_agent_id.as_deref() == Some(agent_id);
    let overlay = theme::reconnecting_overlay(state, agent.overlay.as_ref());
    let role_label = capitalize_role(&agent.role_key);
    let route_view = resolve_agent_route_view(&session.snapshot, agent_id);
    let subtitle = format!("{role_label} · {}", route_view.display_full);
    let target_id = agent_id.to_owned();

    let mut right = div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(components::status_badge(state));
    if overlay.is_some() {
        let attempt = agent.overlay.as_ref().map(|o| o.attempt);
        right = right.child(components::reconnecting_badge(attempt));
    }
    right = right.child(components::icon("chevron-right", 14.0, theme::TERTIARY));

    let card = div()
        .id(SharedString::from(format!("spawn-card-{agent_id}")))
        .flex()
        .flex_col()
        .justify_between()
        .w_full()
        .min_w_0()
        .h(px(SPAWN_CARD_H))
        .overflow_hidden()
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(if selected {
            theme::ACCENT
        } else {
            theme::HAIRLINE
        })
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .child(
            div()
                .flex_1()
                .flex()
                .flex_row()
                .items_center()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .gap(px(10.0))
                .px(px(12.0))
                .child(components::role_tile(&agent.role_key).flex_none())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .overflow_hidden()
                        .child(
                            components::title(theme::size::NODE_TITLE + bump, agent.title.clone())
                                .w_full()
                                .min_w_0()
                                .truncate(),
                        )
                        .child(
                            components::metadata(theme::size::CHROME_SMALL + bump, subtitle)
                                .w_full()
                                .min_w_0()
                                .truncate(),
                        ),
                )
                .child(right),
        )
        .child(components::progress_bar(
            spawn_card_progress(state),
            state.color(),
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.open_agent_inline_by_id(&target_id, cx);
        }));

    Some(card.into_any_element())
}

#[derive(Clone, Debug, PartialEq)]
enum CoordinatorTimelineEntry {
    Transcript {
        key: String,
        ts: (i64, i32),
        ordinal: u64,
    },
    FallbackHandoff {
        agent_id: String,
        key: String,
        notice: Box<v1::HandoffNotice>,
        occurred_at: Option<(i64, i32)>,
        ts: (i64, i32),
        pin_generation: u64,
    },
}

impl CoordinatorTimelineEntry {
    fn sort_key(&self) -> ((i64, i32), u8, u64, &str) {
        match self {
            Self::Transcript { key, ts, ordinal } => (*ts, 0, *ordinal, key.as_str()),
            Self::FallbackHandoff {
                key,
                ts,
                pin_generation,
                ..
            } => (*ts, 1, *pin_generation, key.as_str()),
        }
    }
}

fn latest_fallback_route_event_entry(
    snapshot: &StoreSnapshot,
    root_id: &str,
) -> Option<CoordinatorTimelineEntry> {
    let event = snapshot
        .route_events
        .values()
        .filter(|e| e.from_route.is_some() || !e.from_account_key.is_empty())
        .max_by_key(|e| {
            (
                e.occurred_at
                    .as_ref()
                    .map_or((0i64, 0i32), |t| (t.seconds, t.nanos)),
                e.pin_generation,
            )
        })?;
    let reason = match event
        .kind
        .and_then(|raw| v1::RouteEventKind::try_from(raw).ok())
    {
        Some(v1::RouteEventKind::Rollover) => v1::HandoffReason::Quota,
        Some(v1::RouteEventKind::Failback) => v1::HandoffReason::Failback,
        _ => v1::HandoffReason::Manual,
    };
    let same_route = event.from_route == event.to_route;
    let cache_impact = if same_route {
        v1::CacheImpact::Partial
    } else {
        v1::CacheImpact::Cold
    };
    let notice = v1::HandoffNotice {
        from_route: event.from_route.clone(),
        to_route: event.to_route.clone(),
        reason: Some(reason as i32),
        summary_stats: None,
        cache_impact: Some(cache_impact as i32),
        from_account_key: event.from_account_key.clone(),
        to_account_key: event.to_account_key.clone(),
        context_policy: Some(if same_route {
            v1::ContextPolicy::Keep as i32
        } else {
            v1::ContextPolicy::Compact as i32
        }),
        pin_generation: event.pin_generation,
        artifact_ref: None,
    };
    let occurred_at = event.occurred_at.as_ref().map(|t| (t.seconds, t.nanos));
    let agent_id = if event.agent_id.is_empty() {
        root_id.to_owned()
    } else {
        event.agent_id.clone()
    };
    let key = event
        .r#ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("coord-route-event")
        .to_owned();
    Some(CoordinatorTimelineEntry::FallbackHandoff {
        agent_id,
        key,
        notice: Box::new(notice),
        occurred_at,
        ts: occurred_at.unwrap_or((i64::MAX, 0)),
        pin_generation: event.pin_generation,
    })
}

fn ordered_coordinator_timeline(
    snapshot: &StoreSnapshot,
    root_id: &str,
    item_keys: &[String],
    include_fallback_handoff: bool,
) -> Vec<CoordinatorTimelineEntry> {
    let mut entries = Vec::with_capacity(item_keys.len() + 1);
    let mut has_transcript_handoff = false;
    for key in item_keys {
        let Some(item) = snapshot.transcript.get(key) else {
            continue;
        };
        match item.body.as_ref() {
            Some(v1::transcript_item::Body::Spawn(_)) | None => continue,
            Some(v1::transcript_item::Body::Handoff(_)) => {
                has_transcript_handoff = true;
            }
            _ => {}
        }
        let ts = item
            .occurred_at
            .as_ref()
            .map_or((i64::MAX, 0), |t| (t.seconds, t.nanos));
        entries.push(CoordinatorTimelineEntry::Transcript {
            key: key.clone(),
            ts,
            ordinal: item.ordinal,
        });
    }
    if include_fallback_handoff
        && !has_transcript_handoff
        && let Some(fallback) = latest_fallback_route_event_entry(snapshot, root_id)
    {
        entries.push(fallback);
    }
    entries.sort_by(|a, b| a.sort_key().cmp(&b.sort_key()));
    entries
}

fn render_latest_handoff_divider(
    session: &DesktopSession,
    root_id: &str,
    thread_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    if let Some((key, item, notice)) = session
        .snapshot
        .transcript
        .iter()
        .filter(|(_, item)| item.thread_id == thread_id)
        .filter_map(|(k, item)| match &item.body {
            Some(v1::transcript_item::Body::Handoff(notice)) => Some((k, item, notice)),
            _ => None,
        })
        .max_by_key(|(_, item, _)| {
            (
                item.occurred_at
                    .as_ref()
                    .map_or((0i64, 0i32), |t| (t.seconds, t.nanos)),
                item.ordinal,
            )
        })
    {
        let time =
            agent_chat::format_timestamp(item.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)));
        let item_key = item
            .r#ref
            .as_ref()
            .map(|r| r.id.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(key.as_str());
        return Some(agent_chat::render_handoff_divider_concise(
            session, root_id, item_key, notice, &time, bump, cx,
        ));
    }

    let CoordinatorTimelineEntry::FallbackHandoff {
        agent_id,
        key,
        notice,
        occurred_at,
        ..
    } = latest_fallback_route_event_entry(&session.snapshot, root_id)?
    else {
        return None;
    };
    let time = agent_chat::format_timestamp(occurred_at);
    Some(agent_chat::render_handoff_divider_concise(
        session, &agent_id, &key, &notice, &time, bump, cx,
    ))
}

fn current_editing_queue_item(ui: Option<&Entity<CoordinatorUiState>>, cx: &App) -> Option<String> {
    if let Some(ui_entity) = ui {
        ui_entity.read(cx).editing_queue_item.clone()
    } else {
        cx.try_global::<CoordinatorComposerState>()
            .and_then(|s| s.editing_queue_fallback.clone())
    }
}

fn set_editing_queue_item(
    ui: Option<&Entity<CoordinatorUiState>>,
    item_id: Option<String>,
    cx: &mut App,
) {
    if let Some(ui_entity) = ui {
        ui_entity.update(cx, |s, cx| {
            s.editing_queue_item = item_id;
            cx.notify();
        });
    } else {
        cx.default_global::<CoordinatorComposerState>()
            .editing_queue_fallback = item_id;
    }
}

#[allow(clippy::too_many_arguments)]
fn render_queue_section(
    session: &DesktopSession,
    target: &AgentTarget,
    entries: &[akort_client::QueueEntry],
    editor_open: bool,
    ui: Option<&Entity<CoordinatorUiState>>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let count = entries.len();
    let ui_clone = ui.cloned();
    let summary_row = div()
        .id("coordinator-queue-summary")
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(4.0))
        .py(px(3.0))
        .cursor_pointer()
        .child(components::icon(
            if editor_open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            13.0,
            AgentState::Queued.color(),
        ))
        .child(
            components::text(
                theme::size::CHROME + bump,
                AgentState::Queued.color(),
                format!("{count} Queued · Edit queue"),
            )
            .font_weight(FontWeight::MEDIUM),
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let next = !editor_open;
            s.queue_editor_open = next;
            if let Some(ui_entity) = &ui_clone {
                ui_entity.update(cx, |u, cx| {
                    u.queue_editor_open = next;
                    if !next {
                        u.editing_queue_item = None;
                    }
                    cx.notify();
                });
            }
            cx.notify();
        }));

    if !editor_open {
        return summary_row.into_any_element();
    }

    let editing_id = current_editing_queue_item(ui, cx);

    let mut list = div()
        .id("coordinator-queue-list")
        .flex()
        .flex_col()
        .gap(px(6.0))
        .max_h(px(200.0))
        .overflow_y_scroll()
        .p(px(10.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::LINE);

    for (idx, entry) in entries.iter().enumerate() {
        let label = entry
            .text
            .clone()
            .unwrap_or_else(|| queue_fallback_label(&entry.item_id, idx));
        let is_editing = editing_id.as_deref() == Some(entry.item_id.as_str());

        if is_editing {
            let edit_key = format!("queue-edit:{}", entry.item_id);
            let mut cfg = TextInputConfig::single_line("Edit queued prompt…");
            cfg.font_size = theme::size::CHROME_SMALL + bump;
            cfg.line_height = 18.0 + bump;
            let input_entity = text_input::input_for(&edit_key, cfg, cx);
            let entity_id = input_entity.entity_id();
            let needs_sub = cx
                .try_global::<CoordinatorComposerState>()
                .and_then(|s| s.queue_edit_subs.get(&edit_key))
                .is_none_or(|(id, _)| *id != entity_id);
            if needs_sub {
                input_entity.update(cx, |ti, cx| ti.sync_external(&label, cx));
                let item_id_sub = entry.item_id.clone();
                let ui_sub = ui.cloned();
                let sub = cx.subscribe(&input_entity, move |s, entity, ev: &TextInputEvent, cx| {
                    if *ev == TextInputEvent::Submit {
                        let next_text = entity.read(cx).text().trim().to_owned();
                        if !next_text.is_empty() {
                            let rpc = s
                                .store
                                .edit_queue(&item_id_sub, QueueEdit::Replace(next_text));
                            s.rt.spawn(rpc);
                        }
                        set_editing_queue_item(ui_sub.as_ref(), None, cx);
                        cx.notify();
                    }
                });
                cx.default_global::<CoordinatorComposerState>()
                    .queue_edit_subs
                    .insert(edit_key.clone(), (entity_id, sub));
            }
            let save_input = input_entity.clone();
            let save_item_id = entry.item_id.clone();
            let ui_save = ui.cloned();
            let ui_cancel = ui.cloned();

            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .bg(theme::RAISED)
                    .border_1()
                    .border_color(theme::ACCENT.alpha(0.6))
                    .child(div().flex_1().min_w_0().child(input_entity))
                    .child(
                        components::secondary_button(
                            SharedString::from(format!("q-save-{idx}")),
                            "Save",
                        )
                        .h(px(22.0))
                        .px(px(8.0))
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, _, cx| {
                                let next_text = save_input.read(cx).text().trim().to_owned();
                                if !next_text.is_empty() {
                                    let rpc = s
                                        .store
                                        .edit_queue(&save_item_id, QueueEdit::Replace(next_text));
                                    s.rt.spawn(rpc);
                                }
                                set_editing_queue_item(ui_save.as_ref(), None, cx);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        components::secondary_button(
                            SharedString::from(format!("q-cancel-{idx}")),
                            "Cancel",
                        )
                        .h(px(22.0))
                        .px(px(8.0))
                        .on_click(cx.listener(
                            move |_, _: &ClickEvent, _, cx| {
                                set_editing_queue_item(ui_cancel.as_ref(), None, cx);
                                cx.notify();
                            },
                        )),
                    ),
            );
            continue;
        }

        let item_id_hold = entry.item_id.clone();
        let next_held = !entry.held;
        let item_id_rm = entry.item_id.clone();
        let rm_thread_id = target.thread_id.clone();
        let rm_text = label.clone();
        let store_hold = session.store.clone();
        let rt_hold = session.rt.clone();
        let store_rm = session.store.clone();
        let rt_rm = session.rt.clone();
        let steer_target = target.clone();
        let steer_item_id = entry.item_id.clone();
        let edit_item_id = entry.item_id.clone();
        let edit_seed_text = label.clone();
        let ui_edit = ui.cloned();

        let mut actions = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.0));

        if entries.len() > 1 {
            if idx > 0 {
                let up_id = entry.item_id.clone();
                let before_id = entries[idx - 1].item_id.clone();
                let store_up = session.store.clone();
                let rt_up = session.rt.clone();
                actions = actions.child(
                    div()
                        .id(SharedString::from(format!("q-up-{idx}")))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(5.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .hover(|s| s.border_color(theme::HOVER_EDGE))
                        .cursor_pointer()
                        .tooltip(components::text_tooltip("Move up"))
                        .child(components::icon("arrow-up", 11.0, theme::BODY))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, _| {
                            let rpc = store_up
                                .edit_queue(&up_id, QueueEdit::MoveBefore(Some(before_id.clone())));
                            rt_up.spawn(rpc);
                        })),
                );
            }
            if idx + 1 < entries.len() {
                let down_id = entry.item_id.clone();
                let before_after_next = entries.get(idx + 2).map(|e| e.item_id.clone());
                let store_down = session.store.clone();
                let rt_down = session.rt.clone();
                actions = actions.child(
                    div()
                        .id(SharedString::from(format!("q-down-{idx}")))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(22.0))
                        .rounded(px(5.0))
                        .bg(theme::PANEL)
                        .border_1()
                        .border_color(theme::CARD_EDGE)
                        .hover(|s| s.border_color(theme::HOVER_EDGE))
                        .cursor_pointer()
                        .tooltip(components::text_tooltip("Move down"))
                        .child(components::icon("arrow-down", 11.0, theme::BODY))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, _| {
                            let rpc = store_down.edit_queue(
                                &down_id,
                                QueueEdit::MoveBefore(before_after_next.clone()),
                            );
                            rt_down.spawn(rpc);
                        })),
                );
            }
        }

        actions = actions
            .child(
                components::secondary_button(SharedString::from(format!("q-edit-{idx}")), "Edit")
                    .h(px(22.0))
                    .px(px(7.0))
                    .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        let edit_key = format!("queue-edit:{edit_item_id}");
                        let input = text_input::input_for(
                            &edit_key,
                            TextInputConfig::single_line("Edit queued prompt…"),
                            cx,
                        );
                        input.update(cx, |ti, cx| ti.sync_external(&edit_seed_text, cx));
                        set_editing_queue_item(ui_edit.as_ref(), Some(edit_item_id.clone()), cx);
                        cx.notify();
                    })),
            )
            .child(
                components::secondary_button(
                    SharedString::from(format!("q-hold-{idx}")),
                    if entry.held { "Release" } else { "Hold" },
                )
                .h(px(22.0))
                .px(px(7.0))
                .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, _| {
                    let rpc = store_hold.edit_queue(&item_id_hold, QueueEdit::SetHeld(next_held));
                    rt_hold.spawn(rpc);
                })),
            )
            .child(
                components::secondary_button(
                    SharedString::from(format!("q-steer-{idx}")),
                    "Steer now",
                )
                .h(px(22.0))
                .px(px(7.0))
                .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.steer_queue_item(&steer_target, &steer_item_id, cx);
                })),
            )
            .child(
                div()
                    .id(SharedString::from(format!("q-rm-{idx}")))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.0))
                    .rounded(px(6.0))
                    .bg(theme::PANEL)
                    .border_1()
                    .border_color(theme::CARD_EDGE)
                    .text_color(theme::BODY)
                    .hover(|s| s.text_color(theme::DANGER).border_color(theme::DANGER))
                    .cursor_pointer()
                    .child(components::icon("x", 12.0, theme::BODY))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        let rpc = store_rm.edit_queue(&item_id_rm, QueueEdit::Remove);
                        rt_rm.spawn(rpc);
                        s.push_undo_toast(
                            "Removed queued prompt",
                            "Undo",
                            ToastUndoAction::RestoreQueueItem {
                                thread_id: rm_thread_id.clone(),
                                text: rm_text.clone(),
                            },
                            cx,
                        );
                    })),
            );

        list = list.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(8.0))
                .py(px(6.0))
                .rounded(px(6.0))
                .bg(theme::RAISED)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .overflow_hidden()
                        .child(components::mono(
                            theme::size::MONO_COUNTER + bump,
                            AgentState::Queued.color(),
                            format!("{}", idx + 1),
                        ))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                if entry.held {
                                    theme::TERTIARY
                                } else {
                                    theme::BODY
                                },
                                if entry.held {
                                    format!("{label} (held)")
                                } else {
                                    label
                                },
                            )
                            .min_w_0()
                            .truncate(),
                        ),
                )
                .child(actions),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(summary_row)
        .child(list)
        .into_any_element()
}

fn coordinator_queue_is_primary_for(
    active_tab: PanelTab,
    inline_agent_open: bool,
    overlay_owns_focus: bool,
    settings_or_management_open: bool,
    standalone_popout: bool,
) -> bool {
    let panel_owns_primary = !standalone_popout
        && (inline_agent_open || active_tab == PanelTab::NeedsYou || settings_or_management_open);
    !overlay_owns_focus && !panel_owns_primary
}

fn coordinator_queue_is_primary(session: &DesktopSession, standalone_popout: bool) -> bool {
    let overlay_owns_focus = if standalone_popout {
        false
    } else {
        session.main_window_overlay_open()
    };
    let settings_or_management_open = session.settings_open || session.active_management.is_some();
    coordinator_queue_is_primary_for(
        session.active_tab,
        session.inline_agent.is_some(),
        overlay_owns_focus,
        settings_or_management_open,
        standalone_popout,
    )
}

fn ensure_coordinator_input(
    session: &DesktopSession,
    target: &AgentTarget,
    standalone_popout: bool,
    placeholder: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> (String, Entity<TextInput>) {
    let draft_key = if standalone_popout {
        format!("coordinator-composer:popout:{}", target.agent_id)
    } else if let Some(win_id) = session.main_window_id {
        format!("coordinator-composer:main:{win_id:?}:{}", target.agent_id)
    } else {
        format!("coordinator-composer:main:{}", target.agent_id)
    };
    let mut config = TextInputConfig::composer(placeholder);
    config.font_size = theme::size::CONVERSATION + bump;
    config.line_height = 20.0 + bump;
    let input = text_input::input_for(&draft_key, config, cx);

    if !standalone_popout {
        let handle = input.focus_handle(cx);
        cx.default_global::<CoordinatorComposerState>().focus_handle = Some(handle);
    }

    let ext_draft = session.thread_draft(&target.thread_id);
    let needs_sync = cx
        .try_global::<CoordinatorComposerState>()
        .and_then(|s| s.last_synced_drafts.get(&draft_key))
        .is_none_or(|prev| prev != &ext_draft);
    if needs_sync {
        input.update(cx, |ti, cx| ti.sync_external(&ext_draft, cx));
        cx.default_global::<CoordinatorComposerState>()
            .last_synced_drafts
            .insert(draft_key.clone(), ext_draft);
    }

    let entity_id = input.entity_id();
    let needs_sub = cx
        .try_global::<CoordinatorComposerState>()
        .and_then(|s| s.subscriptions.get(&draft_key))
        .is_none_or(|(id, _)| *id != entity_id);

    let presentation = if standalone_popout {
        AgentPresentation::Detached
    } else {
        AgentPresentation::Inline
    };
    if needs_sub {
        let sub_target = target.clone();
        let sub_key = draft_key.clone();
        let sub = cx.subscribe(
            &input,
            move |s, entity, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(text) => {
                    agent_chat::delivery::set_slash_popup_dismissed(
                        &sub_target.thread_id,
                        false,
                        cx,
                    );
                    cx.default_global::<CoordinatorComposerState>()
                        .last_synced_drafts
                        .insert(sub_key.clone(), text.clone());
                    s.set_thread_draft(&sub_target.thread_id, text.clone(), cx);
                }
                TextInputEvent::Submit => {
                    let current = entity.read(cx).text().to_owned();
                    agent_chat::StagedComposerAttachment::submit_for_target(
                        s,
                        &sub_target,
                        &current,
                        presentation,
                        cx,
                    );
                }
                TextInputEvent::SecondarySubmit => {
                    let current = entity.read(cx).text().to_owned();
                    agent_chat::StagedComposerAttachment::steer_for_target(
                        s,
                        &sub_target,
                        &current,
                        cx,
                    );
                }
                TextInputEvent::Tab(false) => {
                    let current = entity.read(cx).text().to_owned();
                    let dismissed =
                        agent_chat::delivery::is_slash_popup_dismissed(&sub_target.thread_id, cx);
                    if agent_chat::delivery::should_show_slash_popup(&current, dismissed) {
                        let completed = "/clear ".to_owned();
                        entity.update(cx, |ti, cx| ti.set_text(completed.clone(), cx));
                        cx.default_global::<CoordinatorComposerState>()
                            .last_synced_drafts
                            .insert(sub_key.clone(), completed.clone());
                        s.set_thread_draft(&sub_target.thread_id, completed, cx);
                    }
                }
                TextInputEvent::TertiarySubmit
                | TextInputEvent::Up
                | TextInputEvent::Down
                | TextInputEvent::Tab(true) => {}
            },
        );
        cx.default_global::<CoordinatorComposerState>()
            .subscriptions
            .insert(draft_key.clone(), (entity_id, sub));
    }

    cx.default_global::<CoordinatorComposerState>()
        .inputs
        .insert(draft_key.clone(), (target.thread_id.clone(), input.clone()));

    (draft_key, input)
}

fn render_composer(
    session: &DesktopSession,
    layout: &LayoutRects,
    target: &AgentTarget,
    standalone_popout: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let target_name = if standalone_popout {
        session
            .agent(&target.agent_id)
            .map(|a| a.title.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| target.agent_id.clone())
    } else {
        "Coordinator".to_owned()
    };
    let placeholder = format!("Message {target_name}…");

    let (draft_key, input_entity) =
        ensure_coordinator_input(session, target, standalone_popout, placeholder, bump, cx);
    let draft_text = input_entity.read(cx).text().to_owned();
    let draft_is_blank = draft_text.trim().is_empty();
    let presentation = if standalone_popout {
        AgentPresentation::Detached
    } else {
        AgentPresentation::Inline
    };
    let is_running = session.is_thread_running(&target.thread_id);
    let delivery_pills =
        agent_chat::delivery::render_delivery_mode_pills(&target.thread_id, is_running, cx);
    let citation_strip =
        agent_chat::citations::render_composer_citation_strip_for_app(&target.thread_id, cx);
    let slash_dismissed = agent_chat::delivery::is_slash_popup_dismissed(&target.thread_id, cx);
    let slash_popup = {
        let tid = target.thread_id.clone();
        let slash_input = input_entity.clone();
        let slash_draft_key = draft_key.clone();
        let slash_session = cx.entity();
        agent_chat::delivery::render_slash_command_popup(
            &draft_text,
            slash_dismissed,
            move |_, window, cx| {
                if is_running {
                    let completed = "/clear ".to_owned();
                    slash_input.update(cx, |ti, cx| ti.set_text(completed.clone(), cx));
                    cx.default_global::<CoordinatorComposerState>()
                        .last_synced_drafts
                        .insert(slash_draft_key.clone(), completed.clone());
                    slash_session.update(cx, |s, cx| s.set_thread_draft(&tid, completed, cx));
                    slash_input.update(cx, |ti, cx| ti.focus(window, cx));
                } else {
                    let current = slash_input.read(cx).text().to_owned();
                    agent_chat::delivery::set_slash_popup_dismissed(&tid, false, cx);
                    slash_session.update(cx, |s, cx| {
                        s.clear_context_for_thread_with_draft(tid.clone(), Some(current), cx);
                    });
                }
                window.refresh();
            },
            cx,
        )
    };

    let route_view = resolve_agent_route_view(&session.snapshot, &target.agent_id);
    let route_agent_id = target.agent_id.clone();
    let route_picker_active = session.route_picker_open
        && session
            .route_picker_target_agent
            .as_deref()
            .is_none_or(|id| id == target.agent_id);

    let queue_is_primary =
        coordinator_queue_is_primary(session, standalone_popout) && !draft_is_blank;
    let stop_target = target.agent_id.clone();
    let send_target = target.clone();
    let send_input = input_entity.clone();
    let steer_target = target.clone();
    let steer_input = input_entity.clone();

    let send_cta = {
        let base = div()
            .id("composer-queue")
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .h(px(28.0))
            .px(px(12.0))
            .rounded(px(7.0))
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .child("Send")
            .tooltip(components::text_tooltip(if draft_is_blank {
                "Type a message to send or queue"
            } else {
                "Send or queue message (Enter)"
            }))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let text = send_input.read(cx).text().to_owned();
                agent_chat::StagedComposerAttachment::submit_for_target(
                    s,
                    &send_target,
                    &text,
                    presentation,
                    cx,
                );
            }));
        if draft_is_blank {
            base.bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .text_color(theme::DISABLED)
                .cursor_not_allowed()
        } else if queue_is_primary {
            base.bg(theme::PRIMARY)
                .text_color(theme::ON_PRIMARY)
                .cursor_pointer()
                .hover(|s| s.bg(theme::PRIMARY.alpha(0.92)))
        } else {
            base.bg(theme::RAISED)
                .border_1()
                .border_color(theme::HAIRLINE)
                .text_color(theme::INK)
                .cursor_pointer()
                .hover(|s| s.border_color(theme::HOVER_EDGE))
        }
    };

    let steer_shortcut = shortcuts::chord("↵");
    let steer_cta = {
        let base = div()
            .id("composer-steer")
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(5.0))
            .h(px(28.0))
            .px(px(10.0))
            .rounded(px(7.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME, bump))
            .font_weight(FontWeight::MEDIUM)
            .child("Steer")
            .child(components::keycap(steer_shortcut.clone()))
            .tooltip(components::tooltip_with_shortcut(
                if session.composer_steer_native {
                    "Steer current turn now"
                } else {
                    "Restart turn with this message"
                },
                steer_shortcut,
            ))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let text = steer_input.read(cx).text().to_owned();
                agent_chat::StagedComposerAttachment::steer_for_target(s, &steer_target, &text, cx);
            }));
        if draft_is_blank {
            base.text_color(theme::DISABLED).cursor_not_allowed()
        } else {
            base.text_color(theme::BODY).cursor_pointer().hover(|s| {
                s.bg(theme::RAISED)
                    .border_color(theme::HOVER_EDGE)
                    .text_color(theme::INK)
            })
        }
    };

    let controls_left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .overflow_hidden()
        .gap(px(6.0))
        .child(
            div()
                .id("composer-route-pill")
                .min_w_0()
                .flex_shrink(1.0)
                .overflow_hidden()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(7.0))
                .bg(theme::RAISED)
                .border_1()
                .border_color(if route_picker_active {
                    theme::ACCENT
                } else {
                    theme::LINE
                })
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .text_color(theme::BODY)
                .cursor_pointer()
                .tooltip(components::tooltip_with_shortcut(
                    "Switch model / Context handoff",
                    shortcuts::chord("M"),
                ))
                .child(div().min_w_0().truncate().child(route_view.display_pill))
                .child(components::icon("chevron-down", 12.0, theme::TERTIARY))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.open_route_picker_for(Some(route_agent_id.clone()), cx);
                })),
        )
        .children(delivery_pills)
        .child(
            div()
                .id("composer-steer-mode")
                .flex_none()
                .flex()
                .items_center()
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(7.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::CARD_EDGE)
                .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                .text_color(theme::MUTED)
                .cursor_pointer()
                .child(if session.composer_steer_native {
                    "Live steer"
                } else {
                    "Restart & steer"
                })
                .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                    s.composer_steer_native = !s.composer_steer_native;
                    cx.notify();
                })),
        );

    let controls_right = div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .child(
            components::danger_button("composer-stop", "Stop")
                .flex_none()
                .h(px(28.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.stop_agent(&stop_target, cx);
                })),
        )
        .child(steer_cta)
        .child(send_cta);

    let target_pill = div()
        .id("composer-target-pill")
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .h(px(20.0))
        .px(px(7.0))
        .rounded(px(5.0))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::hairline_rgba())
        .child(
            components::text(
                theme::size::TRAY_LABEL + bump,
                theme::MUTED,
                "To: Coordinator",
            )
            .font_weight(FontWeight::MEDIUM),
        )
        .into_any_element();

    let esc_input = input_entity.clone();
    let esc_thread_id = target.thread_id.clone();
    let mut container = div()
        .id(SharedString::from(format!("composer-box-{draft_key}")))
        .flex()
        .flex_col()
        .justify_between()
        .w_full()
        .min_w_0()
        .gap(px(6.0))
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(layout.composer_radius))
        .bg(theme::COMPOSER)
        .border_1()
        .border_color(gpui::Hsla::from(theme::CARD_EDGE))
        .capture_key_down(cx.listener(move |_, event: &KeyDownEvent, _window, cx| {
            let ks = &event.keystroke;
            if ks.key == "escape"
                && !ks.modifiers.control
                && !ks.modifiers.platform
                && !ks.modifiers.alt
                && !ks.modifiers.shift
            {
                let current = esc_input.read(cx).text().to_owned();
                let dismissed = agent_chat::delivery::is_slash_popup_dismissed(&esc_thread_id, cx);
                if agent_chat::delivery::should_show_slash_popup(&current, dismissed) {
                    agent_chat::delivery::set_slash_popup_dismissed(&esc_thread_id, true, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
            }
        }));

    if !standalone_popout {
        container = container.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .min_w_0()
                .child(target_pill),
        );
    }

    let box_el = container
        .children(citation_strip)
        .child(
            div()
                .id(SharedString::from(format!("composer-input-{draft_key}")))
                .w_full()
                .min_w_0()
                .min_h(px(22.0))
                .child(input_entity),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .min_w_0()
                .gap(px(6.0))
                .child(controls_left)
                .child(controls_right),
        );

    if let Some(popup) = slash_popup {
        return div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .child(popup)
            .child(box_el)
            .into_any_element();
    }

    box_el.into_any_element()
}

fn capitalize_role(role: &str) -> &'static str {
    match role {
        "coordinator" | "root" => "Coordinator",
        "lead" => "Lead",
        "worker" | "build" | "builder" | "implementer" => "Builder",
        "reviewer" | "review" => "Reviewer",
        "watcher" => "Watcher",
        "tester" | "verify" => "Verify",
        _ => "Agent",
    }
}

fn queue_fallback_label(item_id: &str, idx: usize) -> String {
    match item_id {
        "queue-001" => "Add a fallback marker test".to_owned(),
        "queue-002" => "Summarize Batch 3 when all leads finish".to_owned(),
        _ => format!("Queued message {}", idx + 1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AssetSource;

    #[test]
    fn zero_left_wave_gutter_width_in_all_modes() {
        let modes = [
            LayoutMode::Portrait,
            LayoutMode::Laptop,
            LayoutMode::Expanded,
            LayoutMode::Wide,
        ];
        for mode in modes {
            assert_eq!(left_wave_gutter_width(mode), 0.0);
        }
    }

    #[test]
    fn batch_progress_copy_uses_plain_language_without_barrier_jargon() {
        assert_eq!(batch_progress_label(4, 6), "Waiting on 4/6 leads");
        assert_eq!(batch_progress_label(6, 6), "All 6 leads done");
        assert_eq!(batch_progress_label(0, 3), "Waiting on 0/3 leads");
    }

    #[test]
    fn spawn_cards_render_once_in_timeline_order_with_no_leading_strip() {
        let mut snapshot = StoreSnapshot::default();
        let agents = std::sync::Arc::make_mut(&mut snapshot.agents);
        for (id, title) in [
            (AGENT_LOCATION_STREAM, "Location stream"),
            (AGENT_MAP_VIEW, "Map view"),
            (AGENT_EVENTS, "Events"),
        ] {
            agents.insert(
                id.to_owned(),
                v1::Agent {
                    title: title.to_owned(),
                    ..Default::default()
                },
            );
        }

        let transcript = std::sync::Arc::make_mut(&mut snapshot.transcript);
        let spawns = [
            ("item-3", 30_u64, AGENT_EVENTS),
            ("item-1", 10_u64, AGENT_LOCATION_STREAM),
            ("item-2", 20_u64, AGENT_MAP_VIEW),
            ("item-dup", 25_u64, AGENT_MAP_VIEW),
        ];
        for (item_id, ordinal, child_id) in spawns {
            transcript.insert(
                item_id.to_owned(),
                v1::TranscriptItem {
                    thread_id: "thread-coord".to_owned(),
                    wave_id: WAVE_03.to_owned(),
                    ordinal,
                    body: Some(v1::transcript_item::Body::Spawn(v1::SpawnNotice {
                        child_agent_id: child_id.to_owned(),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
            );
        }

        let ordered = timeline_spawn_agent_ids(&snapshot, "thread-coord");
        assert_eq!(
            ordered,
            vec![
                AGENT_LOCATION_STREAM.to_owned(),
                AGENT_MAP_VIEW.to_owned(),
                AGENT_EVENTS.to_owned(),
            ]
        );
    }

    #[test]
    fn needs_you_strip_height_is_32px() {
        assert_eq!(NEEDS_YOU_STRIP_H, 32.0);
    }

    #[test]
    fn coordinator_queue_primary_emphasis_toggles_off_when_inline_agent_open() {
        assert!(coordinator_queue_is_primary_for(
            PanelTab::Tree,
            false,
            false,
            false,
            false,
        ));
        assert!(!coordinator_queue_is_primary_for(
            PanelTab::NeedsYou,
            false,
            false,
            false,
            false,
        ));
        assert!(!coordinator_queue_is_primary_for(
            PanelTab::Tree,
            true,
            false,
            false,
            false,
        ));
        assert!(!coordinator_queue_is_primary_for(
            PanelTab::Tree,
            false,
            true,
            false,
            false,
        ));
        assert!(!coordinator_queue_is_primary_for(
            PanelTab::Tree,
            false,
            false,
            true,
            false,
        ));
        assert!(coordinator_queue_is_primary_for(
            PanelTab::NeedsYou,
            true,
            false,
            true,
            true,
        ));
    }

    #[gpui::test]
    fn coordinator_transcript_cache_hits_on_same_revision_and_rebuilds_on_change(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut map = BTreeMap::new();
        map.insert(
            "ti-1".to_owned(),
            v1::TranscriptItem {
                thread_id: "thread-coord".to_owned(),
                wave_id: WAVE_03.to_owned(),
                ordinal: 1,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: AGENT_COORDINATOR.to_owned(),
                    text: "Batch 3 update".to_owned(),
                    author_role: Some(
                        v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32,
                    ),
                    author_label: Some("Coordinator".to_owned()),
                    continuation_ref: None,
                })),
                ..Default::default()
            },
        );
        let mut snapshot = StoreSnapshot {
            revision: 10,
            transcript: Arc::new(map),
            ..StoreSnapshot::default()
        };

        cx.update(|cx| {
            let first = cached_coordinator_summary(&snapshot, "thread-coord", cx);
            assert_eq!(first.total_count, 1);
            assert_eq!(first.wave3_item_keys.as_slice(), ["ti-1"]);
            assert_eq!(cx.global::<CoordinatorTranscriptCache>().rebuild_count, 1);

            let second = cached_coordinator_summary(&snapshot, "thread-coord", cx);
            assert!(Arc::ptr_eq(&first.wave3_item_keys, &second.wave3_item_keys));
            assert_eq!(cx.global::<CoordinatorTranscriptCache>().rebuild_count, 1);

            snapshot.revision = 11;
            Arc::make_mut(&mut snapshot.transcript).insert(
                "ti-2".to_owned(),
                v1::TranscriptItem {
                    thread_id: "thread-coord".to_owned(),
                    wave_id: WAVE_03.to_owned(),
                    ordinal: 2,
                    ..Default::default()
                },
            );
            let third = cached_coordinator_summary(&snapshot, "thread-coord", cx);
            assert_eq!(third.total_count, 2);
            assert_eq!(cx.global::<CoordinatorTranscriptCache>().rebuild_count, 2);
        });
    }

    #[gpui::test]
    fn coordinator_speaker_attribution_respects_author_role_and_label(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::shadow::atlas::ENV_LOCAL;
        use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
        use gpui::AppContext as _;

        use crate::session::bootstrap_store;

        let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session =
            cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));

        session.read_with(cx, |s, _| {
            let coord_seg = v1::TextSegment {
                author_id: "unknown-id".to_owned(),
                text: "Assistant reply".to_owned(),
                continuation_ref: None,
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator as i32),
                author_label: Some("Coordinator".to_owned()),
            };
            assert!(matches!(
                agent_chat::resolve_text_author(s, None, None, &coord_seg),
                agent_chat::AuthorIdentity::Coordinator("Coordinator")
            ));

            let agent_seg = v1::TextSegment {
                author_id: AGENT_MAP_VIEW.to_owned(),
                text: "Patch ready".to_owned(),
                continuation_ref: None,
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                author_label: Some("Map view".to_owned()),
            };
            assert!(matches!(
                agent_chat::resolve_text_author(s, None, None, &agent_seg),
                agent_chat::AuthorIdentity::Agent {
                    title: "Map view",
                    ..
                }
            ));

            let sys_seg = v1::TextSegment {
                author_id: "system".to_owned(),
                text: "Route switched".to_owned(),
                continuation_ref: None,
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32),
                author_label: Some("System".to_owned()),
            };
            assert!(matches!(
                agent_chat::resolve_text_author(s, None, None, &sys_seg),
                agent_chat::AuthorIdentity::System("System")
            ));
        });
    }

    #[test]
    fn coordinator_lucide_icons_exist_in_assets() {
        let assets = crate::AkortAssets;
        for name in [
            "orbit",
            "chevron-right",
            "chevron-down",
            "arrow-left-right",
            "arrow-up",
            "arrow-down",
            "info",
            "x",
            "diamond-plus",
        ] {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing coordinator icon: {path}"
            );
        }
    }

    #[test]
    fn coordinator_timeline_orders_handoff_chronologically_after_earlier_update() {
        let t_0953 = 1_796_464_380_i64;
        let t_1042 = 1_796_467_320_i64;
        let t_1050 = 1_796_467_800_i64;

        let mut snapshot = StoreSnapshot::default();
        let mut update_0953 = v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                id: "ti-update-0953".to_owned(),
                ..Default::default()
            }),
            thread_id: "thread-coord".to_owned(),
            wave_id: WAVE_03.to_owned(),
            ordinal: 107,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id: AGENT_COORDINATOR.to_owned(),
                text: "Wave 03 · Live updates".to_owned(),
                ..Default::default()
            })),
            ..Default::default()
        };
        update_0953.occurred_at.get_or_insert_default().seconds = t_0953;
        Arc::make_mut(&mut snapshot.transcript).insert("ti-update-0953".to_owned(), update_0953);

        let mut route_event = v1::RouteEvent {
            r#ref: Some(v1::Ref {
                id: "route-map-view-2".to_owned(),
                ..Default::default()
            }),
            agent_id: AGENT_MAP_VIEW.to_owned(),
            pin_generation: 2,
            kind: Some(v1::RouteEventKind::Rollover as i32),
            from_route: Some(v1::RouteTarget {
                harness_key: "codex".to_owned(),
                model_key: "gpt-5".to_owned(),
                ..Default::default()
            }),
            to_route: Some(v1::RouteTarget {
                harness_key: "codex".to_owned(),
                model_key: "gpt-5".to_owned(),
                ..Default::default()
            }),
            from_account_key: "codex-studio".to_owned(),
            to_account_key: "codex-north".to_owned(),
            ..Default::default()
        };
        route_event.occurred_at.get_or_insert_default().seconds = t_1042;
        Arc::make_mut(&mut snapshot.route_events)
            .insert("route-map-view-2".to_owned(), route_event);

        let keys = vec!["ti-update-0953".to_owned()];
        let ordered = ordered_coordinator_timeline(&snapshot, AGENT_COORDINATOR, &keys, true);
        assert_eq!(ordered.len(), 2);
        assert!(matches!(
            &ordered[0],
            CoordinatorTimelineEntry::Transcript { key, .. } if key == "ti-update-0953"
        ));
        assert!(matches!(
            &ordered[1],
            CoordinatorTimelineEntry::FallbackHandoff { key, .. } if key == "route-map-view-2"
        ));

        let mut handoff_1042 = v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                id: "ti-handoff-1042".to_owned(),
                ..Default::default()
            }),
            thread_id: "thread-coord".to_owned(),
            wave_id: String::new(),
            ordinal: 108,
            body: Some(v1::transcript_item::Body::Handoff(
                v1::HandoffNotice::default(),
            )),
            ..Default::default()
        };
        handoff_1042.occurred_at.get_or_insert_default().seconds = t_1042;
        Arc::make_mut(&mut snapshot.transcript).insert("ti-handoff-1042".to_owned(), handoff_1042);

        let mut update_1050 = v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                id: "ti-update-1050".to_owned(),
                ..Default::default()
            }),
            thread_id: "thread-coord".to_owned(),
            wave_id: String::new(),
            ordinal: 109,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id: AGENT_COORDINATOR.to_owned(),
                text: "Follow-up after handoff".to_owned(),
                ..Default::default()
            })),
            ..Default::default()
        };
        update_1050.occurred_at.get_or_insert_default().seconds = t_1050;
        Arc::make_mut(&mut snapshot.transcript).insert("ti-update-1050".to_owned(), update_1050);
        let all_keys = vec![
            "ti-update-1050".to_owned(),
            "ti-handoff-1042".to_owned(),
            "ti-update-0953".to_owned(),
        ];
        let interleaved =
            ordered_coordinator_timeline(&snapshot, AGENT_COORDINATOR, &all_keys, true);
        let ordered_keys: Vec<&str> = interleaved
            .iter()
            .map(|e| match e {
                CoordinatorTimelineEntry::Transcript { key, .. }
                | CoordinatorTimelineEntry::FallbackHandoff { key, .. } => key.as_str(),
            })
            .collect();
        assert_eq!(
            ordered_keys,
            vec!["ti-update-0953", "ti-handoff-1042", "ti-update-1050"]
        );
    }
}
