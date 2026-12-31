//! The row above the oldest loaded message, which loads the ones before it.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Role, SharedString, div, px};

use crate::chat_view::ReplyStart;
use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;
use akort_ui_session::session::older_pages::{OlderStatus, OlderTrigger};

/// The same in every state, so that the messages below stay where they are.
const HEIGHT: f32 = 28.0;

fn say(text: &'static str, bump: f32) -> gpui::Div {
    components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, text)
}

fn load_button(
    id: &'static str,
    label: &'static str,
    thread_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> impl IntoElement + use<> {
    let thread_id = thread_id.to_owned();
    components::ghost_button(id, label)
        .debug_selector(move || id.to_owned())
        .role(Role::Button)
        .aria_label(label)
        .h_full()
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .on_click(cx.listener(move |session, _, _, cx| {
            session.request_older(&thread_id, OlderTrigger::Button, cx);
        }))
}

/// Says why a reply is shown as plain source, and offers the page before it when there is one.
fn render_missing_start(
    row: gpui::Div,
    status: &OlderStatus,
    thread_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let notice = "The start of this reply is not loaded";
    let notice = match status {
        OlderStatus::Failed(reason) => format!("{notice}: {reason}").into(),
        _ => SharedString::from(notice),
    };
    let can_load = matches!(status, OlderStatus::More | OlderStatus::Failed(_));
    row.child(
        components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, notice)
            .min_w_0()
            .truncate()
            .debug_selector(|| "reply-start-missing".to_owned()),
    )
    .children(
        can_load.then(|| load_button("older-messages-load", "Load more", thread_id, bump, cx)),
    )
}

/// Offers the page before the thread's oldest loaded message, or says how its load goes.
pub(crate) fn render_older_row(
    session: &DesktopSession,
    thread_id: &str,
    start: ReplyStart,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let row = div()
        .debug_selector(|| "older-messages".to_owned())
        .flex_none()
        .h(px(HEIGHT + bump))
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(6.0));
    let status = session.older_status(thread_id);
    let row = match status {
        _ if start == ReplyStart::Awaited && status != OlderStatus::Waiting => row
            .child(components::icon("loader", 12.0, theme::TERTIARY))
            .child(
                say("Loading the start of this reply", bump)
                    .debug_selector(|| "reply-start-loading".to_owned()),
            ),
        _ if start == ReplyStart::Missing
            && !matches!(status, OlderStatus::Loading | OlderStatus::Waiting) =>
        {
            render_missing_start(row, &status, thread_id, bump, cx)
        }
        OlderStatus::More => row.child(load_button(
            "older-messages-load",
            "Load older messages",
            thread_id,
            bump,
            cx,
        )),
        OlderStatus::Loading => row
            .child(components::icon("loader", 12.0, theme::TERTIARY))
            .child(
                say("Loading older messages…", bump)
                    .debug_selector(|| "older-messages-loading".to_owned()),
            ),
        OlderStatus::Waiting => row
            .child(
                say("Older messages load once this thread is ready", bump)
                    .debug_selector(|| "older-messages-waiting".to_owned()),
            )
            .child(load_button(
                "older-messages-retry",
                "Retry",
                thread_id,
                bump,
                cx,
            )),
        OlderStatus::Failed(reason) => row
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::DANGER,
                    SharedString::from(format!("Couldn't load older messages: {reason}")),
                )
                .min_w_0()
                .truncate()
                .debug_selector(|| "older-messages-failed".to_owned()),
            )
            .child(load_button(
                "older-messages-retry",
                "Retry",
                thread_id,
                bump,
                cx,
            )),
        // The conversation has no such row then, except in the frame that learns of it.
        OlderStatus::Start | OlderStatus::Unknown => row,
    };
    row.into_any_element()
}

#[cfg(test)]
#[path = "older_notice_tests.rs"]
mod tests;
