//! Decision card: pick an option or type an answer, then send it.

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use super::card::{RequestCard, SourceInfo, body_text, confirm_button, row, switch_back_button};
use super::selection::CardMark;
use super::{NeedsYouUiState, build_decision_answer, ensure_answer_input, request_id};
use crate::components::{self, Tone};
use crate::session::DesktopSession;
use crate::theme;
use crate::v1;

fn recommended_pill(bump: f32) -> AnyElement {
    components::text(theme::size::TRAY_LABEL + bump, theme::MUTED, "Recommended")
        .flex()
        .flex_none()
        .items_center()
        .h(px(20.0))
        .px(px(8.0))
        .rounded_full()
        .border_1()
        .border_color(theme::HOVER_EDGE)
        .into_any_element()
}

pub(super) fn decision_card(
    req: &v1::OwnerRequest,
    source: SourceInfo,
    decision: &v1::DecisionBody,
    mark: CardMark,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> RequestCard {
    let req_id = request_id(req);
    let default_opt = decision
        .options
        .iter()
        .find(|o| o.recommended)
        .or_else(|| decision.options.first())
        .map(|o| o.option_key.clone())
        .unwrap_or_default();
    let chosen_key = cx
        .try_global::<NeedsYouUiState>()
        .and_then(|s| s.chosen_options.get(&req_id).cloned())
        .unwrap_or(default_opt);
    let input = ensure_answer_input(&req_id, cx);
    let custom_text = input.read(cx).text().to_owned();
    let has_custom = !custom_text.trim().is_empty();

    let mut options = div().flex().flex_col().gap(px(4.0));
    for (idx, opt) in decision.options.iter().enumerate() {
        let active = chosen_key == opt.option_key && !has_custom;
        let mut radio = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .rounded_full()
            .border_1()
            .border_color(if active {
                theme::ACCENT
            } else {
                theme::EDGE_IDLE
            });
        if active {
            radio = radio.child(div().size(px(6.0)).rounded_full().bg(theme::ACCENT));
        }
        let mut line = row()
            .id(SharedString::from(format!(
                "decision-opt-{req_id}-{}",
                opt.option_key
            )))
            .gap(px(10.0))
            .min_h(px(36.0))
            .px(px(12.0))
            .py(px(6.0))
            .rounded(px(theme::radius::BTN))
            .cursor_pointer()
            .hover(|s| s.bg(theme::RAISED))
            .child(radio);
        if active {
            line = line.bg(theme::RAISED);
        }
        if idx < 9 {
            line = line.child(components::keycap((idx + 1).to_string()).flex_none());
        }
        line = line.child(
            components::text(
                theme::size::NODE_TITLE + bump,
                if active { theme::INK } else { theme::BODY },
                opt.label.clone(),
            )
            .flex_1()
            .min_w_0(),
        );
        if opt.recommended {
            line = line.child(recommended_pill(bump));
        }
        let (choose_id, choose_key) = (req_id.clone(), opt.option_key.clone());
        let input_to_clear = input.clone();
        // Selecting a radio row updates choice only; explicit Send answer submits.
        options = options.child(line.on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            cx.default_global::<NeedsYouUiState>()
                .chosen_options
                .insert(choose_id.clone(), choose_key.clone());
            input_to_clear.update(cx, |i, cx| i.clear(cx));
            cx.notify();
        })));
    }

    let custom_box = components::input_shell()
        .id(SharedString::from(format!("decision-custom-{req_id}")))
        .debug_selector({
            let req_id = req_id.clone();
            move || format!("decision-custom-{req_id}")
        })
        .child(div().flex_1().min_w_0().child(input.clone()));

    let send_id = format!("decision-send-{req_id}");
    let send = if !has_custom && chosen_key.is_empty() {
        components::disabled_cta(
            SharedString::from(send_id),
            "Send answer",
            "Select an option or enter a custom answer",
        )
        .into_any_element()
    } else {
        let submit_id = req_id.clone();
        confirm_button(send_id, "Send answer", mark)
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                let env_id = s.snapshot.environment_id.clone();
                if let Some(answer) = build_decision_answer(&chosen_key, &custom_text, &env_id) {
                    s.answer_request(&submit_id, answer, cx);
                    input.update(cx, |i, cx| i.clear(cx));
                }
            }))
            .into_any_element()
    };

    let mut body = Vec::new();
    if req.blocking {
        body.push(body_text(
            "Dependent work is paused until you answer.",
            bump,
        ));
    }
    body.push(options.into_any_element());
    body.push(custom_box.into_any_element());
    let mut actions = Vec::new();
    if source.can_switch_back {
        let id = format!("decision-failback-{req_id}");
        actions.push(switch_back_button(&source.agent_id, id, CardMark::Idle, cx));
    }
    actions.push(send);
    RequestCard {
        source,
        source_id: format!("decision-source-{req_id}"),
        kind: "Decision",
        tone: Tone::Neutral,
        blocking: req.blocking,
        mark,
        title: decision.question.clone(),
        body,
        actions,
    }
}
