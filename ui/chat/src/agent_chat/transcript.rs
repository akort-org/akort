//! The messages of one agent chat, inline or detached.

use gpui::{Edges, Entity};

use super::*;
use crate::chat_view::registry::{self, Surface};
use crate::chat_view::{
    ChatModel, ChatRows, ChatStyle, ChatView, RowId, RowScope, follow_citation, load_ahead,
    render_search,
};
use crate::coordinator::phase;
use crate::thread_chat::row::{RowContext, RowSurface};

/// Consecutive tools or workers sit together; everything else gets the full turn gap.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RowGroup {
    Tool,
    Worker,
    Turn,
}

impl RowGroup {
    /// `None` for a row that draws nothing and for one that is not part of the conversation.
    fn at(rows: &ChatRows, position: usize) -> Option<Self> {
        let row = rows.row(position)?;
        if matches!(row.id, RowId::Outgoing(_)) {
            return Some(Self::Turn);
        }
        if rows.is_drawn_above(&row.id) {
            return None;
        }
        let item = rows.window().row(row.item?)?;
        match item.body {
            Some(v1::transcript_item::Body::Tool(_)) => Some(Self::Tool),
            Some(v1::transcript_item::Body::Spawn(_)) => Some(Self::Worker),
            Some(_) => Some(Self::Turn),
            None => (!item.attachments.is_empty()).then_some(Self::Turn),
        }
    }

    fn gap_after(self, previous: Self, turn_gap: f32) -> f32 {
        match previous {
            prev if prev == self && self != Self::Turn => GROUP_GAP,
            Self::Turn if self != Self::Turn => GROUP_GAP + 4.0,
            _ => turn_gap,
        }
    }
}

pub(super) fn row_gap(rows: &ChatRows, position: usize, style: ChatStyle) -> f32 {
    if rows.goes_on_from_above(position) {
        return 0.0;
    }
    let Some(group) = RowGroup::at(rows, position) else {
        return if position == 0 { 0.0 } else { 2.0 * GROUP_GAP };
    };
    let turn_gap = if style.compact { 14.0 } else { TURN_GAP };
    let mut above = (0..position).rev();
    match above.find_map(|position| RowGroup::at(rows, position)) {
        Some(previous) => group.gap_after(previous, turn_gap),
        None if rows.row(0).is_some_and(|first| first.id == RowId::Older) => GROUP_GAP,
        None => 0.0,
    }
}

/// What every row of the chat needs besides the session.
struct ChatScope {
    target: AgentTarget,
    view: Entity<ChatView>,
    window_id: Option<WindowId>,
    bump: f32,
}

impl ChatScope {
    fn context<'a>(
        &'a self,
        session: &'a DesktopSession,
        row: Option<&'a RowScope>,
    ) -> RowContext<'a> {
        RowContext {
            session,
            surface: RowSurface::Agent(&self.target),
            thread_id: &self.target.thread_id,
            window_id: self.window_id,
            view: &self.view,
            row,
            bump: self.bump,
        }
    }

    fn render_row(
        &self,
        session: &DesktopSession,
        scope: &RowScope,
        cx: &mut Context<DesktopSession>,
    ) -> Option<AnyElement> {
        match &scope.row.id {
            RowId::Older => Some(older_notice::render_older_row(
                session,
                &self.target.thread_id,
                scope.rows.reply_start(),
                self.bump,
                cx,
            )),
            RowId::Outgoing(request_id) => {
                let Some(message) = session.outgoing(request_id) else {
                    tracing::error!(%request_id, "a sent message left the session before its row");
                    return None;
                };
                let turns = self.context(session, None).turns();
                let row = outgoing_row::render_outgoing_row(session, message, turns, self.bump, cx);
                Some(column(div().child(row)))
            }
            RowId::Verification(agent_id) => {
                let card =
                    verification::render_verification_card(session, agent_id, self.bump, cx)?;
                Some(column(div().child(card)))
            }
            RowId::Item(key) => {
                let item = scope.rows.window().row(scope.row.item?)?;
                let context = self.context(session, Some(scope));
                let row = context.render_item(key, item, None, cx)?;
                let row = div().child(row);
                let row = row.debug_selector(|| format!("agent-chat-row-{key}"));
                Some(column(row))
            }
            RowId::Batch(_) | RowId::Worker(_) | RowId::MoreWorkers(_) | RowId::RouteSwitch(_) => {
                tracing::error!(row = ?scope.row.id, "an agent chat has no rows of this kind");
                None
            }
        }
    }
}

/// Centers a row in the reading column.
fn column(row: gpui::Div) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .justify_center()
        .child(row.w_full().max_w(px(CONTENT_MAX_W)).min_w_0())
        .into_any_element()
}

pub(super) fn render_transcript(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    compact: bool,
    bump: f32,
    window_id: Option<WindowId>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let pad_x = px(if compact { 12.0 } else { 18.0 });
    let pad_y = px(if compact { 8.0 } else { 20.0 });
    let style = ChatStyle {
        bump,
        compact,
        padding: Edges {
            top: pad_y,
            right: pad_x,
            bottom: pad_y,
            left: pad_x,
        },
    };
    let mut model = ChatModel::of(&session.snapshot, &target.thread_id, style);
    model.outgoing = session
        .outgoing_in(&target.thread_id)
        .map(|message| SharedString::from(message.request_id.clone()))
        .collect();
    model.verification = verification::has_card(&session.snapshot, &target.agent_id)
        .then(|| SharedString::from(target.agent_id.clone()));

    let surface = match presentation {
        AgentPresentation::Inline => Surface::InlineAgent,
        AgentPresentation::Detached => Surface::Popout,
    };
    let view = registry::open(surface, window_id, &target.thread_id, row_gap, cx);
    let tail = view.update(cx, |view, _| view.sync(&model));
    let has_jumped = follow_citation(session, &target.thread_id, &view, cx);

    let is_empty = model.window.is_empty() && model.outgoing.is_empty() && !model.shows_older();
    let failure = session.transcript_failure(&target.thread_id);
    let content = if let Some(reason) = failure.as_deref().filter(|_| is_empty) {
        phase::render_failed(reason, cx)
    } else if is_empty {
        div()
            .size_full()
            .flex()
            .justify_center()
            .pt(pad_y)
            .px(pad_x)
            .debug_selector(|| "agent-chat-empty".to_owned())
            .child(components::empty_state(
                "messages-square",
                "No messages yet",
                "Send a message below to start this conversation.",
            ))
            .into_any_element()
    } else {
        let scope = ChatScope {
            target: target.clone(),
            view: view.clone(),
            window_id,
            bump,
        };
        let entity = cx.entity();
        let rows = view.read(cx).render_rows(move |row, _, cx| {
            entity.update(cx, |session, cx| scope.render_row(session, &row, cx))
        });
        rows.into_any_element()
    };

    let outdated = failure
        .filter(|_| !is_empty)
        .map(|reason| phase::render_outdated_marker(&reason, bump, cx));
    let load_ahead = load_ahead(&target.thread_id, &view, cx);
    let search = render_search(&view, bump, cx);
    let jump_view = view.clone();
    let pill = (!is_empty && !has_jumped && !tail.is_at_end).then(|| {
        render_new_messages_pill(
            &format!("agent-chat:{}", target.thread_id),
            tail.unread,
            bump,
            move |cx| jump_view.read(cx).scroll_to_end(),
            cx,
        )
    });
    div()
        .id("agent-chat-transcript")
        .debug_selector(|| "agent-chat-transcript".to_owned())
        .relative()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .w_full()
        .overflow_hidden()
        .bg(theme::BG)
        // Before the rows, so that it hears of a mouse button after them.
        .child(selectable_text::track_drag(view.clone()))
        .child(on_screen::keep_on_screen(view, surface, window_id))
        .child(content)
        .child(load_ahead)
        .children(outdated)
        .children(pill)
        .children(search)
        .into_any_element()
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
