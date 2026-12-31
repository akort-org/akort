//! What a card says about an answer that is on its way, in doubt, refused or settled.

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use akort_ui_kit::components;
use akort_ui_kit::theme;
use akort_ui_session::session::{AnswerNotice, DesktopSession};

/// Stands in for a request's actions while its answer may still take effect.
#[doc(hidden)]
pub fn answering_actions(
    session: &DesktopSession,
    req_id: &str,
    id: String,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    let mut actions = Vec::new();
    if session.can_check_again(req_id) {
        let id = format!("request-check-again-{req_id}");
        let req_id = req_id.to_owned();
        let check = components::secondary_button(SharedString::from(id.clone()), "Check again")
            .debug_selector(move || id)
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                s.check_answer_again(&req_id, cx);
            }));
        actions.push(check.into_any_element());
    }
    actions.push(sending_button(session, req_id, id).into_any_element());
    actions
}

fn sending_button(session: &DesktopSession, req_id: &str, id: String) -> Stateful<Div> {
    let label = match session.answer_notice(req_id) {
        Some(AnswerNotice::NoReply) => "Waiting for a reply",
        _ => "Sending…",
    };
    components::disabled_cta(
        SharedString::from(id.clone()),
        label,
        "Another answer can't be sent until this one is settled",
    )
    .debug_selector(move || id)
}

#[doc(hidden)]
pub fn send_again_button(req_id: &str, cx: &mut Context<DesktopSession>) -> Stateful<Div> {
    let id = format!("request-send-again-{req_id}");
    let req_id = req_id.to_owned();
    components::secondary_button(SharedString::from(id.clone()), "Send again")
        .debug_selector(move || id)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.send_answer_again(&req_id, cx);
        }))
}

#[doc(hidden)]
pub fn render_answer_notice(
    session: &DesktopSession,
    req_id: &str,
    bump: f32,
) -> Option<AnyElement> {
    let (kind, color, text) = match session.answer_notice(req_id)? {
        AnswerNotice::NoReply => (
            "request-no-reply",
            theme::BODY,
            "No reply yet. Your answer may already have gone through.".to_owned(),
        ),
        AnswerNotice::StillOpen(sent) => (
            "request-still-open",
            theme::BODY,
            format!("“{sent}” got no reply, and this request is still open."),
        ),
        AnswerNotice::Refused(reason) => (
            "request-error",
            theme::DANGER,
            format!("Your answer wasn't accepted — {reason}"),
        ),
    };
    let selector = format!("{kind}-{req_id}");
    Some(
        components::text(theme::size::CHROME_SMALL + bump, color, text)
            .debug_selector(move || selector)
            .into_any_element(),
    )
}

/// Settled requests whose answer was in doubt; each stays until dismissed.
#[doc(hidden)]
pub fn render_answer_outcomes(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    let scope = session.needs_scope();
    session
        .answer_outcomes()
        .into_iter()
        .filter(|(req_id, _)| session.request_id_in_scope(req_id, &scope))
        .map(|(req_id, outcome)| {
            let selector = format!("request-outcome-{req_id}");
            let id = req_id.to_owned();
            components::card()
                .debug_selector(move || selector)
                .flex_none()
                .flex_row()
                .items_center()
                .px(px(16.0))
                .py(px(10.0))
                .gap(px(12.0))
                .child(components::icon("circle-check", 14.0, theme::MUTED))
                .child(
                    components::title(theme::size::NODE_TITLE + bump, outcome.label.clone())
                        .flex_none(),
                )
                .child(
                    div().flex_1().min_w_0().truncate().child(
                        components::text(
                            theme::size::NODE_TITLE + bump,
                            theme::MUTED,
                            outcome.question.clone().unwrap_or_default(),
                        )
                        .truncate(),
                    ),
                )
                .child(
                    components::ghost_button(
                        SharedString::from(format!("request-outcome-dismiss-{req_id}")),
                        "Dismiss",
                    )
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.dismiss_answer_outcome(&id, cx);
                    })),
                )
                .into_any_element()
        })
        .collect()
}
