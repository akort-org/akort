//! Composer card shared by the Coordinator and every agent chat.

use gpui::{Div, Entity, Stateful};

pub(crate) use super::input::staged::render_staged_strip;
use super::verification::owned_lane;
use super::*;
use akort_ui_kit::text_input::TextInput;
use akort_ui_kit::theme::radius;
use akort_ui_session::session::{AgentRouteView, SubmissionStatus};

pub(crate) const CONTROL_H: f32 = 28.0;

pub(crate) fn composer_card(id: SharedString, compact: bool) -> Stateful<Div> {
    components::card()
        .id(id)
        .w_full()
        .gap(px(if compact { 6.0 } else { 10.0 }))
        .p(px(if compact { 8.0 } else { 12.0 }))
        .bg(theme::COMPOSER)
}

/// Clicking anywhere in the slot focuses the input, not just its first text line.
pub(crate) fn input_slot(id: SharedString, compact: bool, input: Entity<TextInput>) -> AnyElement {
    let focus_input = input.clone();
    div()
        .id(id)
        .w_full()
        .min_w_0()
        .min_h(px(if compact { 22.0 } else { 40.0 }))
        .px(px(2.0))
        .cursor_text()
        .on_click(move |_, window, cx| {
            if !focus_input.read(cx).is_focused(window) {
                focus_input.update(cx, |input, cx| input.focus(window, cx));
            }
        })
        .child(input)
        .into_any_element()
}

/// Popup and notices float above; `strip` is docked onto the card's top edge.
pub(crate) fn composer_stack(
    popup: Option<AnyElement>,
    notice: Option<AnyElement>,
    strip: Option<AnyElement>,
    card: impl IntoElement,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .children(popup.map(|el| div().pb(px(8.0)).child(el)))
        .children(notice.map(|el| div().pb(px(8.0)).child(el)))
        .children(strip)
        .child(card)
        .into_any_element()
}

/// What the owner should know about a draft, a line each, above its composer.
pub(crate) fn draft_notices(notices: Vec<SharedString>, bump: f32) -> Option<AnyElement> {
    if notices.is_empty() {
        return None;
    }
    let lines = notices.into_iter().map(|notice| {
        components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, notice).min_w_0()
    });
    let stack = div()
        .debug_selector(|| "composer-draft-notices".to_owned())
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(2.0))
        .children(lines);
    Some(stack.into_any_element())
}

pub(crate) fn effort_label(effort_key: &str) -> Option<String> {
    let mut chars = effort_key.trim().chars();
    let first = chars.next()?;
    Some(first.to_uppercase().chain(chars).collect())
}

fn footer_pill() -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .flex_shrink(1.0)
        .overflow_hidden()
        .gap(px(6.0))
        .h(px(CONTROL_H))
        .px(px(10.0))
        .rounded(px(radius::BTN))
        .border_1()
}

/// Model · effort; clicking opens the route picker.
pub(crate) fn route_pill(
    id: &'static str,
    snapshot: &StoreSnapshot,
    view: AgentRouteView,
    active: bool,
    bump: f32,
) -> Stateful<Div> {
    let effort = snapshot
        .agent_route_state(&view.agent_id)
        .pin
        .and_then(|pin| pin.route.as_ref())
        .and_then(|route| route.effort_key.as_deref())
        .and_then(effort_label);
    let label = match effort {
        Some(effort) => format!("{} · {effort}", view.display_pill),
        None => view.display_pill,
    };
    footer_pill()
        .id(id)
        .bg(theme::RAISED)
        .border_color(if active {
            theme::BORDER_PRIMARY
        } else {
            theme::CARD_EDGE
        })
        .hover(|s| s.border_color(theme::HOVER_EDGE).text_color(theme::INK))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::BODY)
        .cursor_pointer()
        .tooltip(components::tooltip_with_shortcut(
            "Switch model or hand off context",
            shortcuts::chord("M"),
        ))
        .child(components::icon("brain-circuit", 13.0, theme::MUTED))
        .child(div().min_w_0().truncate().child(label))
        .child(components::icon("chevron-down", 12.0, theme::TERTIARY))
}

/// Branch of the lane this agent owns, or its bare worktree; absent when the snapshot knows neither.
pub(crate) fn context_pill(snapshot: &StoreSnapshot, agent_id: &str, bump: f32) -> Option<Div> {
    let (node, pr) = owned_lane(snapshot, agent_id)?;
    let branch = pr.map(|pr| pr.branch.trim()).filter(|b| !b.is_empty());
    let has_worktree = node.worktree_ref.as_ref().is_some_and(|r| !r.id.is_empty());
    let label = match branch {
        Some(branch) => components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::MUTED,
            branch.to_owned(),
        ),
        None if has_worktree => {
            components::text(theme::size::CHROME + bump, theme::MUTED, "Worktree")
        }
        None => return None,
    };
    Some(
        footer_pill()
            .border_color(theme::HAIRLINE)
            .child(components::icon("git-branch", 12.0, theme::TERTIARY))
            .child(label.min_w_0().truncate()),
    )
}

/// The composer's one action; `primary` is false while another surface owns the filled button.
pub(crate) fn send_button(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    primary: bool,
    tooltip: &'static str,
    bump: f32,
) -> Stateful<Div> {
    let button = match (enabled, primary) {
        (true, true) => components::primary_button(id, label),
        (true, false) => components::secondary_button(id, label),
        (false, _) => div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(radius::BTN))
            .bg(theme::RAISED)
            .font_family(theme::FONT_SANS)
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::DISABLED)
            .cursor_not_allowed()
            .child(label),
    };
    button
        .debug_selector(|| id.to_owned())
        .flex_none()
        .h(px(CONTROL_H))
        .px(px(14.0))
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .tooltip(components::tooltip_with_shortcut(tooltip, "↵"))
}

/// Stop stays reachable while the agent holds unfinished work, or to resume a paused watcher.
pub(crate) fn shows_stop(state: Option<AgentState>, spec: StopButtonSpec) -> bool {
    spec.is_resume()
        || matches!(
            state,
            Some(
                AgentState::Running
                    | AgentState::Waiting
                    | AgentState::NeedsYou
                    | AgentState::Queued
            )
        )
}

pub(crate) fn stop_button(id: &'static str, spec: StopButtonSpec, bump: f32) -> Stateful<Div> {
    let hover_color = if spec.is_resume() {
        theme::INK
    } else {
        theme::DANGER
    };
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .h(px(CONTROL_H))
        .px(px(8.0))
        .rounded(px(radius::BTN))
        .whitespace_nowrap()
        .text_size(theme::type_px(theme::size::CHROME, bump))
        .text_color(theme::MUTED)
        .cursor_pointer()
        .hover(move |s| s.text_color(hover_color))
        .child(spec.label)
}

/// What Send says and does while the last message of its thread has no reply yet.
pub(crate) fn unanswered(
    session: &DesktopSession,
    target: &AgentTarget,
    cx: &App,
) -> Option<&'static str> {
    (session.submission_status(&target.thread_id, cx) == Some(SubmissionStatus::AwaitingReply))
        .then_some(delivery::RETRY_HINT)
}

/// The mode control for a running turn, replaced by the waiting notice while a message has no reply.
pub(crate) fn mode_control(
    session: &DesktopSession,
    target: &AgentTarget,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    if unanswered(session, target, cx).is_some() {
        return Some(delivery::render_awaiting_reply().into_any_element());
    }
    let thread_id = target.thread_id.clone();
    let entity = cx.entity();
    delivery::render_delivery_mode_pills(
        &target.thread_id,
        &session.turn_state(&target.thread_id),
        session.delivery_mode(&target.thread_id, cx),
        session.composer_steer_native,
        move |mode, _, cx| {
            entity.update(cx, |s, cx| {
                s.select_delivery_mode(&thread_id, mode, cx);
            });
        },
    )
    .map(IntoElement::into_any_element)
}

/// Opens the file picker; `composer` is the ID of the composer's Send button.
pub(crate) fn attach_button(composer: &'static str) -> Stateful<Div> {
    let id = format!("{composer}-attach");
    components::icon_button(id.clone(), "paperclip", false)
        .debug_selector(move || id)
        .tooltip(components::text_tooltip("Attach files"))
}

pub(crate) struct ComposerFooter {
    pub(crate) attach: Option<AnyElement>,
    pub(crate) route: AnyElement,
    pub(crate) context: Option<AnyElement>,
    pub(crate) stop: Option<AnyElement>,
    pub(crate) modes: Option<AnyElement>,
    pub(crate) send: AnyElement,
}

impl ComposerFooter {
    pub(crate) fn render(self) -> Div {
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .min_w_0()
            .gap(px(12.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .overflow_hidden()
                    .gap(px(8.0))
                    .children(self.attach)
                    .child(self.route)
                    .children(self.context),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .children(self.stop)
                    .children(self.modes)
                    .child(self.send),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_shows_for_unfinished_work_and_paused_watchers_only() {
        let stop = StopButtonSpec {
            icon: "square",
            label: "Stop",
            action: AgentAction::StopAgentOrSubtree,
        };
        for (state, expected) in [
            (AgentState::Running, true),
            (AgentState::Waiting, true),
            (AgentState::NeedsYou, true),
            (AgentState::Queued, true),
            (AgentState::Done, false),
            (AgentState::Failed, false),
            (AgentState::Stopped, false),
        ] {
            assert_eq!(shows_stop(Some(state), stop), expected, "{state:?}");
        }
        assert!(!shows_stop(None, stop));
        let resume = StopButtonSpec {
            icon: "play",
            label: "Resume",
            ..stop
        };
        assert!(shows_stop(Some(AgentState::Stopped), resume));
    }

    #[test]
    fn effort_reads_as_sentence_case() {
        assert_eq!(effort_label("high").as_deref(), Some("High"));
        assert_eq!(effort_label("  "), None);
    }
}
