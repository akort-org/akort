//! The messages of one agent chat, inline or detached.

use super::scroll::items_added_while_reading;
use super::window::*;
use super::*;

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
pub(super) fn render_transcript(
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
            view: None,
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
                view: None,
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
        Some(v1::transcript_item::Body::Spawn(notice)) => Some(rows::render_spawn_item(
            session, notice, &item_key, bump, cx,
        )),
        Some(v1::transcript_item::Body::Approval(notice)) => Some(rows::render_approval_item(
            session, notice, &time, &item_key, bump, cx,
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
