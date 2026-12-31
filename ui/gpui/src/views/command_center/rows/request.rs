use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::v1;
use crate::v1::owner_request::Body;
use crate::views::overlays::prompt_severity;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::theme;
use akort_ui_session::command_center::NeedsKey;
use akort_ui_session::request_text::request_question;

use super::{
    ClickCallback, REQUEST_BLOCKING_BORDER, REQUEST_CARD_PAD, REQUEST_DEFAULT_BORDER, ROW_HOVER_BG,
    RowFlags, compact_age, needs_element_id, row_flex,
};

pub(crate) enum RequestCardContent<'a> {
    Request {
        request: &'a v1::OwnerRequest,
        thread_title: Option<&'a str>,
        primary_label: Option<&'a str>,
        answering: bool,
    },
    Recovery {
        title: &'a str,
        detail: Option<&'a str>,
        primary_label: &'a str,
        created_at_secs: Option<i64>,
    },
}

#[derive(Default)]
pub(crate) struct RequestCallbacks {
    pub on_click: Option<ClickCallback>,
    pub on_primary: Option<ClickCallback>,
    pub on_review: Option<ClickCallback>,
}

pub(crate) fn recommended_option_label(req: &v1::OwnerRequest) -> Option<&str> {
    match req.body.as_ref()? {
        Body::Decision(decision) => decision
            .options
            .iter()
            .find(|o| o.recommended && !o.option_key.is_empty() && !o.label.trim().is_empty())
            .map(|o| o.label.trim()),
        _ => None,
    }
}

fn request_kind(req: &v1::OwnerRequest) -> (&'static str, Tone) {
    match &req.body {
        Some(Body::FailedCi(_)) => ("Failed check", Tone::Danger),
        Some(Body::ActionPrompt(prompt)) => prompt_severity(prompt),
        _ if req.blocking => ("Blocking", Tone::Warn),
        Some(Body::Decision(_)) => ("Decision", Tone::Warn),
        Some(Body::Escalation(_)) => ("Question", Tone::Warn),
        Some(
            Body::Approval(_) | Body::Grant(_) | Body::ModelApproval(_) | Body::BrowserOrigin(_),
        ) => ("Approval", Tone::Warn),
        None => ("Request", Tone::Warn),
    }
}

pub(crate) fn request_row(
    key: &NeedsKey,
    content: RequestCardContent<'_>,
    now_secs: i64,
    flags: RowFlags,
    bump: f32,
    callbacks: RequestCallbacks,
) -> AnyElement {
    let base_id = needs_element_id(key);
    let selector = base_id.clone();

    let (
        blocking,
        kind_label,
        kind_color,
        icon_color,
        thread_title,
        question,
        age,
        primary_label,
        answering,
    ) = match content {
        RequestCardContent::Request {
            request,
            thread_title,
            primary_label,
            answering,
        } => {
            let (kind_label, tone) = request_kind(request);
            let (icon_color, kind_color) = if request.blocking {
                (theme::NEEDS_YOU_DOT, theme::NEEDS_YOU_DOT)
            } else if tone == Tone::Danger {
                (theme::DANGER, theme::DANGER)
            } else {
                (theme::MUTED, theme::BODY)
            };
            let age = compact_age(request.created_at.as_ref().map(|t| t.seconds), now_secs);
            let primary = primary_label.or_else(|| recommended_option_label(request));
            (
                request.blocking,
                kind_label,
                kind_color,
                icon_color,
                thread_title,
                request_question(request),
                age,
                primary,
                answering,
            )
        }
        RequestCardContent::Recovery {
            title,
            detail,
            primary_label,
            created_at_secs,
        } => (
            true,
            "Recovery",
            theme::NEEDS_YOU_DOT,
            theme::NEEDS_YOU_DOT,
            detail,
            Some(title.to_owned()),
            compact_age(created_at_secs, now_secs),
            Some(primary_label),
            false,
        ),
    };

    let border = if flags.highlighted {
        theme::FOCUS
    } else if blocking {
        REQUEST_BLOCKING_BORDER
    } else {
        REQUEST_DEFAULT_BORDER
    };

    let mut lead = row_flex()
        .flex_1()
        .gap(px(6.0))
        .child(components::icon("diamond-plus", 12.0, icon_color))
        .child(
            components::text(theme::size::CHROME_SMALL + bump, kind_color, kind_label).flex_none(),
        );
    if let Some(thread) = thread_title.filter(|t| !t.trim().is_empty()) {
        lead = lead.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                thread.to_owned(),
            )
            .min_w_0()
            .truncate(),
        );
    }

    let mut head = row_flex().w_full().h(px(20.0)).gap(px(8.0)).child(lead);
    if let Some(age) = age {
        head = head.child(
            components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, age).flex_none(),
        );
    }

    let mut actions = row_flex().w_full().h(px(28.0)).gap(px(8.0));
    if let (Some(label), Some(on_primary)) = (primary_label, callbacks.on_primary) {
        let primary_id = SharedString::from(format!("{base_id}-primary"));
        let primary_selector = primary_id.to_string();
        let label = label.to_owned();
        if answering {
            actions = actions.child(components::disabled_cta(
                primary_id,
                label,
                "Sending answer",
            ));
        } else {
            actions = actions.child(
                components::primary_button(primary_id, "")
                    .debug_selector(move || primary_selector.clone())
                    .min_w_0()
                    .child(div().min_w_0().truncate().child(label))
                    .on_click(move |event, window, cx| {
                        cx.stop_propagation();
                        on_primary(event, window, cx);
                    }),
            );
        }
    }
    if let Some(on_review) = callbacks.on_review {
        let review_id = SharedString::from(format!("{base_id}-review"));
        let review_selector = review_id.to_string();
        actions = actions.child(
            components::secondary_button(review_id, "Review")
                .debug_selector(move || review_selector.clone())
                .flex_none()
                .on_click(move |event, window, cx| {
                    cx.stop_propagation();
                    on_review(event, window, cx);
                }),
        );
    }

    let mut card = components::card()
        .id(SharedString::from(base_id))
        .debug_selector(move || selector.clone())
        .w_full()
        .p(px(REQUEST_CARD_PAD))
        .gap(px(8.0))
        .border_color(border)
        .when(flags.hovered, |el| el.bg(ROW_HOVER_BG))
        .when_some(callbacks.on_click, |el, on_click| {
            el.cursor_pointer()
                .on_click(move |event, window, cx| on_click(event, window, cx))
        })
        .child(head);
    if let Some(question) = question {
        card = card.child(
            components::text(theme::size::CONVERSATION + bump, theme::INK, question)
                .font_weight(FontWeight::NORMAL)
                .line_height(px(theme::size::CONVERSATION_LINE + bump))
                .line_clamp(2),
        );
    }
    card.child(actions).into_any_element()
}
