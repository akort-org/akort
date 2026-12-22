//! Single-agent chat surface shared by inline Control Panel drill-in and detached agent pop-outs.

pub mod citations;
pub mod decode;
pub mod delivery;
pub mod design_card;
mod input;
pub mod links;
pub mod media;
pub mod overlays;
pub mod rich_text;
pub mod sanitize;
pub mod selectable_text;
pub use input::{
    StagedComposerAttachment, clear_staged_attachments, focus_composer_for_thread,
    is_any_composer_focused, is_any_composer_selecting, prune_unmounted_composers,
    remove_staged_attachment, stage_clipboard_item, stage_dropped_paths, stage_pasted_image,
    staged_attachments,
};
pub(crate) use input::{clear_composer_inputs_if_unchanged, render_staged_handoff_pill};

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};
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
    ToastUndoAction, operational_stop_kind, resolve_agent_route_view,
};
use crate::theme::{self, AgentState};
use crate::v1;
use crate::views::shortcuts;

const CONTENT_MAX_W: f32 = 760.0;
const MESSAGE_AVATAR_SIZE: f32 = 28.0;
const DEFAULT_VISIBLE_ITEMS: usize = 60;
const VISIBLE_ITEMS_STEP: usize = 60;

#[derive(Default)]
struct TranscriptWindowState {
    visible_limits: HashMap<String, usize>,
}

impl Global for TranscriptWindowState {}

#[derive(Default)]
struct HandoffDisclosureState {
    overrides: HashMap<String, bool>,
}

impl Global for HandoffDisclosureState {}

fn handoff_disclosure_expanded(key: &str, default_open: bool, cx: &App) -> bool {
    cx.try_global::<HandoffDisclosureState>()
        .and_then(|s| s.overrides.get(key).copied())
        .unwrap_or(default_open)
}

fn toggle_handoff_disclosure(key: &str, default_open: bool, cx: &mut App) {
    let current = handoff_disclosure_expanded(key, default_open, cx);
    cx.default_global::<HandoffDisclosureState>()
        .overrides
        .insert(key.to_owned(), !current);
}

pub(crate) struct ThreadScrollEntry {
    pub(crate) handle: ScrollHandle,
    pub(crate) stick_to_bottom: bool,
    pub(crate) last_item_count: usize,
    pub(crate) unread_count: usize,
}

impl Default for ThreadScrollEntry {
    fn default() -> Self {
        Self {
            handle: ScrollHandle::new(),
            stick_to_bottom: true,
            last_item_count: 0,
            unread_count: 0,
        }
    }
}

#[derive(Default)]
pub(crate) struct TranscriptScrollState {
    entries: HashMap<String, ThreadScrollEntry>,
}

impl Global for TranscriptScrollState {}

pub(crate) fn sync_transcript_scroll(
    key: &str,
    item_count: usize,
    cx: &mut App,
) -> (ScrollHandle, bool, usize) {
    let state = cx.default_global::<TranscriptScrollState>();
    let entry = state.entries.entry(key.to_owned()).or_default();
    let max_h = f32::from(entry.handle.max_offset().y);
    if max_h > 0.0 {
        let offset_y = f32::from(entry.handle.offset().y);
        let dist_from_bottom = (max_h + offset_y).max(0.0);
        if dist_from_bottom <= 24.0 {
            entry.stick_to_bottom = true;
            entry.unread_count = 0;
        } else if entry.last_item_count == item_count {
            entry.stick_to_bottom = false;
        }
    }
    if item_count > entry.last_item_count {
        if entry.stick_to_bottom {
            entry.handle.scroll_to_bottom();
            entry.unread_count = 0;
        } else {
            entry.unread_count = entry
                .unread_count
                .saturating_add(item_count - entry.last_item_count);
        }
    }
    entry.last_item_count = item_count;
    (
        entry.handle.clone(),
        !entry.stick_to_bottom && max_h > 0.0,
        entry.unread_count,
    )
}

pub(crate) fn jump_transcript_to_bottom(key: &str, cx: &mut App) {
    let state = cx.default_global::<TranscriptScrollState>();
    let entry = state.entries.entry(key.to_owned()).or_default();
    entry.stick_to_bottom = true;
    entry.unread_count = 0;
    entry.handle.scroll_to_bottom();
}

pub(crate) fn render_new_messages_pill(
    scroll_key: &str,
    unread_count: usize,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let label = if unread_count > 0 {
        format!("{unread_count} new")
    } else {
        "New messages".to_owned()
    };
    let key = scroll_key.to_owned();
    div()
        .id(SharedString::from(format!("jump-bottom-{scroll_key}")))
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
        .border_color(theme::ACCENT.alpha(0.55))
        .shadow_md()
        .hover(|s| s.bg(theme::RAISED).border_color(theme::ACCENT))
        .font_family(theme::FONT_SANS)
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::INK)
        .cursor_pointer()
        .child(components::icon("arrow-down", 12.0, theme::ACCENT))
        .child(label)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            jump_transcript_to_bottom(&key, cx);
            cx.notify();
        }))
        .into_any_element()
}

#[derive(Default)]
struct TranscriptCacheState {
    snapshot_revision: Option<u64>,
    snapshot_transcript: Option<Arc<BTreeMap<String, v1::TranscriptItem>>>,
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
    window.refresh();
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StopButtonSpec {
    pub(crate) icon: &'static str,
    pub(crate) label: &'static str,
    pub(crate) action: AgentAction,
}

impl StopButtonSpec {
    pub(crate) fn is_resume(self) -> bool {
        self.icon == "play"
    }
}

fn stop_spec_with_paused(agent: Option<&v1::Agent>, watcher_paused: bool) -> StopButtonSpec {
    match operational_stop_kind(agent) {
        OperationalStopKind::Watcher => {
            if watcher_paused {
                StopButtonSpec {
                    icon: "play",
                    label: "Resume",
                    action: AgentAction::StopAgentOrSubtree,
                }
            } else {
                StopButtonSpec {
                    icon: "pause",
                    label: "Pause",
                    action: AgentAction::StopAgentOrSubtree,
                }
            }
        }
        OperationalStopKind::Subtree => StopButtonSpec {
            icon: "square",
            label: "Stop subtree",
            action: AgentAction::StopAgentOrSubtree,
        },
        OperationalStopKind::SingleAgent => StopButtonSpec {
            icon: "square",
            label: "Stop",
            action: AgentAction::StopAgentOrSubtree,
        },
    }
}

#[cfg(test)]
pub(crate) fn stop_spec(agent: Option<&v1::Agent>) -> StopButtonSpec {
    stop_spec_with_paused(agent, agent.is_some_and(crate::session::is_watcher_paused))
}

pub(crate) fn stop_spec_for_session(session: &DesktopSession, agent_id: &str) -> StopButtonSpec {
    stop_spec_with_paused(
        session.agent(agent_id),
        session.is_watcher_agent_paused(agent_id),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeaderNavVisibility {
    show_back_to_tree: bool,
    show_pop_out: bool,
    show_return_to_main: bool,
}

fn header_nav_visibility(presentation: AgentPresentation) -> HeaderNavVisibility {
    match presentation {
        AgentPresentation::Inline => HeaderNavVisibility {
            show_back_to_tree: true,
            show_pop_out: true,
            show_return_to_main: false,
        },
        AgentPresentation::Detached => HeaderNavVisibility {
            show_back_to_tree: false,
            show_pop_out: false,
            show_return_to_main: false,
        },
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
        route_pill,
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

    if !queue_entries.is_empty() {
        footer_inner = footer_inner.child(render_queue_strip(
            session,
            target,
            &queue_entries,
            compact,
            bump,
            cx,
        ));
    }

    if let Some(banner) = render_status_banner(session, bump, cx) {
        footer_inner = footer_inner.child(banner);
    }

    footer_inner = footer_inner.child(input::render_composer(
        session,
        target,
        presentation,
        window_id,
        &title,
        layout,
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

#[allow(clippy::too_many_arguments)]
fn render_header(
    target: &AgentTarget,
    presentation: AgentPresentation,
    role_key: &str,
    title: &str,
    state: AgentState,
    reconnecting: Option<Option<u32>>,
    route_pill: Option<String>,
    stop_spec: StopButtonSpec,
    compact: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let header_h = if compact {
        34.0
    } else {
        crate::layout::PANEL_TOOLBAR_H
    };
    let nav = header_nav_visibility(presentation);
    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .overflow_hidden()
        .gap(px(if compact { 6.0 } else { 8.0 }));

    if nav.show_back_to_tree {
        left = left
            .child(
                div()
                    .id("agent-chat-back")
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .h(px(24.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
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
                    .child(components::icon("arrow-left", 13.0, theme::BODY))
                    .child("Tree")
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.back_to_tree(cx))),
            )
            .child(
                div()
                    .flex_none()
                    .w(px(1.0))
                    .h(px(16.0))
                    .bg(theme::hairline_rgba()),
            );
    }

    left = left
        .child(components::role_tile(role_key))
        .child(
            components::text(theme::size::CHROME + bump, theme::INK, title.to_owned())
                .font_weight(FontWeight::SEMIBOLD)
                .min_w_0()
                .truncate(),
        )
        .child(components::status_badge(state));

    if let Some(attempt) = reconnecting {
        left = left.child(components::reconnecting_badge(attempt));
    }

    if let Some(route) = route_pill {
        let route_agent_id = target.agent_id.clone();
        left = left.child(
            div()
                .id("agent-chat-header-route-pill")
                .min_w_0()
                .flex_shrink(1.0)
                .overflow_hidden()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .h(px(20.0))
                .px(px(7.0))
                .rounded(px(5.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::hairline_rgba())
                .hover(|s| s.border_color(theme::HOVER_EDGE))
                .cursor_pointer()
                .tooltip(components::tooltip_with_shortcut(
                    "Switch model / Context handoff",
                    shortcuts::chord("M"),
                ))
                .child(
                    components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, route)
                        .min_w_0()
                        .truncate(),
                )
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    s.open_route_picker_for(Some(route_agent_id.clone()), cx);
                })),
        );
    }

    let mut right = div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0));

    if nav.show_pop_out {
        let popout_target = target.clone();
        right = right.child(
            div()
                .id("agent-chat-popout")
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .whitespace_nowrap()
                .gap(px(5.0))
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(6.0))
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
                .child(components::icon("external-link", 13.0, theme::BODY))
                .child("Pop out")
                .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                    s.dispatch_agent_action(
                        popout_target.clone(),
                        AgentAction::PopOutWindow,
                        window,
                        cx,
                    );
                })),
        );
    }

    let stop_target = target.clone();
    let header_stop_btn = {
        let base = div()
            .id("agent-chat-header-stop")
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .whitespace_nowrap()
            .gap(px(5.0))
            .h(px(24.0))
            .px(px(8.0))
            .rounded(px(6.0))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::BODY)
            .cursor_pointer()
            .child(components::icon(stop_spec.icon, 12.0, theme::BODY))
            .child(stop_spec.label)
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                s.dispatch_agent_action(stop_target.clone(), stop_spec.action, window, cx);
            }));
        if stop_spec.is_resume() {
            base.hover(|s| {
                s.bg(theme::RAISED)
                    .border_color(theme::HOVER_EDGE)
                    .text_color(theme::INK)
            })
        } else {
            base.hover(|s| s.text_color(theme::DANGER).border_color(theme::DANGER))
        }
    };
    right = right.child(header_stop_btn);

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_none()
        .w_full()
        .h(px(header_h))
        .px(px(if compact { 10.0 } else { 14.0 }))
        .gap(px(8.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::hairline_rgba())
        .child(left)
        .child(right)
        .into_any_element()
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
    let pad_y = if compact { 8.0 } else { 14.0 };
    let gap = if compact { 10.0 } else { 14.0 };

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

    if item_keys.is_empty() {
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
                        .py(px(if compact { 20.0 } else { 36.0 }))
                        .px(px(12.0))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .child(components::icon("messages-square", 18.0, theme::TERTIARY))
                        .child(components::metadata(
                            theme::size::CONVERSATION + bump,
                            "No messages in this thread yet — send a prompt below.",
                        )),
                )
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
                                    .rounded(px(6.0))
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
        for (offset, key) in window.visible.iter().enumerate() {
            let Some(item) = session.snapshot.transcript.get(key) else {
                continue;
            };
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
            let mut inner = div().w_full().max_w(px(CONTENT_MAX_W)).min_w_0();
            if highlighted {
                inner = inner
                    .rounded(px(8.0))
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
                    .child(inner.child(el))
                    .into_any_element(),
            );
        }
    }

    let scroll_key = format!("agent-chat:{}", target.thread_id);
    let (scroll_handle, mut show_jump_pill, unread_count) =
        sync_transcript_scroll(&scroll_key, item_keys.len(), cx);
    if let Some(child_ix) = target_child_ix {
        {
            let state = cx.default_global::<TranscriptScrollState>();
            let entry = state.entries.entry(scroll_key.clone()).or_default();
            entry.stick_to_bottom = false;
            entry.handle.scroll_to_item(child_ix);
            show_jump_pill = f32::from(entry.handle.max_offset().y) > 0.0;
        }
        if let Some(item_id) = resolved_highlight_id {
            cx.default_global::<citations::TranscriptCitationUiState>()
                .mark_highlighted(&target.thread_id, &item_id);
            citations::schedule_highlight_expiry_refresh(cx);
        }
    }

    let scroll_view = div()
        .id("agent-chat-transcript")
        .size_full()
        .min_h_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(gap))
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
        wrapper = wrapper.child(render_new_messages_pill(
            &scroll_key,
            unread_count,
            bump,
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
        Some(v1::transcript_item::Body::Text(seg)) => Some(render_text_item(
            session,
            target,
            agent,
            seg,
            &item.citations,
            &item_key,
            &time,
            bump,
            window_id,
            cx,
        )),
        Some(v1::transcript_item::Body::Tool(tool)) => Some(render_tool_item(tool, &time, bump)),
        Some(v1::transcript_item::Body::Spawn(notice)) => {
            Some(render_spawn_item(session, notice, idx, bump, cx))
        }
        Some(v1::transcript_item::Body::Approval(notice)) => {
            Some(render_approval_item(session, notice, &time, idx, bump, cx))
        }
        Some(v1::transcript_item::Body::Marker(notice)) => Some(render_marker_item(notice, bump)),
        Some(v1::transcript_item::Body::Evidence(evidence_ref)) => {
            Some(render_evidence_item(evidence_ref, &time, bump))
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

pub(crate) enum AuthorIdentity<'a> {
    Owner,
    Coordinator(&'a str),
    Agent { role_key: &'a str, title: &'a str },
    System(&'a str),
}

pub(crate) fn resolve_text_author<'a>(
    session: &'a DesktopSession,
    target: Option<&'a AgentTarget>,
    current_agent: Option<&'a v1::Agent>,
    seg: &'a v1::TextSegment,
) -> AuthorIdentity<'a> {
    let label = seg.author_label.as_deref().filter(|s| !s.is_empty());
    match seg
        .author_role
        .and_then(|raw| v1::TranscriptSpeakerRole::try_from(raw).ok())
    {
        Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner) => AuthorIdentity::Owner,
        Some(v1::TranscriptSpeakerRole::TranscriptSpeakerCoordinator) => {
            AuthorIdentity::Coordinator(label.unwrap_or("Coordinator"))
        }
        Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent) => {
            let author_agent = session.agent(&seg.author_id).or(current_agent);
            AuthorIdentity::Agent {
                role_key: author_agent.map_or("worker", |a| a.role_key.as_str()),
                title: label
                    .or_else(|| author_agent.map(|a| a.title.as_str()))
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Agent"),
            }
        }
        Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem) => {
            AuthorIdentity::System(label.unwrap_or("System"))
        }
        None => classify_author(session, target, current_agent, &seg.author_id),
    }
}

fn classify_author<'a>(
    session: &'a DesktopSession,
    target: Option<&'a AgentTarget>,
    current_agent: Option<&'a v1::Agent>,
    author_id: &'a str,
) -> AuthorIdentity<'a> {
    let principal = session.store.scope().principal_id.as_str();
    if matches!(author_id, "owner" | "user" | "you")
        || (!principal.is_empty() && author_id == principal)
    {
        return AuthorIdentity::Owner;
    }
    if author_id == "system" {
        return AuthorIdentity::System("System");
    }
    if let Some(author_agent) = session.agent(author_id) {
        if matches!(author_agent.role_key.as_str(), "coordinator" | "root") {
            let label = if author_agent.title.is_empty() {
                "Coordinator"
            } else {
                author_agent.title.as_str()
            };
            return AuthorIdentity::Coordinator(label);
        }
        return AuthorIdentity::Agent {
            role_key: author_agent.role_key.as_str(),
            title: author_agent.title.as_str(),
        };
    }
    if author_id == "agent-coordinator"
        || session
            .coordinator_agent_id()
            .as_deref()
            .is_some_and(|root| root == author_id)
    {
        return AuthorIdentity::Coordinator("Coordinator");
    }
    if author_id.is_empty() || target.is_some_and(|t| author_id == t.agent_id) {
        return AuthorIdentity::Agent {
            role_key: current_agent.map_or("worker", |a| a.role_key.as_str()),
            title: current_agent
                .map(|a| a.title.as_str())
                .or_else(|| target.map(|t| t.agent_id.as_str()))
                .unwrap_or("Agent"),
        };
    }
    AuthorIdentity::Owner
}

#[allow(clippy::too_many_arguments)]
fn render_text_item(
    session: &DesktopSession,
    target: &AgentTarget,
    current_agent: Option<&v1::Agent>,
    seg: &v1::TextSegment,
    item_citations: &[v1::MessageCitation],
    item_key: &str,
    time: &str,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let identity = resolve_text_author(session, Some(target), current_agent, seg);
    let is_assistant = !matches!(identity, AuthorIdentity::Owner);
    let (avatar, author_name, author_color, body_color) = match identity {
        AuthorIdentity::Owner => (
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
            "You".to_owned(),
            theme::INK,
            theme::INK,
        ),
        AuthorIdentity::Coordinator(name) => (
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
            name.to_owned(),
            theme::ACCENT,
            theme::BODY,
        ),
        AuthorIdentity::Agent { role_key, title } => (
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
            title.to_owned(),
            theme::INK,
            theme::BODY,
        ),
        AuthorIdentity::System(name) => (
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
            name.to_owned(),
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
            components::text(theme::size::CHROME + bump, author_color, author_name)
                .font_weight(FontWeight::SEMIBOLD)
                .truncate(),
        );
    if !time.is_empty() {
        header_left = header_left.child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                time.to_owned(),
            )
            .flex_none(),
        );
    }

    let show_quote_pill = is_assistant
        && cx
            .try_global::<selectable_text::AssistantSelectionState>()
            .and_then(|s| s.active.as_ref())
            .is_some_and(|a| {
                a.thread_id == target.thread_id
                    && a.source_item_id == item_key
                    && a.selected_range().is_some()
            });
    let quote_pill = show_quote_pill.then(|| {
        selectable_text::render_floating_quote_pill(
            SharedString::from(format!("quote-pill-{}-{item_key}", target.thread_id)),
            Some(QUOTE_SHORTCUT_HINT),
            move |_, window, cx| {
                quote_active_assistant_selection(window, cx);
            },
        )
    });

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

    let citation_cards =
        citations::render_message_citations(&target.thread_id, item_key, item_citations, cx);

    let message_key = format!("{}:{}:{}", target.thread_id, seg.author_id, item_key);
    let body_element = if is_assistant {
        rich_text::render_selectable_assistant_body_for_target(
            session,
            Some(target),
            &message_key,
            &target.thread_id,
            item_key,
            &seg.text,
            body_color,
            bump,
            window_id,
            cx,
        )
    } else {
        rich_text::render_rich_message_body_for_target(
            session,
            Some(target),
            &message_key,
            &seg.text,
            body_color,
            bump,
            window_id,
            cx,
        )
    };

    div()
        .flex()
        .flex_row()
        .items_start()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(10.0))
        .child(avatar)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .gap(px(4.0))
                .child(header)
                .children(citation_cards)
                .child(body_element),
        )
        .into_any_element()
}

fn tool_icon_name(tool_key: &str) -> &'static str {
    let key = tool_key.to_ascii_lowercase();
    if key.contains("file") || key.contains("diff") || key.contains("patch") || key.contains("edit")
    {
        "file-code"
    } else if key.contains("command")
        || key.contains("shell")
        || key.contains("bash")
        || key.contains("exec")
        || key.contains("code")
        || key.contains("test")
    {
        "code-xml"
    } else {
        "wrench"
    }
}

fn tool_outcome_badge(
    outcome: Option<i32>,
) -> (&'static str, &'static str, theme::Token, theme::Token) {
    match outcome.and_then(|raw| v1::ToolOutcome::try_from(raw).ok()) {
        Some(v1::ToolOutcome::Succeeded) => (
            "circle-check",
            "Succeeded",
            AgentState::Running.color(),
            theme::STATUS_POSITIVE,
        ),
        Some(v1::ToolOutcome::Failed) => (
            "circle-x",
            "Failed",
            AgentState::Failed.color(),
            theme::STATUS_RED,
        ),
        Some(v1::ToolOutcome::Ambiguous) => (
            "triangle",
            "Ambiguous",
            AgentState::NeedsYou.color(),
            theme::STATUS_WARN,
        ),
        Some(v1::ToolOutcome::Pending) | None => (
            "loader",
            "Pending",
            AgentState::Running.color(),
            theme::RAISED,
        ),
    }
}

pub(crate) fn render_tool_item(tool: &v1::ToolSummary, time: &str, bump: f32) -> AnyElement {
    let icon_name = tool_icon_name(&tool.tool_key);
    let (status_icon, status_label, status_color, status_bg) = tool_outcome_badge(tool.outcome);
    let summary = if tool.summary.is_empty() {
        tool.tool_key.clone()
    } else {
        tool.summary.clone()
    };

    let mut right = div()
        .flex_none()
        .h(px(20.0))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0));
    if !time.is_empty() {
        right = right.child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                time.to_owned(),
            )
            .flex_none()
            .whitespace_nowrap(),
        );
    }
    right = right.child(
        div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .whitespace_nowrap()
            .gap(px(4.0))
            .h(px(20.0))
            .px(px(6.0))
            .rounded(px(5.0))
            .bg(status_bg)
            .font_family(theme::FONT_SANS)
            .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
            .font_weight(FontWeight::MEDIUM)
            .text_color(status_color)
            .child(components::icon(status_icon, 11.5, status_color))
            .child(status_label),
    );

    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(8.0))
        .overflow_hidden();

    let summary_text = div()
        .flex_1()
        .min_w_0()
        .overflow_hidden()
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .line_height(px(20.0 + bump))
        .text_color(theme::BODY)
        .child(summary);

    if !tool.tool_key.is_empty() {
        let tool_badge = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .whitespace_nowrap()
            .gap(px(5.0))
            .h(px(20.0))
            .px(px(6.0))
            .rounded(px(5.0))
            .bg(theme::RAISED)
            .child(components::icon(icon_name, 12.5, theme::MUTED))
            .child(
                components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    tool.tool_key.clone(),
                )
                .whitespace_nowrap(),
            );
        left = left.child(tool_badge);
        if tool.summary != tool.tool_key && !tool.summary.is_empty() {
            left = left.child(summary_text);
        }
    } else {
        left = left
            .child(
                div()
                    .flex_none()
                    .h(px(20.0))
                    .flex()
                    .items_center()
                    .child(components::icon(icon_name, 13.5, theme::MUTED)),
            )
            .child(summary_text);
    }

    div()
        .flex()
        .flex_row()
        .items_start()
        .justify_between()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(10.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::hairline_rgba())
        .child(left)
        .child(right)
        .into_any_element()
}

fn render_spawn_item(
    session: &DesktopSession,
    notice: &v1::SpawnNotice,
    idx: usize,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let live_child = session.agent(&notice.child_agent_id);
    let title = if !notice.title.is_empty() {
        notice.title.clone()
    } else if let Some(child) = live_child {
        child.title.clone()
    } else {
        notice.child_agent_id.clone()
    };
    let role_key = if !notice.role_key.is_empty() {
        notice.role_key.as_str()
    } else {
        live_child.map_or("worker", |a| a.role_key.as_str())
    };
    let child_id = notice.child_agent_id.clone();

    let mut right = div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0));
    if let Some(state) = live_child.and_then(DesktopSession::agent_state) {
        right = right.child(components::status_badge(state));
    }
    right = right.child(components::icon("chevron-right", 14.0, theme::TERTIARY));

    div()
        .id(SharedString::from(format!(
            "agent-chat-spawn-{idx}-{}",
            notice.child_agent_id
        )))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(10.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::hairline_rgba())
        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .overflow_hidden()
                .child(components::role_tile(role_key))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, "Spawned")
                        .flex_none(),
                )
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, title)
                        .font_weight(FontWeight::MEDIUM)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(right)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let _ = s.open_agent_inline_by_id(&child_id, cx);
        }))
        .into_any_element()
}

pub(crate) fn render_approval_item(
    session: &DesktopSession,
    notice: &v1::ApprovalNotice,
    time: &str,
    idx: usize,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let summary = if notice.summary.is_empty() {
        notice.request_id.clone()
    } else {
        notice.summary.clone()
    };
    let is_open = session
        .snapshot
        .requests
        .get(&notice.request_id)
        .is_some_and(|r| r.resolution.is_none());

    let mut right = div()
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0));
    if !time.is_empty() {
        right = right.child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            time.to_owned(),
        ));
    }
    if is_open {
        right = right.child(
            components::secondary_button(
                SharedString::from(format!("agent-chat-approval-{idx}")),
                "Review",
            )
            .h(px(22.0))
            .px(px(8.0))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.set_tab(PanelTab::NeedsYou, cx))),
        );
    }

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(10.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::hairline_rgba())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .overflow_hidden()
                .child(components::icon(
                    "shield-check",
                    14.0,
                    AgentState::NeedsYou.color(),
                ))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        AgentState::NeedsYou.color(),
                        "Approval",
                    )
                    .font_weight(FontWeight::MEDIUM)
                    .flex_none(),
                )
                .child(
                    components::text(theme::size::CHROME + bump, theme::BODY, summary)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(right)
        .into_any_element()
}

pub(crate) fn render_marker_item(notice: &v1::MarkerNotice, bump: f32) -> AnyElement {
    if akort_proto::is_context_cleared_marker(notice) {
        return delivery::render_context_cleared_divider(notice).into_any_element();
    }
    let label = if notice.label.is_empty() {
        notice.marker_id.clone()
    } else {
        notice.label.clone()
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .py(px(2.0))
        .child(div().flex_1().h(px(1.0)).bg(theme::hairline_rgba()))
        .child(
            components::mono(theme::size::MONO_COUNTER + bump, theme::TERTIARY, label)
                .min_w_0()
                .truncate(),
        )
        .child(div().flex_1().h(px(1.0)).bg(theme::hairline_rgba()))
        .into_any_element()
}

pub(crate) fn render_evidence_item(evidence_ref: &v1::Ref, time: &str, bump: f32) -> AnyElement {
    let label = if evidence_ref.kind.is_empty() {
        evidence_ref.id.clone()
    } else if evidence_ref.id.is_empty() {
        evidence_ref.kind.clone()
    } else {
        format!("{} · {}", evidence_ref.kind, evidence_ref.id)
    };
    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(10.0))
        .px(px(10.0))
        .py(px(7.0))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::hairline_rgba())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .overflow_hidden()
                .child(components::icon("file-text", 13.5, theme::MUTED))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, "Evidence")
                        .font_weight(FontWeight::MEDIUM)
                        .flex_none(),
                )
                .child(
                    components::mono(theme::size::MONO_COUNTER + bump, theme::BODY, label)
                        .min_w_0()
                        .truncate(),
                ),
        );
    if !time.is_empty() {
        row = row.child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                time.to_owned(),
            )
            .flex_none(),
        );
    }
    row.into_any_element()
}

pub(crate) fn handoff_reason_label(reason: Option<i32>) -> &'static str {
    match reason.and_then(|raw| v1::HandoffReason::try_from(raw).ok()) {
        Some(v1::HandoffReason::Manual) => "Manual",
        Some(v1::HandoffReason::Quota) => "Auto · quota",
        Some(v1::HandoffReason::Outage) => "Auto · outage",
        Some(v1::HandoffReason::Failback) => "Switch back",
        None => "Manual",
    }
}

pub(crate) fn handoff_cache_impact_label(impact: Option<i32>) -> &'static str {
    match impact.and_then(|raw| v1::CacheImpact::try_from(raw).ok()) {
        Some(v1::CacheImpact::Warm) => "Warm cache preserved",
        Some(v1::CacheImpact::Partial) => "Partial cache rebuild",
        Some(v1::CacheImpact::Cold) => "Prompt cache rebuilt on new provider",
        None => "Prompt cache impact unavailable",
    }
}

fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1_000 {
        format!("{:.1}k tok", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} tok")
    }
}

pub(crate) fn format_handoff_carried_line(notice: &v1::HandoffNotice) -> String {
    let policy = notice
        .context_policy
        .and_then(|raw| v1::ContextPolicy::try_from(raw).ok())
        .unwrap_or(v1::ContextPolicy::Compact);
    match policy {
        v1::ContextPolicy::Keep => match notice.summary_stats.as_ref() {
            Some(stats) if stats.tokens_after > 0 => format!(
                "Full context · {} retained",
                format_compact_tokens(stats.tokens_after)
            ),
            _ => "Full context requested".to_owned(),
        },
        v1::ContextPolicy::Compact => match notice.summary_stats.as_ref() {
            Some(stats) if stats.turns_compacted > 0 && stats.tokens_before > 0 => {
                let unit = if stats.turns_compacted == 1 {
                    "turn"
                } else {
                    "turns"
                };
                format!(
                    "Smart summary · {} {unit} compacted · {} → {}",
                    stats.turns_compacted,
                    format_compact_tokens(stats.tokens_before),
                    format_compact_tokens(stats.tokens_after),
                )
            }
            Some(stats) if stats.turns_compacted > 0 => {
                let unit = if stats.turns_compacted == 1 {
                    "turn"
                } else {
                    "turns"
                };
                format!("Smart summary · {} {unit} compacted", stats.turns_compacted)
            }
            Some(stats) if stats.tokens_after > 0 => format!(
                "Smart summary · {} retained",
                format_compact_tokens(stats.tokens_after)
            ),
            _ => "Smart summary requested".to_owned(),
        },
        v1::ContextPolicy::Fresh => match notice.summary_stats.as_ref() {
            Some(_) => "Fresh start · clean context".to_owned(),
            None => "Fresh start requested".to_owned(),
        },
    }
}

fn handoff_model_label(
    snapshot: &StoreSnapshot,
    route: Option<&v1::RouteTarget>,
) -> Option<String> {
    route.and_then(|r| {
        let model_id = format!("{}/{}", r.harness_key, r.model_key);
        snapshot
            .models
            .get(&model_id)
            .or_else(|| {
                snapshot
                    .models
                    .values()
                    .find(|m| m.harness_key == r.harness_key && m.model_key == r.model_key)
            })
            .map(|m| m.label.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| (!r.model_key.is_empty()).then(|| model_display(&r.model_key)))
            .or_else(|| (!r.harness_key.is_empty()).then(|| harness_display(&r.harness_key)))
    })
}

fn handoff_account_label(snapshot: &StoreSnapshot, account_key: &str) -> Option<String> {
    if account_key.is_empty() {
        return None;
    }
    Some(
        snapshot
            .accounts
            .get(account_key)
            .map(|a| a.label.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| account_key.to_owned()),
    )
}

fn short_handoff_model_label(label: &str) -> String {
    let trimmed = label
        .strip_prefix("Codex · ")
        .or_else(|| label.strip_prefix("Claude "))
        .unwrap_or(label)
        .trim();
    match trimmed {
        "Qwen4-35B-A3B" => "Qwen4-35B".to_owned(),
        other => other.to_owned(),
    }
}

fn format_handoff_endpoint(
    snapshot: &StoreSnapshot,
    route: Option<&v1::RouteTarget>,
    account_key: &str,
) -> String {
    let model = handoff_model_label(snapshot, route);
    let account = handoff_account_label(snapshot, account_key);
    match (model, account) {
        (Some(m), Some(a)) => format!("{m} ({a})"),
        (Some(m), None) => m,
        (None, Some(a)) => a,
        (None, None) => "Default route".to_owned(),
    }
}

pub(crate) fn format_handoff_route_detail(
    snapshot: &StoreSnapshot,
    notice: &v1::HandoffNotice,
    time: &str,
) -> String {
    let from = format_handoff_endpoint(
        snapshot,
        notice.from_route.as_ref(),
        &notice.from_account_key,
    );
    let to = format_handoff_endpoint(snapshot, notice.to_route.as_ref(), &notice.to_account_key);
    let reason = handoff_reason_label(notice.reason);
    if time.is_empty() {
        format!("{from} → {to} · {reason}")
    } else {
        format!("{from} → {to} · {reason} · {time}")
    }
}

pub(crate) fn format_handoff_headline(
    snapshot: &StoreSnapshot,
    notice: &v1::HandoffNotice,
    time: &str,
) -> String {
    format!(
        "Context handoff · {}",
        format_handoff_route_detail(snapshot, notice, time)
    )
}

pub(crate) fn format_handoff_concise_headline(
    snapshot: &StoreSnapshot,
    notice: &v1::HandoffNotice,
) -> String {
    let same_model = match (notice.from_route.as_ref(), notice.to_route.as_ref()) {
        (Some(from), Some(to)) if !from.model_key.is_empty() && !to.model_key.is_empty() => {
            from.model_key == to.model_key && from.harness_key == to.harness_key
        }
        _ => false,
    };
    let from_account = handoff_account_label(snapshot, &notice.from_account_key);
    let to_account = handoff_account_label(snapshot, &notice.to_account_key);
    if same_model
        && let (Some(from_acc), Some(to_acc)) = (from_account.as_deref(), to_account.as_deref())
        && from_acc != to_acc
    {
        return format!("Context handoff · {from_acc} → {to_acc}");
    }
    let from_model = handoff_model_label(snapshot, notice.from_route.as_ref())
        .map(|label| short_handoff_model_label(&label));
    let to_model = handoff_model_label(snapshot, notice.to_route.as_ref())
        .map(|label| short_handoff_model_label(&label));
    let from = from_model
        .or(from_account)
        .unwrap_or_else(|| "Default".to_owned());
    let to = to_model
        .or(to_account)
        .unwrap_or_else(|| "Default".to_owned());
    format!("Context handoff · {from} → {to}")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_handoff_divider(
    session: &DesktopSession,
    agent_id: &str,
    item_key: &str,
    notice: &v1::HandoffNotice,
    time: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_handoff_divider_inner(session, agent_id, item_key, notice, time, bump, false, cx)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_handoff_divider_concise(
    session: &DesktopSession,
    agent_id: &str,
    item_key: &str,
    notice: &v1::HandoffNotice,
    time: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    render_handoff_divider_inner(session, agent_id, item_key, notice, time, bump, true, cx)
}

#[allow(clippy::too_many_arguments)]
fn render_handoff_divider_inner(
    session: &DesktopSession,
    agent_id: &str,
    item_key: &str,
    notice: &v1::HandoffNotice,
    time: &str,
    bump: f32,
    concise: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let headline = if concise {
        format_handoff_concise_headline(&session.snapshot, notice)
    } else {
        format_handoff_headline(&session.snapshot, notice, time)
    };
    let default_open = session.route_picker_open;
    let expanded = handoff_disclosure_expanded(item_key, default_open, cx);
    let route_view = resolve_agent_route_view(&session.snapshot, agent_id);
    let is_failback = notice.reason == Some(v1::HandoffReason::Failback as i32);
    let show_switch_back = route_view.can_switch_back && !is_failback;

    let toggle_key = item_key.to_owned();
    let failback_agent = agent_id.to_owned();

    let mut row = div()
        .flex()
        .flex_row()
        .items_center()
        .w_full()
        .min_w_0()
        .gap(px(6.0))
        .py(px(2.0))
        .child(
            div()
                .w(px(14.0))
                .flex_none()
                .h(px(1.0))
                .bg(theme::hairline_rgba()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.0))
                .overflow_hidden()
                .child(components::icon("arrow-left-right", 12.0, theme::ACCENT))
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, headline)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(
            div()
                .w(px(14.0))
                .flex_none()
                .h(px(1.0))
                .bg(theme::hairline_rgba()),
        )
        .child(
            div()
                .id(SharedString::from(format!("handoff-details-{item_key}")))
                .flex_none()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(3.0))
                .h(px(20.0))
                .px(px(6.0))
                .rounded(px(5.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::hairline_rgba())
                .hover(|s| {
                    s.bg(theme::RAISED)
                        .border_color(theme::HOVER_EDGE)
                        .text_color(theme::INK)
                })
                .font_family(theme::FONT_SANS)
                .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                .text_color(theme::MUTED)
                .cursor_pointer()
                .child("Details")
                .child(components::icon(
                    if expanded {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    11.0,
                    theme::TERTIARY,
                ))
                .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                    toggle_handoff_disclosure(&toggle_key, default_open, cx);
                    cx.notify();
                })),
        );

    if show_switch_back {
        row = row.child(
            components::secondary_button(
                SharedString::from(format!("handoff-switch-back-{item_key}")),
                "Switch back",
            )
            .h(px(20.0))
            .px(px(7.0))
            .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.failback_agent(&failback_agent, cx);
            })),
        );
    }

    if !expanded {
        return row.into_any_element();
    }

    let carried = format_handoff_carried_line(notice);
    let cache_impact = handoff_cache_impact_label(notice.cache_impact);

    let mut details_card = div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap(px(3.0))
        .px(px(10.0))
        .py(px(7.0))
        .rounded(px(7.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::hairline_rgba());

    if concise {
        let route_detail = format_handoff_route_detail(&session.snapshot, notice, time);
        details_card = details_card.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    components::text(theme::size::TRAY_LABEL + bump, theme::TERTIARY, "Route:")
                        .font_weight(FontWeight::MEDIUM)
                        .flex_none(),
                )
                .child(
                    components::text(theme::size::TRAY_LABEL + bump, theme::BODY, route_detail)
                        .min_w_0()
                        .truncate(),
                ),
        );
    }

    details_card = details_card
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    components::text(theme::size::TRAY_LABEL + bump, theme::TERTIARY, "Carried:")
                        .font_weight(FontWeight::MEDIUM)
                        .flex_none(),
                )
                .child(
                    components::text(theme::size::TRAY_LABEL + bump, theme::BODY, carried)
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .min_w_0()
                .child(
                    components::text(
                        theme::size::TRAY_LABEL + bump,
                        theme::TERTIARY,
                        "Cache impact:",
                    )
                    .font_weight(FontWeight::MEDIUM)
                    .flex_none(),
                )
                .child(
                    components::text(theme::size::TRAY_LABEL + bump, theme::MUTED, cache_impact)
                        .min_w_0()
                        .truncate(),
                ),
        );

    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap(px(4.0))
        .child(row)
        .child(details_card)
        .into_any_element()
}

fn render_queue_strip(
    session: &DesktopSession,
    target: &AgentTarget,
    entries: &[QueueEntry],
    compact: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut list = div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap(px(4.0))
        .px(px(10.0))
        .py(px(if compact { 6.0 } else { 8.0 }))
        .rounded(px(8.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::hairline_rgba())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon(
                    "list-ordered",
                    12.0,
                    AgentState::Queued.color(),
                ))
                .child(
                    components::text(
                        theme::size::CHROME_SMALL + bump,
                        AgentState::Queued.color(),
                        format!("{} queued", entries.len()),
                    )
                    .font_weight(FontWeight::MEDIUM),
                ),
        );

    let mut rows = div()
        .id("agent-chat-queue-list")
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .max_h(px(if compact { 68.0 } else { 112.0 }))
        .overflow_hidden()
        .overflow_y_scroll()
        .gap(px(4.0));

    for (idx, entry) in entries.iter().enumerate() {
        let base_label = entry
            .text
            .clone()
            .unwrap_or_else(|| format!("Queued prompt #{}", idx + 1));
        let label = if entry.tentative {
            format!("{base_label} · sending")
        } else if entry.held {
            format!("{base_label} · held")
        } else {
            base_label
        };

        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .min_w_0()
            .gap(px(8.0))
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .bg(theme::RAISED)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .overflow_hidden()
                    .child(
                        components::mono(
                            theme::size::MONO_COUNTER + bump,
                            AgentState::Queued.color(),
                            format!("{}", idx + 1),
                        )
                        .flex_none(),
                    )
                    .child(
                        components::text(
                            theme::size::CHROME_SMALL + bump,
                            if entry.held || entry.tentative {
                                theme::MUTED
                            } else {
                                theme::BODY
                            },
                            label,
                        )
                        .min_w_0()
                        .truncate(),
                    ),
            );

        if !entry.tentative {
            let hold_id = entry.item_id.clone();
            let next_held = !entry.held;
            let hold_store = session.store.clone();
            let hold_rt = session.rt.clone();
            let steer_target = target.clone();
            let steer_item_id = entry.item_id.clone();
            let rm_id = entry.item_id.clone();
            let rm_store = session.store.clone();
            let rm_rt = session.rt.clone();
            let rm_thread_id = target.thread_id.clone();
            let rm_text = entry
                .text
                .clone()
                .unwrap_or_else(|| format!("Queued prompt #{}", idx + 1));

            row = row.child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .child(
                        components::secondary_button(
                            SharedString::from(format!("agent-chat-q-hold-{idx}")),
                            if entry.held { "Release" } else { "Hold" },
                        )
                        .h(px(20.0))
                        .px(px(6.0))
                        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                        .on_click(cx.listener(
                            move |_, _: &ClickEvent, _, _| {
                                let rpc =
                                    hold_store.edit_queue(&hold_id, QueueEdit::SetHeld(next_held));
                                hold_rt.spawn(rpc);
                            },
                        )),
                    )
                    .child(
                        components::secondary_button(
                            SharedString::from(format!("agent-chat-q-steer-{idx}")),
                            "Steer now",
                        )
                        .h(px(20.0))
                        .px(px(6.0))
                        .text_size(theme::type_px(theme::size::TRAY_LABEL, bump))
                        .on_click(cx.listener(
                            move |s, _: &ClickEvent, _, cx| {
                                s.steer_queue_item(&steer_target, &steer_item_id, cx);
                            },
                        )),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("agent-chat-q-rm-{idx}")))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(20.0))
                            .rounded(px(5.0))
                            .bg(theme::PANEL)
                            .border_1()
                            .border_color(theme::CARD_EDGE)
                            .hover(|s| s.border_color(theme::DANGER))
                            .cursor_pointer()
                            .child(components::icon("x", 11.0, theme::MUTED))
                            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                                let rpc = rm_store.edit_queue(&rm_id, QueueEdit::Remove);
                                rm_rt.spawn(rpc);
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
                    ),
            );
        }

        rows = rows.child(row);
    }

    list = list.child(rows);
    list.into_any_element()
}

fn render_status_banner(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    if let Some(error) = session.last_error.as_ref() {
        return Some(
            div()
                .id("agent-chat-error-banner")
                .flex()
                .flex_row()
                .items_start()
                .justify_between()
                .w_full()
                .min_w_0()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(8.0))
                .bg(theme::STATUS_RED)
                .border_1()
                .border_color(theme::DANGER.alpha(0.45))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(8.0))
                        .child(div().flex_none().pt(px(1.0)).child(components::icon(
                            "circle-x",
                            14.0,
                            theme::DANGER,
                        )))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                                .line_height(px(17.0 + bump))
                                .text_color(theme::INK)
                                .child(error.clone()),
                        ),
                )
                .child(
                    div()
                        .id("agent-chat-error-dismiss")
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .rounded(px(4.0))
                        .hover(|s| s.bg(theme::RAISED))
                        .cursor_pointer()
                        .child(components::icon("x", 12.0, theme::MUTED))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.last_error = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        );
    }

    if let Some(notice) = session.status_notice.as_ref() {
        return Some(
            div()
                .id("agent-chat-notice-banner")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .w_full()
                .min_w_0()
                .gap(px(8.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(theme::PANEL)
                .border_1()
                .border_color(theme::hairline_rgba())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .child(components::icon("info", 13.0, theme::ACCENT))
                        .child(
                            components::text(
                                theme::size::CHROME_SMALL + bump,
                                theme::BODY,
                                notice.clone(),
                            )
                            .min_w_0()
                            .truncate(),
                        ),
                )
                .child(
                    div()
                        .id("agent-chat-notice-dismiss")
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(px(20.0))
                        .rounded(px(4.0))
                        .hover(|s| s.bg(theme::RAISED))
                        .cursor_pointer()
                        .child(components::icon("x", 12.0, theme::MUTED))
                        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                            s.clear_status_notice(cx);
                        })),
                )
                .into_any_element(),
        );
    }

    None
}

fn agent_route_pill_in_snapshot(
    snapshot: &StoreSnapshot,
    agent: Option<&v1::Agent>,
    agent_id: &str,
    mission_id: &str,
) -> Option<String> {
    let pin = agent
        .and_then(|a| a.pin_ref.as_ref())
        .and_then(|r| snapshot.pins.get(&r.id))
        .or_else(|| snapshot.pins.get(agent_id))
        .or_else(|| snapshot.pins.values().find(|p| p.agent_id == agent_id));

    if let Some(pin) = pin {
        return format_route_and_account(snapshot, pin.route.as_ref(), &pin.account_key);
    }

    if let Some(event) = snapshot
        .route_events
        .values()
        .filter(|e| e.agent_id == agent_id)
        .max_by_key(|e| e.pin_generation)
    {
        return format_route_and_account(snapshot, event.to_route.as_ref(), &event.to_account_key);
    }

    let role_key = agent.map(|a| a.role_key.as_str()).unwrap_or("");
    let policy = snapshot
        .policies
        .values()
        .find(|p| matches!(&p.scope, Some(v1::fallback_policy::Scope::MissionId(m)) if m == mission_id))
        .or_else(|| {
            snapshot
                .policies
                .values()
                .find(|p| matches!(&p.scope, Some(v1::fallback_policy::Scope::RoleKey(r)) if r == role_key))
        });

    policy.and_then(|p| format_route_and_account(snapshot, p.primary.as_ref(), ""))
}

fn format_route_and_account(
    snapshot: &StoreSnapshot,
    route: Option<&v1::RouteTarget>,
    account_key: &str,
) -> Option<String> {
    let model = route.and_then(|r| {
        if !r.model_key.is_empty() {
            Some(model_display(&r.model_key))
        } else if !r.harness_key.is_empty() {
            Some(harness_display(&r.harness_key))
        } else {
            None
        }
    });
    let account = if account_key.is_empty() {
        None
    } else {
        Some(
            snapshot
                .accounts
                .get(account_key)
                .map(|a| a.label.clone())
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| account_key.to_owned()),
        )
    };
    match (model, account) {
        (Some(m), Some(a)) => Some(format!("{m} · {a}")),
        (Some(m), None) => Some(m),
        (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

fn model_display(key: &str) -> String {
    match key {
        "claude-opus" => "Claude Opus".to_owned(),
        "claude-sonnet" => "Claude Sonnet".to_owned(),
        "gpt-5" => "GPT-5".to_owned(),
        "neon" => "Neon".to_owned(),
        "qwen4-35b-a3b" => "Qwen4-35B".to_owned(),
        other => other.to_owned(),
    }
}

pub(crate) fn harness_display(key: &str) -> String {
    match key {
        "claude" => "Claude".to_owned(),
        "codex" => "Codex".to_owned(),
        "antigravity" => "Antigravity".to_owned(),
        "opencode" => "OpenCode".to_owned(),
        "local-v1" => "Local /v1".to_owned(),
        other => other.to_owned(),
    }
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
            transcript: Arc::new(map),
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
            transcript: Arc::new(map),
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
            input::format_staged_handoff_pill_summary(&staged, false),
            "Next message → Claude Opus · Max · Smart summary"
        );
        assert_eq!(
            input::format_staged_handoff_pill_summary(&staged, true),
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
