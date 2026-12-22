//! Single-agent chat surface shared by inline Control Panel drill-in and detached agent pop-outs.

pub mod citations;
pub(crate) mod composer;
pub mod decode;
pub mod delivery;
pub mod design_card;
pub(crate) mod draft_quotes;
mod handoff;
pub(crate) mod header;
mod input;
mod link_open;
pub mod links;
pub mod media;
pub(crate) mod message;
pub(crate) mod older_notice;
pub(crate) mod outgoing_row;
pub mod overlays;
pub(crate) mod queue;
pub mod rich_text;
pub(crate) mod rows;
pub mod sanitize;
pub mod selectable_text;
mod verification;

pub(crate) use handoff::{render_handoff_divider, render_handoff_divider_concise};
pub(crate) use header::{StopButtonSpec, stop_spec_for_session};
pub use input::{
    IncomingAttachment, MAX_STAGED_ATTACHMENTS, ReadingAttachment, StagedComposerAttachment,
    clear_staged_attachments, focus_composer_for_thread, is_any_composer_focused,
    is_any_composer_selecting, prune_unmounted_composers, reading_attachments,
    remove_reading_attachment, remove_staged_attachment, stage_in_background, stage_pasted_image,
    staged_attachments,
};
pub(crate) use input::{
    clear_composer_inputs, render_staged_handoff_pill, restore_staged_attachments,
};
pub(crate) use outgoing_row::show_latest;

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use akort_client::{QueueEdit, QueueEntry, StoreSnapshot};
use chrono::DateTime;
use gpui::{
    AnyElement, App, ClickEvent, Context, FontWeight, Global, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Window, WindowId, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::session::{
    AgentAction, AgentPresentation, AgentTarget, DesktopSession, OperationalStopKind, PanelTab,
    operational_stop_kind, resolve_agent_route_view,
};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::{repaint, shortcuts};

use header::{agent_route_pill_in_snapshot, render_header};
use message::{GROUP_GAP, TURN_GAP, TurnScope};
use queue::{render_queue_strip, render_status_banner};

const CONTENT_MAX_W: f32 = 760.0;
const DEFAULT_VISIBLE_ITEMS: usize = 60;
const VISIBLE_ITEMS_STEP: usize = 60;

#[derive(Default)]
struct TranscriptWindowState {
    visible_limits: HashMap<String, usize>,
}

impl Global for TranscriptWindowState {}

#[derive(Default)]
pub(crate) struct ThreadScrollEntry {
    pub(crate) handle: ScrollHandle,
    /// Set by the jump pill until the next sync, because the offset only moves at layout.
    pub(crate) jump_to_end: bool,
    pub(crate) last_item_count: usize,
    pub(crate) unread_count: usize,
}

#[derive(Default)]
pub(crate) struct TranscriptScrollState {
    entries: HashMap<String, ThreadScrollEntry>,
}

impl Global for TranscriptScrollState {}

/// Distance from the end that still counts as the end; any more is a scroll away from it.
const TAIL_TOLERANCE: f32 = 1.0;

impl ThreadScrollEntry {
    fn is_at_end(&self) -> bool {
        let from_end = f32::from(self.handle.max_offset().y + self.handle.offset().y);
        self.jump_to_end || from_end <= TAIL_TOLERANCE
    }
}

/// Items added since the last sync while the reader is away from the end; the window must keep them all.
fn items_added_while_reading(key: &str, item_count: usize, cx: &App) -> usize {
    cx.try_global::<TranscriptScrollState>()
        .and_then(|state| state.entries.get(key))
        .filter(|entry| !entry.is_at_end())
        .map_or(0, |entry| item_count.saturating_sub(entry.last_item_count))
}

/// Pins the next layout to the end unless the reader scrolled away or `jump_to` names a child to show.
pub(crate) fn sync_transcript_scroll(
    key: &str,
    item_count: usize,
    jump_to: Option<usize>,
    cx: &mut App,
) -> (ScrollHandle, bool, usize) {
    let state = cx.default_global::<TranscriptScrollState>();
    let entry = state.entries.entry(key.to_owned()).or_default();
    let max_h = f32::from(entry.handle.max_offset().y);
    let at_end = entry.is_at_end();
    entry.jump_to_end = false;
    if let Some(child_ix) = jump_to {
        entry.handle.scroll_to_item(child_ix);
    }
    let pinned = at_end && jump_to.is_none();
    if pinned {
        entry.handle.scroll_to_bottom();
        entry.unread_count = 0;
    } else {
        entry.unread_count += item_count.saturating_sub(entry.last_item_count);
    }
    entry.last_item_count = item_count;
    (
        entry.handle.clone(),
        !pinned && max_h > 0.0,
        entry.unread_count,
    )
}

pub(crate) fn jump_transcript_to_bottom(key: &str, cx: &mut App) {
    let state = cx.default_global::<TranscriptScrollState>();
    let entry = state.entries.entry(key.to_owned()).or_default();
    entry.jump_to_end = true;
}

pub(crate) fn render_new_messages_pill(
    scroll_key: &str,
    unread_count: usize,
    bump: f32,
    on_jump: impl Fn(&mut App) + 'static,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let label = if unread_count > 0 {
        format!("{unread_count} new")
    } else {
        "New messages".to_owned()
    };
    div()
        .id(SharedString::from(format!("jump-bottom-{scroll_key}")))
        .debug_selector(|| "jump-to-latest-message".to_owned())
        .absolute()
        .bottom(px(12.0))
        .right(px(16.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .h(px(26.0))
        .px(px(10.0))
        .rounded_full()
        .bg(theme::MENU)
        .border_1()
        .border_color(theme::LIP)
        .shadow_md()
        .hover(|s| s.bg(theme::PALETTE).border_color(theme::HOVER_EDGE))
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK)
        .cursor_pointer()
        .child(components::icon("arrow-down", 12.0, theme::MUTED))
        .child(label)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            on_jump(cx);
            cx.notify();
        }))
        .into_any_element()
}

#[derive(Default)]
struct TranscriptCacheState {
    snapshot_revision: Option<u64>,
    snapshot_transcript: Option<Arc<akort_client::Transcripts>>,
    threads: HashMap<String, Arc<Vec<String>>>,
    #[cfg(test)]
    rebuild_count: usize,
}

impl Global for TranscriptCacheState {}

fn visible_limit_for(thread_id: &str, cx: &App) -> usize {
    cx.try_global::<TranscriptWindowState>()
        .and_then(|state| state.visible_limits.get(thread_id).copied())
        .unwrap_or(DEFAULT_VISIBLE_ITEMS)
}

#[cfg(target_os = "macos")]
pub(crate) const QUOTE_SHORTCUT_HINT: &str = "⌘⇧Q";
#[cfg(not(target_os = "macos"))]
pub(crate) const QUOTE_SHORTCUT_HINT: &str = "Ctrl+⇧+Q";

pub fn quote_active_assistant_selection(window: &mut Window, cx: &mut App) -> bool {
    let Some(active) = cx
        .try_global::<selectable_text::AssistantSelectionState>()
        .and_then(|s| s.active.clone())
    else {
        return false;
    };
    let Some(citation) = selectable_text::build_citation_from_selection(&active, String::new())
    else {
        return false;
    };
    let thread_id = active.thread_id.clone();
    if cx
        .default_global::<citations::ComposerCitationsState>()
        .attach_citation(&thread_id, citation)
        .is_none()
    {
        return false;
    }
    selectable_text::clear_selection(cx);
    if !input::focus_composer_for_thread(&thread_id, window, cx) {
        crate::views::coordinator::coordinator_composer_focus_handle(cx).focus(window, cx);
    }
    // The composer that takes the quote can be on the other surface.
    repaint::panel(window, cx);
    repaint::chat(window, cx);
    true
}

fn ensure_visible_limit_at_least(thread_id: &str, min_visible: usize, cx: &mut App) {
    let state = cx.default_global::<TranscriptWindowState>();
    let entry = state
        .visible_limits
        .entry(thread_id.to_owned())
        .or_insert(DEFAULT_VISIBLE_ITEMS);
    if *entry < min_visible {
        *entry = min_visible;
    }
}

fn expand_visible_limit(thread_id: &str, cx: &mut App) -> usize {
    let state = cx.default_global::<TranscriptWindowState>();
    let entry = state
        .visible_limits
        .entry(thread_id.to_owned())
        .or_insert(DEFAULT_VISIBLE_ITEMS);
    *entry = entry.saturating_add(VISIBLE_ITEMS_STEP);
    *entry
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TranscriptWindow<'a, T> {
    visible: &'a [T],
    hidden_count: usize,
    start_index: usize,
}

fn slice_transcript_tail<T>(items: &[T], visible_limit: usize) -> TranscriptWindow<'_, T> {
    let limit = visible_limit.max(1);
    let hidden_count = items.len().saturating_sub(limit);
    TranscriptWindow {
        visible: &items[hidden_count..],
        hidden_count,
        start_index: hidden_count,
    }
}

fn earlier_items_label(hidden_count: usize) -> String {
    if hidden_count == 1 {
        "Show 1 earlier item".to_owned()
    } else {
        format!("Show {hidden_count} earlier items")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentChatView {
    pub target: AgentTarget,
    pub presentation: AgentPresentation,
}

impl AgentChatView {
    pub fn new(target: AgentTarget, presentation: AgentPresentation) -> Self {
        Self {
            target,
            presentation,
        }
    }
}

fn cmp_transcript_items(a: &v1::TranscriptItem, b: &v1::TranscriptItem) -> Ordering {
    let ts_of = |item: &v1::TranscriptItem| {
        item.occurred_at
            .as_ref()
            .map_or((0i64, 0i32), |t| (t.seconds, t.nanos))
    };
    let a_id = a.r#ref.as_ref().map_or("", |r| r.id.as_str());
    let b_id = b.r#ref.as_ref().map_or("", |r| r.id.as_str());
    a.ordinal
        .cmp(&b.ordinal)
        .then_with(|| ts_of(a).cmp(&ts_of(b)))
        .then_with(|| a_id.cmp(b_id))
}

fn ordered_thread_transcript_keys(snapshot: &StoreSnapshot, thread_id: &str) -> Vec<String> {
    #[cfg(test)]
    crate::views::scale_counters::visited(
        crate::views::scale_counters::Surface::AgentChat,
        snapshot.transcript.len(),
    );
    let mut entries: Vec<(&String, &v1::TranscriptItem)> = snapshot
        .transcript
        .iter()
        .filter(|(_, item)| item.thread_id == thread_id)
        .collect();
    entries.sort_by(|(_, a), (_, b)| cmp_transcript_items(a, b));
    entries.into_iter().map(|(key, _)| key.clone()).collect()
}

fn cached_thread_transcript_keys(
    snapshot: &StoreSnapshot,
    thread_id: &str,
    cx: &mut App,
) -> Arc<Vec<String>> {
    if let Some(state) = cx.try_global::<TranscriptCacheState>()
        && state
            .snapshot_transcript
            .as_ref()
            .is_some_and(|cached| Arc::ptr_eq(cached, &snapshot.transcript))
        && let Some(cached) = state.threads.get(thread_id)
    {
        return Arc::clone(cached);
    }
    let keys = Arc::new(ordered_thread_transcript_keys(snapshot, thread_id));
    let state = cx.default_global::<TranscriptCacheState>();
    let same_snapshot = state
        .snapshot_transcript
        .as_ref()
        .is_some_and(|cached| Arc::ptr_eq(cached, &snapshot.transcript));
    if !same_snapshot {
        state.snapshot_revision = Some(snapshot.revision);
        state.snapshot_transcript = Some(Arc::clone(&snapshot.transcript));
        state.threads.clear();
    }
    state
        .threads
        .insert(thread_id.to_owned(), Arc::clone(&keys));
    #[cfg(test)]
    {
        state.rebuild_count += 1;
    }
    keys
}

#[cfg(test)]
fn ordered_thread_transcript<'a>(
    snapshot: &'a StoreSnapshot,
    thread_id: &str,
) -> Vec<&'a v1::TranscriptItem> {
    let mut items: Vec<&v1::TranscriptItem> = snapshot
        .transcript
        .values()
        .filter(|item| item.thread_id == thread_id)
        .collect();
    items.sort_by(|a, b| cmp_transcript_items(a, b));
    items
}

pub fn render_agent_chat(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let window_id = match presentation {
        AgentPresentation::Inline => session.main_window_id,
        AgentPresentation::Detached => None,
    };
    render_agent_chat_for_window(session, target, presentation, window_id, layout, cx)
}

pub fn render_agent_chat_for_window(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let compact = layout.panel.h < 500.0;
    if presentation == AgentPresentation::Detached {
        media::begin_media_frame(cx);
        rich_text::begin_rich_text_frame(cx);
    }
    let agent = session.agent(&target.agent_id);
    let title = agent
        .map_or(target.agent_id.as_str(), |a| a.title.as_str())
        .to_owned();
    let role_key = agent.map_or("worker", |a| a.role_key.as_str());
    let state = agent
        .and_then(DesktopSession::agent_state)
        .unwrap_or(AgentState::Waiting);
    let reconnecting = agent.and_then(|a| {
        theme::reconnecting_overlay(state, a.overlay.as_ref())
            .map(|_| a.overlay.as_ref().map(|o| o.attempt))
    });
    let route_pill = agent_route_pill_in_snapshot(
        &session.snapshot,
        agent,
        &target.agent_id,
        &target.mission_id,
    );
    let stop = stop_spec_for_session(session, &target.agent_id);

    let header = render_header(
        target,
        presentation,
        role_key,
        &title,
        state,
        reconnecting,
        route_pill.filter(|_| layout.panel.w >= input::ROOMY_PANEL_W),
        stop,
        compact,
        bump,
        cx,
    );

    let item_keys = cached_thread_transcript_keys(&session.snapshot, &target.thread_id, cx);
    let transcript = render_transcript(
        session, target, agent, &item_keys, compact, bump, window_id, cx,
    );

    let queue_entries = session.snapshot.queue_view(&target.thread_id);
    let pad_x = if compact { 12.0 } else { 18.0 };
    let mut footer_stack = div()
        .flex_none()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .px(px(pad_x))
        .pt(px(if compact { 4.0 } else { 8.0 }))
        .pb(px(if compact { 8.0 } else { 14.0 }));

    let mut footer_inner = div()
        .w_full()
        .max_w(px(CONTENT_MAX_W))
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(if compact { 6.0 } else { 8.0 }));

    if let Some(banner) = render_status_banner(session, bump, cx) {
        footer_inner = footer_inner.child(banner);
    }

    let queue_strip = (!queue_entries.is_empty())
        .then(|| render_queue_strip(target, &queue_entries, compact, bump, cx));
    footer_inner = footer_inner.child(input::render_composer(
        session,
        target,
        presentation,
        window_id,
        &title,
        layout,
        queue_strip,
        cx,
    ));

    footer_stack = footer_stack.child(footer_inner);

    let overlay = if presentation == AgentPresentation::Detached {
        overlays::render_active_media_overlay_for_window(window_id, bump, cx)
    } else {
        None
    };

    div()
        .relative()
        .flex()
        .flex_col()
        .size_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .on_key_down(|event: &KeyDownEvent, window, cx| {
            let ks = &event.keystroke;
            let primary = ks.modifiers.control || ks.modifiers.platform;
            if !primary || ks.modifiers.alt {
                return;
            }
            if ks.modifiers.shift && ks.key.eq_ignore_ascii_case("q") {
                if quote_active_assistant_selection(window, cx) {
                    cx.stop_propagation();
                }
            } else if !ks.modifiers.shift
                && ks.key.eq_ignore_ascii_case("c")
                && !input::is_any_composer_selecting(window, cx)
                && selectable_text::copy_active_selection(cx)
            {
                cx.stop_propagation();
            }
        })
        .child(header)
        .child(transcript)
        .child(footer_stack)
        .children(overlay)
        .into_any_element()
}

/// Consecutive tools or workers sit together; everything else gets the full turn gap.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowGroup {
    Tool,
    Worker,
    Turn,
}

impl RowGroup {
    fn of(item: &v1::TranscriptItem) -> Self {
        match item.body {
            Some(v1::transcript_item::Body::Tool(_)) => Self::Tool,
            Some(v1::transcript_item::Body::Spawn(_)) => Self::Worker,
            _ => Self::Turn,
        }
    }

    /// Padding added on top of the list's own `GROUP_GAP`.
    fn gap_after(self, previous: Option<Self>, turn_gap: f32) -> f32 {
        match previous {
            None => 0.0,
            Some(prev) if prev == self && self != Self::Turn => 0.0,
            Some(Self::Turn) if self != Self::Turn => 4.0,
            Some(_) => turn_gap - GROUP_GAP,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_transcript(
    session: &DesktopSession,
    target: &AgentTarget,
    agent: Option<&v1::Agent>,
    item_keys: &[String],
    compact: bool,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let pad_x = if compact { 12.0 } else { 18.0 };
    let pad_y = if compact { 8.0 } else { 20.0 };
    let turn_gap = if compact { 14.0 } else { TURN_GAP };

    let scroll_key = format!("agent-chat:{}", target.thread_id);
    let added = items_added_while_reading(&scroll_key, item_keys.len(), cx);
    if added > 0 {
        let visible = visible_limit_for(&target.thread_id, cx) + added;
        ensure_visible_limit_at_least(&target.thread_id, visible, cx);
    }

    let pending_jump = if cx.has_global::<citations::TranscriptCitationUiState>() {
        cx.global_mut::<citations::TranscriptCitationUiState>()
            .take_pending_jump(&target.thread_id)
    } else {
        None
    };
    if let Some(ref source_item_id) = pending_jump {
        let target_idx = item_keys.iter().position(|key| {
            key == source_item_id
                || session
                    .snapshot
                    .transcript
                    .get(key)
                    .and_then(|item| item.r#ref.as_ref())
                    .is_some_and(|r| r.id == *source_item_id)
        });
        if let Some(target_idx) = target_idx {
            let current_window =
                slice_transcript_tail(item_keys, visible_limit_for(&target.thread_id, cx));
            if target_idx < current_window.start_index {
                let needed = item_keys.len().saturating_sub(target_idx);
                ensure_visible_limit_at_least(&target.thread_id, needed, cx);
            }
        }
    }

    let mut rows: Vec<AnyElement> = Vec::new();
    let mut target_child_ix: Option<usize> = None;
    let mut resolved_highlight_id: Option<String> = None;

    let outgoing = outgoing_row::render_outgoing_rows(
        session,
        TurnScope {
            target: Some(target),
            agent,
            thread_id: &target.thread_id,
            window_id,
        },
        bump,
        cx,
    );
    if item_keys.is_empty() && outgoing.is_empty() {
        rows.push(
            div()
                .flex_none()
                .w_full()
                .min_w_0()
                .flex()
                .justify_center()
                .px(px(pad_x))
                .child(components::empty_state(
                    "messages-square",
                    "No messages yet",
                    "Send a message below to start this conversation.",
                ))
                .into_any_element(),
        );
    } else {
        let visible_limit = visible_limit_for(&target.thread_id, cx);
        let window = slice_transcript_tail(item_keys, visible_limit);
        if window.hidden_count > 0 {
            let expand_thread_id = target.thread_id.clone();
            rows.push(
                div()
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .justify_center()
                    .px(px(pad_x))
                    .child(
                        div()
                            .w_full()
                            .max_w(px(CONTENT_MAX_W))
                            .flex()
                            .justify_center()
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "agent-chat-show-earlier-{}",
                                        target.thread_id
                                    )))
                                    .flex_none()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .whitespace_nowrap()
                                    .gap(px(5.0))
                                    .h(px(26.0))
                                    .px(px(10.0))
                                    .rounded_full()
                                    .bg(theme::PANEL)
                                    .border_1()
                                    .border_color(theme::CARD_EDGE)
                                    .hover(|s| {
                                        s.bg(theme::RAISED)
                                            .border_color(theme::HOVER_EDGE)
                                            .text_color(theme::INK)
                                    })
                                    .font_family(theme::FONT_SANS)
                                    .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme::BODY)
                                    .cursor_pointer()
                                    .child(components::icon("arrow-up", 12.5, theme::MUTED))
                                    .child(earlier_items_label(window.hidden_count))
                                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                                        expand_visible_limit(&expand_thread_id, cx);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .into_any_element(),
            );
        }
        if older_notice::has_unloaded_history(
            &session.snapshot,
            &target.thread_id,
            window.hidden_count,
        ) {
            rows.push(older_notice::render_older_notice(bump));
        }
        let mut previous: Option<RowGroup> = None;
        for (offset, key) in window.visible.iter().enumerate() {
            let Some(item) = session.snapshot.transcript.get(key) else {
                continue;
            };
            #[cfg(test)]
            crate::views::scale_counters::built(crate::views::scale_counters::Surface::AgentChat);
            let idx = window.start_index + offset;
            let item_id = item
                .r#ref
                .as_ref()
                .map(|r| r.id.as_str())
                .filter(|s| !s.is_empty())
                .map_or_else(|| format!("{}-{idx}", target.thread_id), str::to_owned);
            let Some(el) =
                render_transcript_item(session, target, agent, item, idx, bump, window_id, cx)
            else {
                continue;
            };
            let is_jump_target = pending_jump
                .as_deref()
                .is_some_and(|src| src == item_id || src == key);
            if is_jump_target {
                target_child_ix = Some(rows.len());
                resolved_highlight_id = Some(item_id.clone());
            }
            let highlighted = is_jump_target
                || cx
                    .try_global::<citations::TranscriptCitationUiState>()
                    .is_some_and(|s| s.is_highlighted(&target.thread_id, &item_id));
            let group = RowGroup::of(item);
            let extra_gap = group.gap_after(previous, turn_gap);
            previous = Some(group);
            let mut inner = div().w_full().max_w(px(CONTENT_MAX_W)).min_w_0();
            if highlighted {
                inner = inner
                    .rounded(px(theme::radius::INPUT))
                    .bg(theme::ACCENT.alpha(0.10))
                    .border_1()
                    .border_color(theme::ACCENT)
                    .p(px(6.0));
            }
            rows.push(
                div()
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .justify_center()
                    .px(px(pad_x))
                    .pt(px(extra_gap))
                    .debug_selector(|| format!("agent-chat-row-{item_id}"))
                    .child(inner.child(el))
                    .into_any_element(),
            );
        }
        let outgoing_gap = RowGroup::Turn.gap_after(previous, turn_gap);
        rows.extend(outgoing.into_iter().map(|row| {
            div()
                .flex_none()
                .w_full()
                .min_w_0()
                .flex()
                .justify_center()
                .px(px(pad_x))
                .pt(px(outgoing_gap))
                .child(div().w_full().max_w(px(CONTENT_MAX_W)).min_w_0().child(row))
                .into_any_element()
        }));
        if let Some(card) =
            verification::render_verification_card(session, &target.agent_id, bump, cx)
        {
            rows.push(
                div()
                    .flex_none()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .justify_center()
                    .px(px(pad_x))
                    .pt(px(GROUP_GAP))
                    .child(
                        div()
                            .w_full()
                            .max_w(px(CONTENT_MAX_W))
                            .min_w_0()
                            .child(card),
                    )
                    .into_any_element(),
            );
        }
    }

    let (scroll_handle, show_jump_pill, unread_count) =
        sync_transcript_scroll(&scroll_key, item_keys.len(), target_child_ix, cx);
    if let Some(item_id) = resolved_highlight_id {
        cx.default_global::<citations::TranscriptCitationUiState>()
            .mark_highlighted(&target.thread_id, &item_id);
        citations::schedule_highlight_expiry_refresh(cx);
    }

    let scroll_view = div()
        .id("agent-chat-transcript")
        .size_full()
        .min_h_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(GROUP_GAP))
        .py(px(pad_y))
        .overflow_hidden()
        .overflow_y_scroll()
        .track_scroll(&scroll_handle)
        .bg(theme::BG)
        .children(rows);

    let mut wrapper = div()
        .relative()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .w_full()
        .overflow_hidden()
        .child(scroll_view);

    if show_jump_pill {
        let jump_key = scroll_key.clone();
        wrapper = wrapper.child(render_new_messages_pill(
            &scroll_key,
            unread_count,
            bump,
            move |cx| jump_transcript_to_bottom(&jump_key, cx),
            cx,
        ));
    }

    wrapper.into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn attach_transcript_attachments(
    session: &DesktopSession,
    target: &AgentTarget,
    item: &v1::TranscriptItem,
    item_key: &str,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
    body: Option<AnyElement>,
) -> Option<AnyElement> {
    let attachments = media::render_item_attachments_for_window(
        session, target, item, item_key, bump, window_id, cx,
    );
    match (body, attachments) {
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
        (None, attachments) => attachments,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_transcript_item(
    session: &DesktopSession,
    target: &AgentTarget,
    agent: Option<&v1::Agent>,
    item: &v1::TranscriptItem,
    idx: usize,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let time = format_timestamp(item.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)));
    let item_key = item
        .r#ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("{}-{idx}", target.thread_id), str::to_owned);
    let body = match item.body.as_ref() {
        Some(v1::transcript_item::Body::Text(seg)) => Some(message::render_text_turn(
            session,
            TurnScope {
                target: Some(target),
                agent,
                thread_id: &target.thread_id,
                window_id,
            },
            seg,
            &item.citations,
            &item_key,
            &time,
            bump,
            cx,
        )),
        Some(v1::transcript_item::Body::Tool(tool)) => {
            Some(rows::render_tool_item(tool, &time, bump))
        }
        Some(v1::transcript_item::Body::Spawn(notice)) => {
            Some(rows::render_spawn_item(session, notice, idx, bump, cx))
        }
        Some(v1::transcript_item::Body::Approval(notice)) => Some(rows::render_approval_item(
            session, notice, &time, idx, bump, cx,
        )),
        Some(v1::transcript_item::Body::Marker(notice)) => {
            Some(rows::render_marker_item(notice, bump))
        }
        Some(v1::transcript_item::Body::Evidence(evidence_ref)) => {
            Some(rows::render_evidence_item(evidence_ref, &time, bump))
        }
        Some(v1::transcript_item::Body::Handoff(notice)) => Some(render_handoff_divider(
            session,
            &target.agent_id,
            &item_key,
            notice,
            &time,
            bump,
            cx,
        )),
        None => None,
    };
    attach_transcript_attachments(session, target, item, &item_key, bump, window_id, cx, body)
}

pub(crate) fn format_timestamp(ts: Option<(i64, i32)>) -> String {
    let Some((seconds, nanos)) = ts else {
        return String::new();
    };
    let nanos = nanos.clamp(0, 999_999_999) as u32;
    DateTime::from_timestamp(seconds, nanos)
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use gpui::AssetSource;
    use std::collections::BTreeMap;

    use super::handoff::*;
    use super::header::*;
    use super::*;
    use crate::views::agent_chat::input::{focus_handle_for_test, tracked_composer_count_for_test};

    fn make_item(
        id: &str,
        thread_id: &str,
        ordinal: u64,
        body: v1::transcript_item::Body,
    ) -> v1::TranscriptItem {
        v1::TranscriptItem {
            r#ref: Some(v1::Ref {
                kind: "transcript_item".to_owned(),
                id: id.to_owned(),
                revision: 1,
                environment_id: "env-local".to_owned(),
            }),
            thread_id: thread_id.to_owned(),
            turn_id: format!("turn-{ordinal:02}"),
            wave_id: "wave-03".to_owned(),
            ordinal,
            occurred_at: None,
            body: Some(body),
            attachments: Vec::new(),
            citations: Vec::new(),
        }
    }

    fn make_agent(id: &str, role_key: &str, child_count: u64) -> v1::Agent {
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: "agent".to_owned(),
                id: id.to_owned(),
                revision: 1,
                environment_id: "env-local".to_owned(),
            }),
            parent_id: None,
            thread_id: format!("thread-{id}"),
            title: id.to_owned(),
            role_key: role_key.to_owned(),
            state: Some(v1::AgentState::Running as i32),
            overlay: None,
            pin_ref: None,
            stage_ref: None,
            child_count,
            wave_id: None,
            execution_environment_id: "env-local".to_owned(),
        }
    }

    #[test]
    fn transcript_items_order_ascending_by_ordinal_for_target_thread_and_handle_empty() {
        let mut map = BTreeMap::new();
        map.insert(
            "ti-z-late".to_owned(),
            make_item(
                "ti-z-late",
                "thread-map-view",
                3,
                v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "agent-map-view".to_owned(),
                    text: "Third message".to_owned(),
                    continuation_ref: None,
                    ..Default::default()
                }),
            ),
        );
        map.insert(
            "ti-a-first".to_owned(),
            make_item(
                "ti-a-first",
                "thread-map-view",
                1,
                v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "agent-coordinator".to_owned(),
                    text: "First prompt".to_owned(),
                    continuation_ref: None,
                    ..Default::default()
                }),
            ),
        );
        map.insert(
            "ti-m-tool".to_owned(),
            make_item(
                "ti-m-tool",
                "thread-map-view",
                2,
                v1::transcript_item::Body::Tool(v1::ToolSummary {
                    tool_key: "edit_file".to_owned(),
                    summary: "Patched src/map/renderer.rs".to_owned(),
                    outcome: Some(v1::ToolOutcome::Succeeded as i32),
                    detail_ref: None,
                }),
            ),
        );
        map.insert(
            "ti-other-thread".to_owned(),
            make_item(
                "ti-other-thread",
                "thread-events",
                1,
                v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "agent-events".to_owned(),
                    text: "Unrelated thread".to_owned(),
                    continuation_ref: None,
                    ..Default::default()
                }),
            ),
        );

        let snapshot = StoreSnapshot {
            transcript: Arc::new(map.into()),
            ..StoreSnapshot::default()
        };

        let ordered = ordered_thread_transcript(&snapshot, "thread-map-view");
        let ordinals: Vec<u64> = ordered.iter().map(|i| i.ordinal).collect();
        assert_eq!(ordinals, vec![1, 2, 3]);
        assert!(matches!(
            ordered[0].body,
            Some(v1::transcript_item::Body::Text(_))
        ));
        assert!(matches!(
            ordered[1].body,
            Some(v1::transcript_item::Body::Tool(_))
        ));
        assert!(matches!(
            ordered[2].body,
            Some(v1::transcript_item::Body::Text(_))
        ));

        let empty = ordered_thread_transcript(&snapshot, "thread-empty");
        assert!(empty.is_empty());
    }

    #[test]
    fn role_aware_stop_spec_matches_worker_lead_and_watcher_states() {
        let mut active_watcher = make_agent("agent-pr-watch", "watcher", 0);
        active_watcher.state = Some(v1::AgentState::Running as i32);

        let mut paused_watcher_queued = make_agent("agent-pr-watch-q", "watcher", 0);
        paused_watcher_queued.state = Some(v1::AgentState::Queued as i32);

        let mut paused_watcher_stopped = make_agent("agent-pr-watch-s", "watcher", 0);
        paused_watcher_stopped.state = Some(v1::AgentState::Stopped as i32);

        let lead = make_agent("agent-map-view", "lead", 3);
        let coordinator = make_agent("agent-coordinator", "coordinator", 5);
        let worker_with_children = make_agent("agent-builder", "implementer", 2);
        let leaf_worker = make_agent("agent-android-tests", "tester", 0);

        let w = stop_spec(Some(&active_watcher));
        assert_eq!(
            (w.icon, w.label, w.action, w.is_resume()),
            ("pause", "Pause", AgentAction::StopAgentOrSubtree, false)
        );

        let wq = stop_spec(Some(&paused_watcher_queued));
        assert_eq!(
            (wq.icon, wq.label, wq.action, wq.is_resume()),
            ("play", "Resume", AgentAction::StopAgentOrSubtree, true)
        );

        let ws = stop_spec(Some(&paused_watcher_stopped));
        assert_eq!(
            (ws.icon, ws.label, ws.action, ws.is_resume()),
            ("play", "Resume", AgentAction::StopAgentOrSubtree, true)
        );

        let l = stop_spec(Some(&lead));
        assert_eq!(
            (l.icon, l.label, l.action),
            ("square", "Stop subtree", AgentAction::StopAgentOrSubtree)
        );

        let c = stop_spec(Some(&coordinator));
        assert_eq!(
            (c.icon, c.label, c.action),
            ("square", "Stop subtree", AgentAction::StopAgentOrSubtree)
        );

        let p = stop_spec(Some(&worker_with_children));
        assert_eq!(
            (p.icon, p.label, p.action),
            ("square", "Stop subtree", AgentAction::StopAgentOrSubtree)
        );

        let leaf = stop_spec(Some(&leaf_worker));
        assert_eq!(
            (leaf.icon, leaf.label, leaf.action),
            ("square", "Stop", AgentAction::StopAgentOrSubtree)
        );

        let missing = stop_spec(None);
        assert_eq!(
            (missing.icon, missing.label, missing.action),
            ("square", "Stop", AgentAction::StopAgentOrSubtree)
        );
    }

    #[gpui::test]
    fn stop_spec_for_session_reflects_watcher_override_for_header_and_composer(
        cx: &mut gpui::TestAppContext,
    ) {
        use akort_client::shadow::atlas::{AGENT_PR_WATCH, ENV_LOCAL};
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

        session.update(cx, |s, _| {
            let raw = stop_spec(s.agent(AGENT_PR_WATCH));
            assert_eq!(
                (raw.icon, raw.label, raw.is_resume()),
                ("pause", "Pause", false)
            );

            let initial = stop_spec_for_session(s, AGENT_PR_WATCH);
            assert_eq!(
                (initial.icon, initial.label, initial.is_resume()),
                ("pause", "Pause", false)
            );
            assert_eq!(input::composer_stop_spec(s, AGENT_PR_WATCH), initial);

            s.watcher_enabled_overrides
                .insert(AGENT_PR_WATCH.to_owned(), false);
            assert_eq!(stop_spec(s.agent(AGENT_PR_WATCH)), raw);
            let paused = stop_spec_for_session(s, AGENT_PR_WATCH);
            assert_eq!(
                (paused.icon, paused.label, paused.is_resume()),
                ("play", "Resume", true)
            );
            assert_eq!(input::composer_stop_spec(s, AGENT_PR_WATCH), paused);

            s.watcher_enabled_overrides
                .insert(AGENT_PR_WATCH.to_owned(), true);
            let resumed = stop_spec_for_session(s, AGENT_PR_WATCH);
            assert_eq!(
                (resumed.icon, resumed.label, resumed.is_resume()),
                ("pause", "Pause", false)
            );
            assert_eq!(input::composer_stop_spec(s, AGENT_PR_WATCH), resumed);
        });
    }

    #[gpui::test]
    fn transcript_cache_hits_on_unchanged_transcript_and_invalidates_on_addition(
        cx: &mut gpui::TestAppContext,
    ) {
        let mut map = BTreeMap::new();
        map.insert(
            "ti-2".to_owned(),
            make_item(
                "ti-2",
                "thread-a",
                2,
                v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "agent-a".to_owned(),
                    text: "Second".to_owned(),
                    continuation_ref: None,
                    ..Default::default()
                }),
            ),
        );
        map.insert(
            "ti-1".to_owned(),
            make_item(
                "ti-1",
                "thread-a",
                1,
                v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "owner".to_owned(),
                    text: "First".to_owned(),
                    continuation_ref: None,
                    ..Default::default()
                }),
            ),
        );
        let mut snapshot = StoreSnapshot {
            revision: 1,
            transcript: Arc::new(map.into()),
            ..StoreSnapshot::default()
        };

        cx.update(|cx| {
            let first = cached_thread_transcript_keys(&snapshot, "thread-a", cx);
            assert_eq!(first.as_slice(), ["ti-1", "ti-2"]);
            assert_eq!(cx.global::<TranscriptCacheState>().rebuild_count, 1);

            let mut after_keystroke = snapshot.clone();
            after_keystroke.revision += 1;
            Arc::make_mut(&mut after_keystroke.drafts)
                .insert("thread-a".to_owned(), "typing".to_owned());
            let second = cached_thread_transcript_keys(&after_keystroke, "thread-a", cx);
            assert!(Arc::ptr_eq(&first, &second));
            assert_eq!(cx.global::<TranscriptCacheState>().rebuild_count, 1);

            Arc::make_mut(&mut snapshot.transcript).insert(
                "ti-3".to_owned(),
                make_item(
                    "ti-3",
                    "thread-a",
                    3,
                    v1::transcript_item::Body::Text(v1::TextSegment {
                        author_id: "agent-a".to_owned(),
                        text: "Third".to_owned(),
                        continuation_ref: None,
                        ..Default::default()
                    }),
                ),
            );
            let third = cached_thread_transcript_keys(&snapshot, "thread-a", cx);
            assert_eq!(third.as_slice(), ["ti-1", "ti-2", "ti-3"]);
            assert!(!Arc::ptr_eq(&first, &third));
            assert_eq!(cx.global::<TranscriptCacheState>().rebuild_count, 2);
        });
    }

    #[test]
    fn detached_header_omits_duplicate_return_and_inline_nav_buttons() {
        let inline = header_nav_visibility(AgentPresentation::Inline);
        assert!(inline.show_back_to_tree);
        assert!(inline.show_pop_out);
        assert!(!inline.show_return_to_main);

        let detached = header_nav_visibility(AgentPresentation::Detached);
        assert!(!detached.show_back_to_tree);
        assert!(!detached.show_pop_out);
        assert!(!detached.show_return_to_main);
    }

    #[test]
    fn handoff_divider_formats_headline_carried_stats_and_cache_impact() {
        let mut models = BTreeMap::new();
        models.insert(
            "codex/gpt-5".to_owned(),
            v1::Model {
                harness_key: "codex".to_owned(),
                model_key: "gpt-5".to_owned(),
                label: "Codex · GPT-5".to_owned(),
                ..Default::default()
            },
        );
        let mut accounts = BTreeMap::new();
        accounts.insert(
            "codex-studio".to_owned(),
            v1::Account {
                harness_key: "codex".to_owned(),
                label: "Studio".to_owned(),
                ..Default::default()
            },
        );
        accounts.insert(
            "codex-north".to_owned(),
            v1::Account {
                harness_key: "codex".to_owned(),
                label: "North".to_owned(),
                ..Default::default()
            },
        );
        let snapshot = StoreSnapshot {
            models: Arc::new(models),
            accounts: Arc::new(accounts),
            ..StoreSnapshot::default()
        };
        let notice = v1::HandoffNotice {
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
            reason: Some(v1::HandoffReason::Quota as i32),
            summary_stats: Some(v1::HandoffSummaryStats {
                turns_compacted: 12,
                tokens_before: 18_400,
                tokens_after: 6_100,
                files_touched: 3,
            }),
            cache_impact: Some(v1::CacheImpact::Cold as i32),
            from_account_key: "codex-studio".to_owned(),
            to_account_key: "codex-north".to_owned(),
            context_policy: Some(v1::ContextPolicy::Compact as i32),
            pin_generation: 2,
            artifact_ref: None,
        };

        assert_eq!(
            format_handoff_headline(&snapshot, &notice, "10:42"),
            "Context handoff · Codex · GPT-5 (Studio) → Codex · GPT-5 (North) · Auto · quota · 10:42"
        );
        assert_eq!(
            format_handoff_concise_headline(&snapshot, &notice),
            "Context handoff · Studio → North"
        );
        assert_eq!(
            format_handoff_route_detail(&snapshot, &notice, "10:42"),
            "Codex · GPT-5 (Studio) → Codex · GPT-5 (North) · Auto · quota · 10:42"
        );
        assert_eq!(
            format_handoff_carried_line(&notice),
            "Smart summary · 12 turns compacted · 18.4k tok → 6.1k tok"
        );
        assert_eq!(
            handoff_cache_impact_label(notice.cache_impact),
            "Prompt cache rebuilt on new provider"
        );
        assert_eq!(
            handoff_cache_impact_label(Some(v1::CacheImpact::Warm as i32)),
            "Warm cache preserved"
        );
        assert_eq!(
            handoff_cache_impact_label(Some(v1::CacheImpact::Partial as i32)),
            "Partial cache rebuild"
        );

        let keep_with_stale_compacted = v1::HandoffNotice {
            context_policy: Some(v1::ContextPolicy::Keep as i32),
            summary_stats: Some(v1::HandoffSummaryStats {
                turns_compacted: 2,
                tokens_before: 1_840,
                tokens_after: 1_840,
                files_touched: 1,
            }),
            ..notice.clone()
        };
        assert_eq!(
            format_handoff_carried_line(&keep_with_stale_compacted),
            "Full context · 1.8k tok retained"
        );

        let keep_zero = v1::HandoffNotice {
            context_policy: Some(v1::ContextPolicy::Keep as i32),
            summary_stats: Some(v1::HandoffSummaryStats::default()),
            ..notice.clone()
        };
        assert_eq!(
            format_handoff_carried_line(&keep_zero),
            "Full context requested"
        );
        let keep_none = v1::HandoffNotice {
            context_policy: Some(v1::ContextPolicy::Keep as i32),
            summary_stats: None,
            ..notice.clone()
        };
        assert_eq!(
            format_handoff_carried_line(&keep_none),
            "Full context requested"
        );

        let compact_without_counts = v1::HandoffNotice {
            context_policy: Some(v1::ContextPolicy::Compact as i32),
            summary_stats: Some(v1::HandoffSummaryStats::default()),
            ..notice.clone()
        };
        assert_eq!(
            format_handoff_carried_line(&compact_without_counts),
            "Smart summary requested"
        );
        let compact_none_stats = v1::HandoffNotice {
            context_policy: Some(v1::ContextPolicy::Compact as i32),
            summary_stats: None,
            ..notice.clone()
        };
        assert_eq!(
            format_handoff_carried_line(&compact_none_stats),
            "Smart summary requested"
        );

        let fresh = v1::HandoffNotice {
            context_policy: Some(v1::ContextPolicy::Fresh as i32),
            ..notice.clone()
        };
        assert_eq!(
            format_handoff_carried_line(&fresh),
            "Fresh start · clean context"
        );
        let fresh_none_stats = v1::HandoffNotice {
            context_policy: Some(v1::ContextPolicy::Fresh as i32),
            summary_stats: None,
            ..notice.clone()
        };
        assert_eq!(
            format_handoff_carried_line(&fresh_none_stats),
            "Fresh start requested"
        );

        let staged = crate::session::StagedHandoff {
            target_route: v1::RouteTarget::default(),
            account_key: String::new(),
            display_label: "Claude Opus · Max".to_owned(),
            context_mode: crate::session::HandoffContextMode::SmartSummary,
            timing: crate::session::HandoffTiming::AfterCurrentTurn,
        };
        assert_eq!(
            input::staged::format_staged_handoff_pill_summary(&staged, false),
            "Next message → Claude Opus · Max · Smart summary"
        );
        assert_eq!(
            input::staged::format_staged_handoff_pill_summary(&staged, true),
            "Queued for next turn → Claude Opus · Max · Smart summary"
        );

        let cross_model = v1::HandoffNotice {
            from_route: Some(v1::RouteTarget {
                harness_key: "claude".to_owned(),
                model_key: "claude-opus".to_owned(),
                ..Default::default()
            }),
            to_route: Some(v1::RouteTarget {
                harness_key: "codex".to_owned(),
                model_key: "gpt-5".to_owned(),
                ..Default::default()
            }),
            ..notice
        };
        assert_eq!(
            format_handoff_concise_headline(&snapshot, &cross_model),
            "Context handoff · Opus → GPT-5"
        );
    }

    #[test]
    fn bounded_transcript_window_slices_tail_and_reports_hidden_count() {
        let short: Vec<usize> = (1..=12).collect();
        let w_short = slice_transcript_tail(&short, DEFAULT_VISIBLE_ITEMS);
        assert_eq!(w_short.visible, &short[..]);
        assert_eq!(w_short.hidden_count, 0);
        assert_eq!(w_short.start_index, 0);

        let long: Vec<usize> = (1..=150).collect();
        let w_default = slice_transcript_tail(&long, DEFAULT_VISIBLE_ITEMS);
        assert_eq!(w_default.visible.len(), 60);
        assert_eq!(w_default.visible.first().copied(), Some(91));
        assert_eq!(w_default.visible.last().copied(), Some(150));
        assert_eq!(w_default.hidden_count, 90);
        assert_eq!(w_default.start_index, 90);
        assert_eq!(
            earlier_items_label(w_default.hidden_count),
            "Show 90 earlier items"
        );

        let w_expanded = slice_transcript_tail(&long, DEFAULT_VISIBLE_ITEMS + VISIBLE_ITEMS_STEP);
        assert_eq!(w_expanded.visible.len(), 120);
        assert_eq!(w_expanded.visible.first().copied(), Some(31));
        assert_eq!(w_expanded.hidden_count, 30);
        assert_eq!(w_expanded.start_index, 30);

        let w_full = slice_transcript_tail(&long, DEFAULT_VISIBLE_ITEMS + 2 * VISIBLE_ITEMS_STEP);
        assert_eq!(w_full.visible.len(), 150);
        assert_eq!(w_full.hidden_count, 0);
        assert_eq!(w_full.start_index, 0);
        assert_eq!(earlier_items_label(1), "Show 1 earlier item");
    }

    #[gpui::test]
    fn transcript_window_state_expands_independently_per_thread(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            assert_eq!(visible_limit_for("thread-a", cx), DEFAULT_VISIBLE_ITEMS);
            assert_eq!(visible_limit_for("thread-b", cx), DEFAULT_VISIBLE_ITEMS);

            assert_eq!(expand_visible_limit("thread-a", cx), 120);
            assert_eq!(visible_limit_for("thread-a", cx), 120);
            assert_eq!(visible_limit_for("thread-b", cx), DEFAULT_VISIBLE_ITEMS);

            assert_eq!(expand_visible_limit("thread-a", cx), 180);
            assert_eq!(visible_limit_for("thread-a", cx), 180);
        });
    }

    #[gpui::test]
    fn composer_focus_detection_and_pruning_respect_presentation(cx: &mut gpui::TestAppContext) {
        let (_view, vcx) = cx.add_window_view(|_, _| gpui::Empty);
        let inline_handle = vcx.update(|_, cx| {
            let h = focus_handle_for_test(AgentPresentation::Inline, "thread-a", cx);
            let _ = focus_handle_for_test(AgentPresentation::Detached, "thread-b", cx);
            h
        });
        vcx.update(|window, cx| {
            assert!(!is_any_composer_focused(window, cx));
            window.focus(&inline_handle, cx);
            assert!(is_any_composer_focused(window, cx));
            assert_eq!(
                tracked_composer_count_for_test(AgentPresentation::Inline, cx),
                1
            );
            assert_eq!(
                tracked_composer_count_for_test(AgentPresentation::Detached, cx),
                1
            );

            prune_unmounted_composers(AgentPresentation::Inline, None, cx);
            assert!(!is_any_composer_focused(window, cx));
            assert_eq!(
                tracked_composer_count_for_test(AgentPresentation::Inline, cx),
                0
            );
            assert_eq!(
                tracked_composer_count_for_test(AgentPresentation::Detached, cx),
                1
            );
        });
    }

    #[gpui::test]
    fn inline_composer_live_editing_caret_and_clipboard_paste(cx: &mut gpui::TestAppContext) {
        use akort_client::shadow::atlas::{AGENT_CLIENT, ENV_LOCAL};
        use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
        use gpui::{AppContext as _, ClipboardItem, size};

        use crate::RootView;
        use crate::session::bootstrap_store;
        use crate::views::shortcuts::register_keybindings;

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
        cx.update(register_keybindings);
        let session =
            cx.new(|cx| DesktopSession::new(rt, store, shadow, "shadow", mission_id, false, cx));
        let (_root, vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut vcx = vcx.clone();
        vcx.simulate_resize(size(px(1440.0), px(900.0)));
        session.update(&mut vcx, |s, cx| {
            assert!(s.open_agent_inline_by_id(AGENT_CLIENT, cx));
        });
        vcx.run_until_parked();

        let thread_id = session.read_with(&vcx, |s, _| {
            s.inline_agent
                .as_ref()
                .expect("inline agent open")
                .thread_id
                .clone()
        });
        vcx.update(|window, cx| {
            let handle = focus_handle_for_test(AgentPresentation::Inline, &thread_id, cx);
            window.focus(&handle, cx);
            assert!(is_any_composer_focused(window, cx));
        });
        vcx.run_until_parked();

        vcx.simulate_keystrokes("a b d left c");
        assert_eq!(
            session.read_with(&vcx, |s, _| s.thread_draft(&thread_id)),
            "abcd"
        );

        vcx.simulate_keystrokes("home delete end backspace");
        assert_eq!(
            session.read_with(&vcx, |s, _| s.thread_draft(&thread_id)),
            "bc"
        );

        vcx.update(|_, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string("XY".to_owned()));
        });
        vcx.simulate_keystrokes("left ctrl-v");
        assert_eq!(
            session.read_with(&vcx, |s, _| s.thread_draft(&thread_id)),
            "bXYc"
        );

        vcx.simulate_keystrokes("ctrl-k");
        assert!(session.read_with(&vcx, |s, _| s.command_palette_open));
    }

    #[test]
    fn route_pill_derives_model_and_account_from_store_snapshot() {
        let mut pins = BTreeMap::new();
        pins.insert(
            "agent-map-view".to_owned(),
            v1::Pin {
                r#ref: Some(v1::Ref {
                    kind: "pins".to_owned(),
                    id: "agent-map-view".to_owned(),
                    revision: 2,
                    environment_id: "env-local".to_owned(),
                }),
                agent_id: "agent-map-view".to_owned(),
                route: Some(v1::RouteTarget {
                    environment_id: "env-local".to_owned(),
                    harness_key: "codex".to_owned(),
                    model_key: "gpt-5".to_owned(),
                    pool_key: "pool-codex".to_owned(),
                    effort_key: None,
                    execution_mode: None,
                }),
                account_key: "codex-north".to_owned(),
                generation: 2,
                checkpoint_ref: None,
                inference_slot_lease_id: None,
            },
        );
        let mut accounts = BTreeMap::new();
        accounts.insert(
            "codex-north".to_owned(),
            v1::Account {
                r#ref: None,
                harness_key: "codex".to_owned(),
                label: "North".to_owned(),
                health: None,
                resets_at: None,
                slots_used: None,
                slots_total: None,
                cache_rate: None,
                measured_at: None,
                quotas_ref: None,
                status: None,
                pending_status: None,
            },
        );
        let snapshot = StoreSnapshot {
            pins: Arc::new(pins),
            accounts: Arc::new(accounts),
            ..StoreSnapshot::default()
        };

        assert_eq!(
            agent_route_pill_in_snapshot(&snapshot, None, "agent-map-view", "mission-live")
                .as_deref(),
            Some("GPT-5 · North")
        );
        assert_eq!(
            agent_route_pill_in_snapshot(&snapshot, None, "agent-unpinned", "mission-live"),
            None
        );
    }

    #[test]
    fn agent_chat_lucide_icons_exist_in_assets() {
        let assets = crate::AkortAssets;
        for name in [
            "arrow-down",
            "arrow-left",
            "arrow-left-right",
            "arrow-up",
            "chevron-down",
            "external-link",
            "square",
            "pause",
            "play",
            "orbit",
            "wrench",
            "file-code",
            "code-xml",
            "circle-check",
            "loader",
            "circle-x",
            "triangle",
            "list-plus",
            "list-ordered",
            "zap",
            "shield-check",
            "file-text",
            "chevron-right",
            "messages-square",
            "info",
            "x",
        ] {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing agent_chat icon: {path}"
            );
        }
    }
}
