//! A sent message before its host row is loaded: the same turn, with a line that says how far it is.

use super::scroll::TranscriptScrollState;
use super::*;
use crate::session::{OutgoingMessage, OutgoingPhase};
use crate::views::chat_view::registry;

/// Rows of the messages `scope`'s thread sent and the host has not shown yet, in send order.
pub(crate) fn render_outgoing_rows(
    session: &DesktopSession,
    scope: TurnScope<'_>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    session
        .outgoing_in(scope.thread_id)
        .map(|message| render_outgoing_row(session, message, scope, bump, cx))
        .collect()
}

pub(crate) fn render_outgoing_row(
    session: &DesktopSession,
    message: &OutgoingMessage,
    scope: TurnScope<'_>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let key = format!("outgoing-{}", message.request_id);
    let turn = v1::TextSegment {
        author_id: session.store.scope().principal_id.clone(),
        text: message.body.clone(),
        author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32),
        ..Default::default()
    };
    let time = format_timestamp(Some((message.created_at, 0)));
    let body = message::render_text_turn(
        session,
        scope,
        &turn,
        &message.citations,
        &key,
        &time,
        bump,
        cx,
    );
    let files = (!message.attachments.is_empty()).then(|| {
        let names: Vec<&str> = message
            .attachments
            .iter()
            .map(|a| a.name.as_str())
            .collect();
        message::inset(small_text(bump, theme::MUTED, names.join(", ")).truncate())
    });
    div()
        .id(SharedString::from(key.clone()))
        .debug_selector(|| key)
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .gap(px(4.0))
        .child(body)
        .children(files)
        .child(message::inset(render_status(session, message, bump, cx)))
        .into_any_element()
}

fn small_text(bump: f32, color: theme::Token, text: impl Into<SharedString>) -> gpui::Div {
    components::text(theme::size::CHROME_SMALL + bump, color, text)
}

fn render_status(
    session: &DesktopSession,
    message: &OutgoingMessage,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let reason = match session.outgoing_phase(message, cx) {
        OutgoingPhase::Sending => return small_text(bump, theme::TERTIARY, "Sending…"),
        OutgoingPhase::AwaitingReply => return small_text(bump, theme::MUTED, "No reply yet"),
        OutgoingPhase::Sent => return small_text(bump, theme::TERTIARY, "Sent"),
        OutgoingPhase::Failed(reason) => reason,
    };
    let (put_back, dismiss) = (message.request_id.clone(), message.request_id.clone());
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .min_w_0()
        .gap(px(6.0))
        .child(small_text(bump, theme::DANGER, format!("Not sent: {reason}")).min_w_0())
        .child(
            components::ghost_button(
                SharedString::from(format!("outgoing-put-back-{put_back}")),
                "Put back",
            )
            .debug_selector(|| "outgoing-put-back".to_owned())
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.put_back_outgoing(&put_back, cx);
            })),
        )
        .child(
            components::ghost_button(
                SharedString::from(format!("outgoing-dismiss-{dismiss}")),
                "Dismiss",
            )
            .debug_selector(|| "outgoing-dismiss".to_owned())
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.dismiss_outgoing(&dismiss, cx);
            })),
        )
}

/// Scrolls the open conversations of `thread_id` to their end at the next layout.
pub(crate) fn show_latest(thread_id: &str, cx: &mut App) {
    for view in registry::views_of(thread_id, cx) {
        view.read(cx).scroll_to_end();
    }
    if !cx.has_global::<TranscriptScrollState>() {
        return;
    }
    let entries = &mut cx.global_mut::<TranscriptScrollState>().entries;
    if let Some(entry) = entries.get_mut(&format!("coordinator:{thread_id}")) {
        entry.jump_to_end = true;
    }
}
