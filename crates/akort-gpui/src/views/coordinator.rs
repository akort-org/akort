//! Coordinator 24/7 surface: 32px jump strip, cached bounded transcript, and multi-line composer.

mod batches;
mod composer;
mod jump_strip;
mod queue;
mod timeline;
mod workers;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use akort_client::StoreSnapshot;
use akort_client::shadow::atlas::{
    AGENT_COORDINATOR, AGENT_EVENTS, AGENT_LOCATION_STREAM, AGENT_MAP_VIEW, AGENT_ROUTE_REPLAY,
    WAVE_01, WAVE_02, WAVE_03,
};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EntityId, FocusHandle, Focusable as _,
    FontWeight, Global, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, div, px,
};

use crate::components;
use crate::layout::{LayoutMode, LayoutRects, Rect};
use crate::session::{
    AgentPresentation, AgentTarget, DesktopSession, PanelTab, resolve_agent_route_view,
};
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::agent_chat::message::{AuthorIdentity, GROUP_GAP, TURN_GAP, TurnScope};
use crate::views::agent_chat::{self, message, rows};
use crate::views::{local, placed};

pub(crate) use batches::batch_progress_label;
use batches::{render_batch_divider, render_folded_wave, render_needs_you_strip};
use composer::render_composer;
use jump_strip::render_jump_strip;
use queue::render_queue_section;
use timeline::{
    CoordinatorTimelineEntry, ordered_coordinator_timeline, render_latest_handoff_divider,
};
use workers::{render_spawn_card, timeline_spawn_agent_ids};

const EXPANDED_WAVE_LIMIT: usize = 8;
/// Inner side padding of the reading column.
const READING_PAD: f32 = 16.0;
/// Worker cards belong to the turn above them.
const CARDS_AFTER_TURN: f32 = 12.0;
const NEEDS_YOU_STRIP_H: f32 = 32.0;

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
    let (_, expected_body) = agent_chat::draft_quotes::split_draft(expected);
    for (draft_key, entity) in targets {
        if entity.read(cx).text() == expected_body {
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

    let jump = render_jump_strip(session, layout, root_agent, jump_filter, ui, cx);
    let reading = render_reading_area(
        session,
        layout,
        &thread_id,
        jump_filter,
        &expanded_waves,
        ui,
        cx,
    );
    let queue_strip = (!queue_entries.is_empty()).then(|| {
        render_queue_section(
            session,
            &composer_target,
            &queue_entries,
            queue_editor_open,
            ui,
            bump,
            cx,
        )
    });
    let composer = render_composer(session, layout, &composer_target, false, queue_strip, cx);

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

    let bottom_dock = div()
        .id("coordinator-composer-dock")
        .flex_none()
        .w_full()
        .pt(px(8.0))
        .pl(px(composer_left))
        .pr(px(composer_right))
        .pb(px(composer_bottom))
        .child(composer);

    let needs_you = (layout.mode == LayoutMode::Portrait)
        .then(|| render_needs_you_strip(session, bump, cx))
        .flatten()
        .map(|strip| {
            div()
                .flex_none()
                .w_full()
                .py(px(12.0))
                .pl(px(reading_left + READING_PAD))
                .pr(px(reading_right + READING_PAD))
                .child(strip)
        });
    let body = div()
        .flex()
        .flex_col()
        .size_full()
        .min_w_0()
        .overflow_hidden()
        .children(needs_you)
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
                .rounded(px(theme::radius::INPUT))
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
                    None,
                    cx,
                )),
        )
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
        .gap(px(TURN_GAP))
        .px(px(READING_PAD))
        .pt(px(16.0))
        .pb(px(20.0));

    if jump_filter != JumpFilter::Errors {
        let mut folded = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(GROUP_GAP));
        for (wave_id, title, status) in [
            (WAVE_01, "Batch 1 · Location events · 38 turns", "3/3 done"),
            (WAVE_02, "Batch 2 · Map prototype · 62 turns", "4/4 done"),
        ] {
            folded = folded.child(render_folded_wave(
                session,
                thread_id,
                wave_id,
                title,
                status,
                expanded_waves.contains(wave_id),
                ui,
                bump,
                cx,
            ));
        }
        col = col.child(folded);
    }

    let (w3_done, w3_req) = session
        .snapshot
        .waves
        .get(WAVE_03)
        .map_or((4, 6), |w| (w.finished_count, w.required_count));
    col = col.child(render_batch_divider(
        "Batch 3 · Live updates",
        batch_progress_label(w3_done, w3_req),
        bump,
    ));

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
            .child(message::render_plain_turn(
                &AuthorIdentity::Owner,
                "10:23",
                "Ship live courier tracking on iOS and Android without breaking offline replay. Keep the map responsive when pings spike.",

                None,
                bump,
            ))
            .child(message::render_plain_turn(
                &AuthorIdentity::Coordinator("Coordinator"),
                "10:24",
                "Splitting into Batch 3: Location stream, Map view, Client, Events, and Replay tests. I'll wait for all leads to report back and flag any API contract questions.",
                None,
                bump,
            ));

        if jump_filter != JumpFilter::Decisions {
            let cards: Vec<AnyElement> = summary
                .spawn_agent_ids
                .iter()
                .filter_map(|agent_id| render_spawn_card(session, agent_id, bump, cx))
                .collect();
            if !cards.is_empty() {
                col = col.child(message::inset(
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .min_w_0()
                        .mt(px(CARDS_AFTER_TURN - TURN_GAP))
                        .gap(px(GROUP_GAP))
                        .children(cards),
                ));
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
                                let evidence = div()
                                    .flex()
                                    .pt(px(6.0))
                                    .child(rows::evidence_chip("Replay evidence · 8 cases", bump));
                                Some(message::render_plain_turn(
                                    &AuthorIdentity::Coordinator("Coordinator"),
                                    if time.is_empty() { "10:47" } else { &time },
                                    &clean_body,
                                    Some(evidence.into_any_element()),
                                    bump,
                                ))
                            } else {
                                Some(message::render_text_turn(
                                    session,
                                    TurnScope {
                                        target: None,
                                        agent: None,
                                        thread_id,
                                        window_id: session.main_window_id,
                                    },
                                    seg,
                                    &item.citations,
                                    item_key,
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
                            Some(rows::render_tool_item(tool, &time, bump))
                        }
                        Some(v1::transcript_item::Body::Approval(notice)) => Some(
                            rows::render_approval_item(session, notice, &time, idx, bump, cx),
                        ),
                        Some(v1::transcript_item::Body::Marker(notice)) => {
                            Some(rows::render_marker_item(notice, bump))
                        }
                        Some(v1::transcript_item::Body::Evidence(ev)) => {
                            Some(rows::render_evidence_item(ev, &time, bump))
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
                                    .rounded(px(theme::radius::INPUT))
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

#[cfg(test)]
mod tests {
    use super::composer::coordinator_queue_is_primary_for;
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
                message::resolve_text_author(s, None, None, &coord_seg),
                AuthorIdentity::Coordinator("Coordinator")
            ));

            let agent_seg = v1::TextSegment {
                author_id: AGENT_MAP_VIEW.to_owned(),
                text: "Patch ready".to_owned(),
                continuation_ref: None,
                author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                author_label: Some("Map view".to_owned()),
            };
            assert!(matches!(
                message::resolve_text_author(s, None, None, &agent_seg),
                AuthorIdentity::Agent {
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
                message::resolve_text_author(s, None, None, &sys_seg),
                AuthorIdentity::System("System")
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
