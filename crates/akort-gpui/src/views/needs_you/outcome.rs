//! What a card says about an answer that is on its way, in doubt, refused or settled.

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use super::format_model_approval_labels;
use crate::components;
use crate::session::{AnswerNotice, DesktopSession};
use crate::theme;
use crate::v1;
use crate::v1::owner_request::Body;
use crate::v1::request_answer::Answer;

/// The request in the words its card asks it, if it has any.
pub(crate) fn request_question(req: &v1::OwnerRequest) -> Option<String> {
    let text = match req.body.as_ref()? {
        Body::Decision(b) => b.question.clone(),
        Body::Escalation(b) => b.question.clone(),
        Body::Grant(b) => b.reason.clone(),
        Body::Approval(b) => b.summary.clone(),
        Body::FailedCi(b) if b.check_name.trim().is_empty() => String::new(),
        Body::FailedCi(b) => format!("{} failed", b.check_name.trim()),
        Body::ModelApproval(b) => format!("{}?", format_model_approval_labels(b).allow_label),
        Body::BrowserOrigin(b) if !b.summary.trim().is_empty() => b.summary.clone(),
        Body::BrowserOrigin(b) if !b.target_origin.trim().is_empty() => {
            format!("Allow the browser to open {}?", b.target_origin.trim())
        }
        Body::BrowserOrigin(_) => String::new(),
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A recorded answer in plain words, such as "Allowed" or "Answered: Every 5s".
pub(crate) fn outcome_label(req: &v1::OwnerRequest, answer: Option<&Answer>) -> String {
    let label = match answer {
        Some(Answer::Approval(raw)) => match v1::ApprovalDecision::try_from(*raw) {
            Ok(v1::ApprovalDecision::AllowScope)
                if matches!(req.body, Some(Body::BrowserOrigin(_))) =>
            {
                "Allowed for this tab"
            }
            Ok(v1::ApprovalDecision::AllowOnce | v1::ApprovalDecision::AllowScope) => "Allowed",
            Ok(v1::ApprovalDecision::Deny) => "Denied",
            Err(_) => "Answered",
        },
        Some(Answer::OptionKey(key)) => match (&req.body, key.as_str()) {
            (Some(Body::FailedCi(_)), "assign-lead") => "Assigned to lead",
            (Some(Body::FailedCi(_)), "defer") => "Deferred",
            (Some(Body::Escalation(_)), "ack") => "Acknowledged",
            (Some(Body::Decision(decision)), _) => {
                let option = decision.options.iter().find(|o| o.option_key == *key);
                return format!("Answered: {}", option.map_or(key.as_str(), |o| &o.label));
            }
            _ => return format!("Answered: {key}"),
        },
        Some(Answer::CustomRef(text)) if text.kind == "custom_answer" => {
            return format!("Answered: {}", text.id);
        }
        Some(Answer::CustomRef(_)) | None => "Answered",
    };
    label.to_owned()
}

/// Stands in for a request's actions while its answer may still take effect.
pub(crate) fn answering_actions(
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

pub(crate) fn send_again_button(req_id: &str, cx: &mut Context<DesktopSession>) -> Stateful<Div> {
    let id = format!("request-send-again-{req_id}");
    let req_id = req_id.to_owned();
    components::secondary_button(SharedString::from(id.clone()), "Send again")
        .debug_selector(move || id)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.send_answer_again(&req_id, cx);
        }))
}

pub(crate) fn render_answer_notice(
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
pub(crate) fn render_answer_outcomes(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    session
        .answer_outcomes()
        .into_iter()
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
