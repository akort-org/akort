//! Card for a prompt an agent or the daemon composed: severity, text, facts and its own buttons.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use super::card::{RequestCard, SourceInfo, body_text, detail_block, row};
use super::request_id;
use super::selection::CardMark;
use crate::v1;
use crate::v1::prompt_action::Behavior;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

const DETAIL_LABEL_W: f32 = 120.0;

pub(super) fn severity_kind(prompt: &v1::ActionPromptBody) -> (&'static str, Tone) {
    let raw = prompt.severity.unwrap_or_default();
    let severity = v1::PromptSeverity::try_from(raw).unwrap_or_else(|_| {
        tracing::warn!(raw, "unknown action prompt severity, shown as info");
        v1::PromptSeverity::Info
    });
    match severity {
        v1::PromptSeverity::Info => ("Info", Tone::Info),
        v1::PromptSeverity::Warning => ("Warning", Tone::Warn),
        v1::PromptSeverity::Error => ("Error", Tone::Danger),
        v1::PromptSeverity::ActionRequired => ("Action required", Tone::Warn),
    }
}

fn action_style(action: &v1::PromptAction) -> v1::PromptActionStyle {
    let raw = action.style.unwrap_or_default();
    v1::PromptActionStyle::try_from(raw).unwrap_or_else(|_| {
        let action_id = action.action_id.as_str();
        tracing::warn!(
            raw,
            action_id,
            "unknown action prompt style, shown as secondary"
        );
        v1::PromptActionStyle::Secondary
    })
}

/// The action the keyboard confirms; links are never confirmed this way.
pub(super) fn primary_resolve_action(prompt: &v1::ActionPromptBody) -> Option<&v1::PromptAction> {
    let mut resolving = prompt
        .actions
        .iter()
        .filter(|action| matches!(action.behavior, Some(Behavior::Resolve(true))));
    let first = resolving.clone().next();
    resolving
        .find(|action| action_style(action) == v1::PromptActionStyle::Primary)
        .or(first)
}

fn detail_row(detail: &v1::PromptDetail, bump: f32) -> AnyElement {
    let value = if detail.monospace {
        components::mono(
            theme::size::MONO_LOG + bump,
            theme::BODY,
            detail.value.clone(),
        )
    } else {
        components::text(
            theme::size::CHROME_SMALL + bump,
            theme::BODY,
            detail.value.clone(),
        )
    };
    row()
        .items_start()
        .gap(px(12.0))
        .child(
            components::metadata(theme::size::CHROME_SMALL + bump, detail.label.clone())
                .flex_none()
                .w(px(DETAIL_LABEL_W)),
        )
        .child(div().flex_1().min_w_0().child(value))
        .into_any_element()
}

fn action_button(
    req_id: &str,
    action: &v1::PromptAction,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let id = SharedString::from(format!("action-prompt-{req_id}-{}", action.action_id));
    let selector = format!("action-prompt-btn-{req_id}-{}", action.action_id);
    let label = action.label.clone();
    let button = match action_style(action) {
        v1::PromptActionStyle::Primary => components::primary_button(id, label),
        v1::PromptActionStyle::Secondary => components::secondary_button(id, label),
        v1::PromptActionStyle::Danger => components::danger_button(id, label),
        v1::PromptActionStyle::Ghost => components::ghost_button(id, label),
    };
    let (req_id, action) = (req_id.to_owned(), action.clone());
    button
        .debug_selector(move || selector)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.execute_action_prompt_action(&req_id, &action, cx);
        }))
        .into_any_element()
}

pub(super) fn action_prompt_card(
    req: &v1::OwnerRequest,
    source: SourceInfo,
    prompt: &v1::ActionPromptBody,
    mark: CardMark,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> RequestCard {
    let req_id = request_id(req);
    let (kind, tone) = severity_kind(prompt);
    let mut parts = Vec::new();
    if !prompt.body.trim().is_empty() {
        parts.push(body_text(prompt.body.clone(), bump));
    }
    if !prompt.details.is_empty() {
        let rows = prompt.details.iter().map(|detail| detail_row(detail, bump));
        parts.push(detail_block().children(rows).into_any_element());
    }
    let actions = prompt
        .actions
        .iter()
        .map(|action| action_button(&req_id, action, cx))
        .collect();
    RequestCard {
        source,
        source_id: format!("action-prompt-source-{req_id}"),
        kind,
        tone,
        blocking: req.blocking,
        mark,
        title: prompt.title.clone(),
        body: parts,
        actions,
    }
}
