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
mod scroll;
pub mod selectable_text;
mod transcript;
mod verification;
mod window;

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
pub(crate) use scroll::{
    jump_transcript_to_bottom, render_new_messages_pill, sync_transcript_scroll,
};
pub(crate) use transcript::format_timestamp;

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
use transcript::render_transcript;
use window::cached_thread_transcript_keys;

const CONTENT_MAX_W: f32 = 760.0;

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

#[cfg(test)]
mod tests;
