//! One transcript item of the Coordinator conversation, with its media and citation highlight.

use super::*;
use crate::views::chat_view::ChatView;

/// What every row of the conversation needs to know about its thread.
#[derive(Clone, Copy)]
pub(super) struct ThreadScope<'a> {
    pub(super) session: &'a DesktopSession,
    pub(super) root_id: &'a str,
    pub(super) thread_id: &'a str,
    pub(super) bump: f32,
}

impl<'a> ThreadScope<'a> {
    /// `view` keeps the selection and the sideways scroll of code.
    pub(super) fn turns(&self, view: &'a Entity<ChatView>) -> TurnScope<'a> {
        TurnScope {
            target: None,
            agent: None,
            thread_id: self.thread_id,
            window_id: self.session.main_window_id,
            view: Some(view),
        }
    }
}

pub(super) fn item_time(item: &v1::TranscriptItem) -> String {
    agent_chat::format_timestamp(item.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)))
}

fn render_item_body(
    scope: ThreadScope<'_>,
    view: &Entity<ChatView>,
    item: &v1::TranscriptItem,
    key: &str,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    use v1::transcript_item::Body;
    let ThreadScope {
        session,
        root_id,
        bump,
        ..
    } = scope;
    let time = item_time(item);
    Some(match item.body.as_ref()? {
        Body::Text(seg) => message::render_text_turn(
            session,
            scope.turns(view),
            seg,
            &item.citations,
            key,
            &time,
            bump,
            cx,
        ),
        Body::Handoff(notice) => agent_chat::render_handoff_divider_concise(
            session, root_id, key, notice, &time, bump, cx,
        ),
        Body::Tool(tool) => rows::render_tool_item(tool, &time, bump),
        Body::Approval(notice) => rows::render_approval_item(session, notice, &time, key, bump, cx),
        Body::Marker(notice) => rows::render_marker_item(notice, bump),
        Body::Evidence(evidence) => rows::render_evidence_item(evidence, &time, bump),
        Body::Spawn(_) => return None,
    })
}

/// `body_override` replaces the item's own body; `None` means the item has nothing to show.
pub(super) fn render_transcript_row(
    scope: ThreadScope<'_>,
    view: &Entity<ChatView>,
    key: &str,
    item: &v1::TranscriptItem,
    body_override: Option<AnyElement>,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let ThreadScope {
        session,
        root_id,
        thread_id,
        bump,
    } = scope;
    let body = body_override.or_else(|| render_item_body(scope, view, item, key, cx));
    let attachments = if item.attachments.is_empty() {
        None
    } else {
        agent_chat::media::render_item_attachments_for_window(
            session,
            &resolve_composer_target(session, root_id),
            item,
            key,
            bump,
            session.main_window_id,
            cx,
        )
    };
    let highlighted = cx
        .try_global::<agent_chat::citations::TranscriptCitationUiState>()
        .is_some_and(|s| s.is_highlighted(thread_id, key));
    let row = match (body, attachments) {
        (Some(body), Some(attachments)) => div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap(px(6.0))
            .child(body)
            .child(attachments)
            .into_any_element(),
        (Some(el), None) | (None, Some(el)) => el,
        (None, None) => return None,
    };
    if !highlighted {
        return Some(row);
    }
    Some(
        div()
            .w_full()
            .min_w_0()
            .rounded(px(theme::radius::INPUT))
            .bg(theme::ACCENT.alpha(0.10))
            .border_1()
            .border_color(theme::ACCENT)
            .p(px(6.0))
            .child(row)
            .into_any_element(),
    )
}
