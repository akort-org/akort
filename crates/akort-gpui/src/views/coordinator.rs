//! Coordinator 24/7 surface: 32px jump strip, virtualised conversation, and multi-line composer.

mod batches;
mod composer;
mod demo;
mod jump_strip;
mod live;
mod phase;
mod queue;
mod timeline;
mod transcript_row;
mod workers;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use akort_client::StoreSnapshot;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, EntityId, FocusHandle, Focusable as _,
    FontWeight, Global, InteractiveElement, IntoElement, KeyDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, div, px,
};

use crate::components;
use crate::layout::{LayoutMode, LayoutRects, Rect};
use crate::session::{AgentTarget, DesktopSession, PanelTab, resolve_agent_route_view};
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
use queue::{QueueEditing, render_queue_section};
use transcript_row::ThreadScope;
use workers::{render_spawn_card, render_worker_group};

const EXPANDED_WAVE_LIMIT: usize = 8;
/// Inner side padding of the reading column.
const READING_PAD: f32 = 16.0;
/// Worker cards belong to the turn above them.
const CARDS_AFTER_TURN: f32 = 12.0;
const COLUMN_PAD_TOP: f32 = 16.0;
const COLUMN_PAD_BOTTOM: f32 = 20.0;
const NEEDS_YOU_STRIP_H: f32 = 32.0;
const NO_ERRORS_COPY: &str = "No errors or handoffs recorded in this thread.";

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
    pub(crate) editing_queue_item: Option<QueueEditing>,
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
    subscriptions: HashMap<String, (EntityId, String, Subscription)>,
    last_synced_drafts: HashMap<String, String>,
    queue_edit_subs: HashMap<String, (EntityId, Subscription)>,
    editing_queue_fallback: Option<QueueEditing>,
}

impl Global for CoordinatorComposerState {}

/// Empties the mounted inputs of a thread whose sent `draft` was just cleared.
pub(crate) fn clear_coordinator_inputs(thread_id: &str, draft: &str, cx: &mut App) {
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
    let (_, expected_body) = agent_chat::draft_quotes::split_draft(draft);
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

pub fn resolve_composer_target(session: &DesktopSession, root_id: &str) -> AgentTarget {
    let target_agent_id = session
        .coordinator_agent_id()
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| root_id.to_owned());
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
    #[cfg(test)]
    crate::views::scale_counters::rendered(crate::views::scale_counters::Region::Chat);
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

    let root_id = session.coordinator_agent_id().unwrap_or_default();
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
    let root_id = session.coordinator_agent_id().unwrap_or_default();
    let scope = ThreadScope {
        session,
        root_id: &root_id,
        thread_id,
        bump: layout.type_bump,
    };
    let conversation = if demo::is_demo_thread(session, thread_id) {
        demo::render_demo_conversation(scope, jump_filter, expanded_waves, ui, cx)
    } else {
        live::render_live_conversation(scope, jump_filter, cx)
    };
    div()
        .relative()
        .flex_1()
        .min_w_0()
        .w_full()
        .h_full()
        .overflow_hidden()
        .child(conversation)
        .into_any_element()
}

#[cfg(test)]
mod tests;
