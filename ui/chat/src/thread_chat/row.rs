//! One transcript item with its media and citation highlight.

use std::borrow::Cow;

use gpui::{AnyElement, Context, Entity, WindowId, div, prelude::*, px};

use crate::agent_chat::citations::TranscriptCitationUiState;
use crate::agent_chat::message::{self, TurnScope};
use crate::agent_chat::{self, media, rows, tool_detail};
use crate::chat_view::{ChatView, RowScope};
use crate::coordinator::resolve_composer_target;
use crate::v1::{self, transcript_item::Body};
use akort_ui_kit::theme;
use akort_ui_session::session::{AgentTarget, DesktopSession};

/// Whose conversation shows the item.
#[derive(Clone, Copy)]
pub(crate) enum RowSurface<'a> {
    Agent(&'a AgentTarget),
    /// By its root agent. The timeline draws the workers, so a spawn notice has no body here.
    Coordinator(&'a str),
}

/// What every transcript row needs to know about its conversation.
#[derive(Clone, Copy)]
pub(crate) struct RowContext<'a> {
    pub(crate) session: &'a DesktopSession,
    pub(crate) surface: RowSurface<'a>,
    pub(crate) thread_id: &'a str,
    pub(crate) window_id: Option<WindowId>,
    /// Keeps the selection and the sideways scroll of code.
    pub(crate) view: &'a Entity<ChatView>,
    /// `None` for an item that is drawn outside of the conversation's rows.
    pub(crate) row: Option<&'a RowScope>,
    pub(crate) bump: f32,
}

pub(crate) fn item_time(item: &v1::TranscriptItem) -> String {
    agent_chat::format_timestamp(item.occurred_at.as_ref().map(|t| (t.seconds, t.nanos)))
}

impl<'a> RowContext<'a> {
    pub(crate) fn turns(&self) -> TurnScope<'a> {
        let target = match self.surface {
            RowSurface::Agent(target) => Some(target),
            RowSurface::Coordinator(_) => None,
        };
        TurnScope {
            target,
            agent: target.and_then(|target| self.session.agent(&target.agent_id)),
            thread_id: self.thread_id,
            window_id: self.window_id,
            view: self.view,
            row: self.row,
        }
    }

    /// The agent whose thread the items belong to.
    pub(crate) fn target(&self) -> Cow<'a, AgentTarget> {
        match self.surface {
            RowSurface::Agent(target) => Cow::Borrowed(target),
            RowSurface::Coordinator(id) => Cow::Owned(resolve_composer_target(self.session, id)),
        }
    }

    /// `body_override` replaces the item's own body; `None` means the item has nothing to show.
    pub(crate) fn render_item(
        &self,
        key: &str,
        item: &v1::TranscriptItem,
        body_override: Option<AnyElement>,
        cx: &mut Context<DesktopSession>,
    ) -> Option<AnyElement> {
        let body = body_override.or_else(|| self.render_body(key, item, cx));
        let row = match (body, self.render_attachments(key, item, cx)) {
            (Some(body), Some(attachments)) => div()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap(px(6.0))
                .child(body)
                .child(attachments)
                .into_any_element(),
            (body, attachments) => body.or(attachments)?,
        };
        let highlighted = cx
            .try_global::<TranscriptCitationUiState>()
            .is_some_and(|ui| ui.is_highlighted(self.thread_id, key));
        if !highlighted {
            return Some(row);
        }
        let boxed = div()
            .w_full()
            .min_w_0()
            .rounded(px(theme::radius::INPUT))
            .bg(theme::ACCENT.alpha(0.10))
            .border_1()
            .border_color(theme::ACCENT)
            .p(px(6.0));
        Some(boxed.child(row).into_any_element())
    }

    fn render_body(
        &self,
        key: &str,
        item: &v1::TranscriptItem,
        cx: &mut Context<DesktopSession>,
    ) -> Option<AnyElement> {
        let (session, bump) = (self.session, self.bump);
        let time = item_time(item);
        Some(match item.body.as_ref()? {
            Body::Text(seg) => message::render_text_turn(
                session,
                self.turns(),
                seg,
                &item.citations,
                key,
                &time,
                bump,
                cx,
            )?,
            Body::Tool(tool) => rows::render_tool_item(self, key, item, tool, &time, cx),
            Body::Spawn(notice) => match self.surface {
                RowSurface::Agent(_) => {
                    rows::render_spawn_item(session, notice, key, bump, self.window_id, cx)
                }
                RowSurface::Coordinator(_) => return None,
            },
            Body::Approval(notice) => {
                rows::render_approval_item(session, notice, &time, key, bump, cx)
            }
            Body::Marker(notice) => rows::render_marker_item(notice, bump),
            Body::Evidence(evidence) => rows::render_evidence_item(evidence, &time, bump),
            Body::Handoff(notice) => match self.surface {
                RowSurface::Agent(AgentTarget { agent_id: id, .. }) => {
                    agent_chat::render_handoff_divider(session, id, key, notice, &time, bump, cx)
                }
                RowSurface::Coordinator(root_id) => agent_chat::render_handoff_divider_concise(
                    session, root_id, key, notice, &time, bump, cx,
                ),
            },
        })
    }

    fn render_attachments(
        &self,
        key: &str,
        item: &v1::TranscriptItem,
        cx: &mut Context<DesktopSession>,
    ) -> Option<AnyElement> {
        let item = tool_detail::without_output(item);
        // Most rows have none, and the Coordinator's target takes lookups.
        if item.attachments.is_empty() {
            return None;
        }
        media::render_item_attachments_for_window(
            self.session,
            &self.target(),
            &item,
            key,
            self.bump,
            self.window_id,
            cx,
        )
    }
}

#[cfg(test)]
#[path = "row_tests.rs"]
mod tests;
