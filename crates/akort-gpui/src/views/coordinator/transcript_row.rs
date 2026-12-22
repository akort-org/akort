//! One transcript item of the Coordinator conversation, with its media and citation highlight.

use super::live_index::LiveRow;
use super::*;

/// What every row of the conversation needs to know about its thread.
#[derive(Clone, Copy)]
pub(super) struct ThreadScope<'a> {
    pub(super) session: &'a DesktopSession,
    pub(super) root_id: &'a str,
    pub(super) thread_id: &'a str,
    pub(super) bump: f32,
}

/// The citation jump consumed by this frame and the row it resolved to.
#[derive(Default)]
pub(super) struct CitationJump {
    pending: Option<String>,
    resolved: Option<String>,
}

impl CitationJump {
    pub(super) fn take(thread_id: &str, cx: &mut Context<DesktopSession>) -> Self {
        let pending = if cx.has_global::<agent_chat::citations::TranscriptCitationUiState>() {
            cx.global_mut::<agent_chat::citations::TranscriptCitationUiState>()
                .take_pending_jump(thread_id)
        } else {
            None
        };
        Self {
            pending,
            resolved: None,
        }
    }

    /// Position of the row the jump names; `finish` then highlights it.
    pub(super) fn resolve_in(
        &mut self,
        rows: &[LiveRow],
        snapshot: &StoreSnapshot,
    ) -> Option<usize> {
        let pending = self.pending.as_deref()?;
        rows.iter().enumerate().find_map(|(position, row)| {
            let LiveRow::Entry(CoordinatorTimelineEntry::Transcript { key }) = row else {
                return None;
            };
            let id = item_id(snapshot.transcript.get(key)?, key);
            (pending == id || pending == key).then(|| {
                self.resolved = Some(id.to_owned());
                position
            })
        })
    }

    pub(super) fn finish(self, thread_id: &str, cx: &mut Context<DesktopSession>) {
        if let Some(item_id) = self.resolved {
            cx.default_global::<agent_chat::citations::TranscriptCitationUiState>()
                .mark_highlighted(thread_id, &item_id);
            agent_chat::citations::schedule_highlight_expiry_refresh(cx);
        }
    }
}

fn item_id<'a>(item: &'a v1::TranscriptItem, key: &'a str) -> &'a str {
    item.r#ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(key)
}

pub(super) fn item_time(item: &v1::TranscriptItem) -> String {
    agent_chat::format_timestamp(item.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)))
}

fn render_item_body(
    scope: ThreadScope<'_>,
    item: &v1::TranscriptItem,
    item_key: &str,
    _idx: usize,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    use v1::transcript_item::Body;
    let ThreadScope {
        session,
        root_id,
        thread_id,
        bump,
    } = scope;
    let time = item_time(item);
    Some(match item.body.as_ref()? {
        Body::Text(seg) => message::render_text_turn(
            session,
            TurnScope {
                target: None,
                agent: None,
                thread_id,
                window_id: session.main_window_id,
                view: None,
            },
            seg,
            &item.citations,
            item_key,
            &time,
            bump,
            cx,
        ),
        Body::Handoff(notice) => agent_chat::render_handoff_divider_concise(
            session, root_id, item_key, notice, &time, bump, cx,
        ),
        Body::Tool(tool) => rows::render_tool_item(tool, &time, bump),
        Body::Approval(notice) => {
            rows::render_approval_item(session, notice, &time, item_key, bump, cx)
        }
        Body::Marker(notice) => rows::render_marker_item(notice, bump),
        Body::Evidence(evidence) => rows::render_evidence_item(evidence, &time, bump),
        Body::Spawn(_) => return None,
    })
}

/// `body_override` replaces the item's own body; `None` means the item has nothing to show.
pub(super) fn render_transcript_row(
    scope: ThreadScope<'_>,
    key: &str,
    idx: usize,
    body_override: Option<AnyElement>,
    jump: &mut CitationJump,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let ThreadScope {
        session,
        root_id,
        thread_id,
        bump,
    } = scope;
    let item = session.snapshot.transcript.get(key)?;
    let item_key = item_id(item, key);
    let body = body_override.or_else(|| render_item_body(scope, item, item_key, idx, cx));
    let attachments = if item.attachments.is_empty() {
        None
    } else {
        agent_chat::media::render_item_attachments_for_window(
            session,
            &resolve_composer_target(session, root_id),
            item,
            item_key,
            bump,
            session.main_window_id,
            cx,
        )
    };
    let is_jump_target = jump
        .pending
        .as_deref()
        .is_some_and(|src| src == item_key || src == key);
    if is_jump_target {
        jump.resolved = Some(item_key.to_owned());
    }
    let highlighted = is_jump_target
        || cx
            .try_global::<agent_chat::citations::TranscriptCitationUiState>()
            .is_some_and(|s| s.is_highlighted(thread_id, item_key));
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
