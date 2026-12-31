//! One conversation turn, shared by the Coordinator and every agent chat.

use gpui::{Div, Entity};

use super::copy_button::CopyButton;
use super::*;
use crate::chat_view::{ChatView, RowScope};
use akort_ui_kit::theme::radius;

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

const AVATAR_SIZE: f32 = 28.0;
const AVATAR_GAP: f32 = 12.0;
#[doc(hidden)]
pub const TURN_GAP: f32 = 22.0;
#[doc(hidden)]
pub const GROUP_GAP: f32 = 8.0;
const BODY_SIZE: f32 = 14.0;
const BODY_LINE_HEIGHT: f32 = 21.7;

/// Aligns cards and rows with the message text column.
pub(crate) fn inset(content: impl IntoElement) -> AnyElement {
    div()
        .w_full()
        .min_w_0()
        .pl(px(AVATAR_SIZE + AVATAR_GAP))
        .child(content)
        .into_any_element()
}

fn avatar(identity: &AuthorIdentity<'_>) -> Div {
    let base = div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(AVATAR_SIZE))
        .border_1()
        .border_color(theme::CARD_EDGE);
    match identity {
        AuthorIdentity::Owner => base
            .rounded_full()
            .bg(theme::RAISED)
            .child(components::icon("user-round", 14.0, theme::BODY)),
        AuthorIdentity::Coordinator(_) => base
            .rounded_full()
            .bg(theme::STATUS_PURPLE)
            .border_color(theme::ACCENT.alpha(0.35))
            .child(components::icon("orbit", 15.0, theme::ACCENT)),
        AuthorIdentity::Agent { role_key, .. } => base
            .rounded(px(radius::BTN))
            .bg(theme::TILE)
            .child(components::icon(
                theme::role_icon_name(role_key),
                14.0,
                theme::BODY,
            )),
        AuthorIdentity::System(_) => base
            .rounded(px(radius::BTN))
            .bg(theme::TILE)
            .child(components::icon("info", 14.0, theme::MUTED)),
    }
}

fn body_color(identity: &AuthorIdentity<'_>) -> theme::Token {
    match identity {
        AuthorIdentity::Owner => theme::INK,
        AuthorIdentity::Coordinator(_) | AuthorIdentity::Agent { .. } => theme::BODY,
        AuthorIdentity::System(_) => theme::MUTED,
    }
}

/// Timestamps read as quiet metadata, never as code.
pub(crate) fn time_label(time: &str, bump: f32) -> Option<Div> {
    (!time.is_empty()).then(|| {
        components::text(
            theme::size::CHROME_SMALL + bump,
            theme::TERTIARY,
            time.to_owned(),
        )
        .flex_none()
        .whitespace_nowrap()
    })
}

#[derive(Default)]
pub(crate) struct TurnExtras {
    pub(crate) quote_pill: Option<AnyElement>,
    pub(crate) copy: Option<AnyElement>,
    pub(crate) citations: Option<AnyElement>,
    pub(crate) footer: Option<AnyElement>,
}

pub(crate) fn render_turn(
    identity: &AuthorIdentity<'_>,
    time: &str,
    body: AnyElement,
    extras: TurnExtras,
    bump: f32,
) -> AnyElement {
    let name = match identity {
        AuthorIdentity::Owner => "You",
        AuthorIdentity::Coordinator(name) | AuthorIdentity::System(name) => name,
        AuthorIdentity::Agent { title, .. } => title,
    };
    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .min_w_0()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .min_w_0()
                .gap(px(8.0))
                .child(
                    components::title(theme::size::NODE_TITLE + bump, name.to_owned())
                        .min_w_0()
                        .truncate(),
                )
                .children(time_label(time, bump)),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .children(extras.quote_pill)
                .children(extras.copy),
        );

    div()
        .flex()
        .flex_row()
        .items_start()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .gap(px(AVATAR_GAP))
        .child(avatar(identity))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .overflow_hidden()
                .gap(px(4.0))
                .child(header)
                .children(extras.citations)
                .child(body)
                .children(extras.footer),
        )
        .into_any_element()
}

pub(crate) fn render_plain_turn(
    identity: &AuthorIdentity<'_>,
    time: &str,
    body: &str,
    footer: Option<AnyElement>,
    bump: f32,
) -> AnyElement {
    let body = div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .text_size(px(BODY_SIZE + bump))
        .line_height(px(BODY_LINE_HEIGHT + bump))
        .text_color(body_color(identity))
        .child(body.to_owned())
        .into_any_element();
    let extras = TurnExtras {
        footer,
        ..TurnExtras::default()
    };
    render_turn(identity, time, body, extras, bump)
}

/// Where a text turn is shown; `target` is absent in the Coordinator conversation.
#[derive(Clone, Copy)]
pub(crate) struct TurnScope<'a> {
    pub(crate) target: Option<&'a AgentTarget>,
    pub(crate) agent: Option<&'a v1::Agent>,
    pub(crate) thread_id: &'a str,
    pub(crate) window_id: Option<WindowId>,
    /// The conversation that keeps the selection and the sideways scroll of code.
    pub(crate) view: &'a Entity<ChatView>,
    /// The row of the conversation; `None` for a turn that is drawn outside of its rows.
    pub(crate) row: Option<&'a RowScope>,
}

/// More of the text right above, in line with it. The quote pill lies over it, so that nothing moves.
fn render_continued_turn(body: AnyElement, extras: TurnExtras) -> AnyElement {
    let pill = extras.quote_pill.map(|pill| {
        div()
            .absolute()
            .top_0()
            .right_0()
            .occlude()
            .debug_selector(|| "continued-quote-pill".to_owned())
            .child(pill)
    });
    let turn = div()
        .relative()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .children(extras.citations)
        .child(body)
        .children(extras.footer)
        .children(pill);
    inset(turn)
}

/// `None` for a row that shows nothing: an earlier one draws its text, or it is held back.
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_text_turn(
    session: &DesktopSession,
    scope: TurnScope<'_>,
    seg: &v1::TextSegment,
    item_citations: &[v1::MessageCitation],
    item_key: &str,
    time: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let TurnScope {
        target,
        agent,
        thread_id,
        window_id,
        view,
        row,
    } = scope;
    let replies = row.map(|row| row.rows.replies());
    let text = match &replies {
        Some(replies) if replies.is_drawn_above(item_key) => return None,
        Some(replies) => replies.body(item_key, &seg.text)?,
        None => (&seg.text).into(),
    };
    let goes_on = row.is_some_and(|row| row.goes_on);
    let identity = resolve_text_author(session, target, agent, seg);
    let is_reply = !matches!(identity, AuthorIdentity::Owner);
    let color = body_color(&identity);

    let show_quote_pill = is_reply
        && view.read(cx).selection().is_some_and(|a| {
            a.thread_id == thread_id && a.source_item_id == item_key && a.selected_range().is_some()
        });
    let quote_pill = show_quote_pill.then(|| {
        let prefix = if target.is_some() {
            "quote-pill"
        } else {
            "coord-quote-pill"
        };
        selectable_text::render_floating_quote_pill(
            SharedString::from(format!("{prefix}-{thread_id}-{item_key}")),
            Some(QUOTE_SHORTCUT_HINT),
            move |_, window, cx| {
                quote_active_assistant_selection(window, cx);
            },
        )
        .into_any_element()
    });
    let citations =
        citations::render_message_citations(thread_id, item_key, item_citations, view, cx)
            .map(IntoElement::into_any_element);

    let message_key = format!("{thread_id}:{}:{item_key}", seg.author_id);
    let body_row = rich_text::BodyRow {
        view,
        thread_id,
        item_key,
    };
    let is_in_reply = replies.as_ref().is_some_and(|r| r.part(item_key).is_some());
    let has_words = text.goes_on || !seg.text.trim().is_empty();
    let copy = (has_words && !goes_on).then(|| {
        let id = format!("copy-message-{message_key}");
        let button = if is_in_reply {
            let (view, item) = (view.clone(), item_key.to_owned());
            let whole_reply = move |cx: &App| view.read(cx).rows().reply_source(&item);
            CopyButton::looking_up(id, whole_reply, bump)
        } else {
            let source = rich_text::message_source(&message_key, &seg.text, cx);
            CopyButton::new(id, source, bump)
        };
        button.into_any_element()
    });
    let body = rich_text::render_body_in_row(
        session,
        target,
        &message_key,
        body_row,
        text,
        color,
        bump,
        window_id,
        cx,
    );
    let extras = TurnExtras {
        quote_pill,
        copy,
        citations,
        footer: None,
    };
    Some(if goes_on {
        render_continued_turn(body, extras)
    } else {
        render_turn(&identity, time, body, extras, bump)
    })
}
