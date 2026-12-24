//! Message box at the foot of a pane.

use super::*;
use akort_ui_session::composer::delivery;
use akort_ui_session::session::SubmissionStatus;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_composer(
    session: &DesktopSession,
    mission_id: &str,
    detached: bool,
    pane: &PaneModel,
    focused: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let input = ensure_pane_input(session, detached, mission_id, &pane.id, &pane.thread_id, cx);
    if focused {
        focused_composer(session, mission_id, detached, pane, input, cx)
    } else {
        resting_composer(mission_id, detached, &pane.id, input, bump, cx)
    }
}

fn focused_composer(
    session: &DesktopSession,
    mission_id: &str,
    detached: bool,
    pane: &PaneModel,
    input: Entity<TextInput>,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let agent_id = pane.id.as_str();
    let draft_empty = !can_submit_pane_draft(input.read(cx).text());
    let submission = session.submission_status(&pane.thread_id, cx);
    let steer_block = match submission {
        Some(status) => Some(status.label()),
        None => session.pane_steer_block(agent_id, &pane.thread_id),
    };
    let queue_id = SharedString::from(format!("grid-queue-{agent_id}"));
    let steer_btn_id = SharedString::from(format!("grid-steer-{agent_id}"));

    let send_btn = if submission == Some(SubmissionStatus::Sending) {
        components::disabled_cta(queue_id, "Queue", SubmissionStatus::Sending.label())
            .into_any_element()
    } else if submission == Some(SubmissionStatus::AwaitingReply) {
        let retry_thread = pane.thread_id.clone();
        components::primary_button(queue_id, "Retry")
            .tooltip(components::text_tooltip(delivery::RETRY_HINT))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                s.retry_unanswered(&retry_thread, cx);
            }))
            .into_any_element()
    } else if draft_empty {
        components::disabled_cta(queue_id, "Queue", "Type a message to send or queue")
            .into_any_element()
    } else {
        let send_agent = agent_id.to_owned();
        let send_mission = mission_id.to_owned();
        let send_input = input.clone();
        components::primary_button(queue_id, "Queue")
            .tooltip(components::tooltip_with_shortcut(
                "Send or queue to this agent",
                "↵",
            ))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                send_pane_draft(s, detached, &send_mission, &send_agent, &send_input, cx);
            }))
            .into_any_element()
    };

    let steer_btn = if let Some(reason) = steer_block {
        components::disabled_cta(steer_btn_id, "Steer", reason).into_any_element()
    } else if draft_empty {
        components::disabled_cta(steer_btn_id, "Steer", "Type a message to steer this agent")
            .into_any_element()
    } else {
        let steer_agent = agent_id.to_owned();
        let steer_mission = mission_id.to_owned();
        let steer_input = input.clone();
        components::secondary_button(steer_btn_id, "Steer")
            .tooltip(components::tooltip_with_shortcut(
                "Steer this agent now",
                shortcuts::chord("↵"),
            ))
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                steer_pane_draft(s, detached, &steer_mission, &steer_agent, &steer_input, cx);
            }))
            .into_any_element()
    };

    let stop_id = agent_id.to_owned();
    div()
        .id(SharedString::from(format!("grid-composer-{agent_id}")))
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .p(px(12.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
        }))
        .child(components::input_shell().child(div().flex_1().min_w_0().child(input)))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    components::danger_button(
                        SharedString::from(format!("grid-stop-{agent_id}")),
                        "Stop",
                    )
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        s.stop_agent(&stop_id, cx);
                    })),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .children(
                            (submission == Some(SubmissionStatus::AwaitingReply))
                                .then(delivery::render_awaiting_reply),
                        )
                        .child(steer_btn)
                        .child(send_btn),
                ),
        )
}

fn resting_composer(
    mission_id: &str,
    detached: bool,
    agent_id: &str,
    input: Entity<TextInput>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let draft = input.read(cx).text().to_owned();
    let (color, copy) = if draft.is_empty() {
        (theme::TERTIARY, "Message agent…".to_owned())
    } else {
        (theme::INK, draft)
    };
    let focus = {
        let agent_id = agent_id.to_owned();
        let mission_id = mission_id.to_owned();
        move |s: &mut DesktopSession, window: &mut Window, cx: &mut Context<DesktopSession>| {
            cx.stop_propagation();
            focus_grid_pane(s, detached, &mission_id, &agent_id, cx);
            input.update(cx, |i, cx| i.focus(window, cx));
        }
    };
    let focus_from_button = focus.clone();
    div()
        .id(SharedString::from(format!("grid-composer-{agent_id}")))
        .flex_none()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .p(px(12.0))
        .border_t_1()
        .border_color(theme::HAIRLINE)
        .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| focus(s, window, cx)))
        .child(
            components::input_shell().flex_1().child(
                components::text(theme::size::CHROME + bump, color, copy)
                    .min_w_0()
                    .truncate(),
            ),
        )
        .child(
            components::ghost_button(
                SharedString::from(format!("grid-queue-compact-{agent_id}")),
                "Focus",
            )
            .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                focus_from_button(s, window, cx);
            })),
        )
}
