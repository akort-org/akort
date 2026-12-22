//! The one card every kind of request uses: source, kind pill, question, body, actions.

use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};

use super::selection::CardMark;
use crate::components::{self, Tone};
use crate::session::{DesktopSession, resolve_agent_route_view};
use crate::theme;
use crate::v1;

pub(super) struct SourceInfo {
    pub(super) agent_id: String,
    pub(super) title: String,
    pub(super) role_key: String,
    pub(super) thread_title: Option<String>,
    pub(super) resolvable: bool,
    pub(super) can_switch_back: bool,
}

pub(super) fn resolve_source_info(session: &DesktopSession, req: &v1::OwnerRequest) -> SourceInfo {
    let resolved = session.snapshot.needs_you_source(req);
    let agent = session.agent(&req.source_id);
    SourceInfo {
        agent_id: req.source_id.clone(),
        title: resolved
            .agent_title
            .map(str::to_owned)
            .or_else(|| agent.map(|a| a.title.clone()))
            .unwrap_or_else(|| req.source_id.clone()),
        role_key: resolved
            .agent_role
            .map(str::to_owned)
            .or_else(|| agent.map(|a| a.role_key.clone()))
            .unwrap_or_default(),
        thread_title: resolved
            .mission_title
            .or(resolved.mission_id)
            .map(str::to_owned),
        resolvable: session.resolve_agent_target(&req.source_id).is_some(),
        can_switch_back: resolve_agent_route_view(&session.snapshot, &req.source_id)
            .can_switch_back,
    }
}

pub(super) fn jump_to_agent(
    session: &mut DesktopSession,
    agent_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    session.open_agent_inline_by_id(agent_id, cx);
    session.request_reveal_agent(agent_id.to_owned(), cx);
}

pub(super) struct RequestCard {
    pub(super) source: SourceInfo,
    /// Element id of the clickable source line.
    pub(super) source_id: String,
    pub(super) kind: &'static str,
    pub(super) tone: Tone,
    pub(super) blocking: bool,
    pub(super) mark: CardMark,
    pub(super) title: String,
    pub(super) body: Vec<AnyElement>,
    /// Quietest first; the confirming action comes last.
    pub(super) actions: Vec<AnyElement>,
}

impl RequestCard {
    pub(super) fn render(self, bump: f32, cx: &mut Context<DesktopSession>) -> AnyElement {
        let (kind, tone) = if self.blocking {
            (format!("Blocking {}", self.kind.to_lowercase()), Tone::Warn)
        } else {
            (self.kind.to_owned(), self.tone)
        };
        let edge = match self.mark {
            CardMark::Chosen => theme::FOCUS,
            _ if self.blocking => theme::BORDER_AMBER,
            CardMark::Highlighted => theme::HOVER_EDGE,
            CardMark::Idle => theme::CARD_EDGE,
        };
        components::card()
            .p(px(16.0))
            .gap(px(12.0))
            .border_color(edge)
            .child(
                row()
                    .gap(px(12.0))
                    .child(render_source_line(&self.source, self.source_id, bump, cx))
                    .child(div().flex_1())
                    .child(components::state_pill(kind, tone.fg(), tone.fill())),
            )
            .child(
                components::title(theme::size::CONVERSATION + bump, self.title)
                    .line_height(px(theme::size::CONVERSATION_LINE + bump)),
            )
            .children(self.body)
            .child(
                row()
                    .flex_wrap()
                    .justify_end()
                    .gap(px(8.0))
                    .children(self.actions),
            )
            .into_any_element()
    }
}

pub(super) fn row() -> Div {
    div().flex().flex_row().items_center().min_w_0()
}

fn render_source_line(
    source: &SourceInfo,
    element_id: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let mut line = row()
        .gap(px(6.0))
        .child(components::icon(
            theme::role_icon_name(&source.role_key),
            14.0,
            theme::MUTED,
        ))
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                source.title.clone(),
            )
            .font_weight(FontWeight::MEDIUM)
            .min_w_0()
            .truncate(),
        );
    if let Some(thread) = &source.thread_title {
        line = line.child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::MUTED,
                format!("· {thread}"),
            )
            .min_w_0()
            .truncate(),
        );
    }
    if !source.resolvable {
        return line.into_any_element();
    }
    let agent_id = source.agent_id.clone();
    line.id(SharedString::from(element_id))
        .h(px(24.0))
        .px(px(6.0))
        .mx(px(-6.0))
        .rounded(px(theme::radius::CHIP))
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED))
        .child(components::icon("chevron-right", 12.0, theme::TERTIARY))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            jump_to_agent(s, &agent_id, cx);
        }))
        .into_any_element()
}

/// The confirming action: filled only on the chosen card, the one the shortcut confirms.
pub(super) fn confirm_button(
    id: String,
    label: impl Into<SharedString>,
    mark: CardMark,
) -> Stateful<Div> {
    let id = SharedString::from(id);
    if mark == CardMark::Chosen {
        components::primary_button(id, label)
    } else {
        components::secondary_button(id, label)
    }
}

pub(super) fn switch_back_button(
    agent_id: &str,
    element_id: String,
    mark: CardMark,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let agent_id = agent_id.to_owned();
    confirm_button(element_id, "Switch back", mark)
        .tooltip(components::text_tooltip(
            "Switch agent back to its primary route",
        ))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            s.failback_agent(&agent_id, cx);
        }))
        .into_any_element()
}

/// Stands in for a request's actions while its answer has no receipt yet.
pub(crate) fn sending_button(id: String) -> Stateful<Div> {
    components::disabled_cta(
        SharedString::from(id.clone()),
        "Sending…",
        "Waiting for your answer to be accepted",
    )
    .debug_selector(move || id)
}

/// Why the last answer was refused, shown on the card that is still open.
pub(crate) fn answer_error(req_id: &str, reason: &str, bump: f32) -> AnyElement {
    let selector = format!("request-error-{req_id}");
    components::text(
        theme::size::CHROME_SMALL + bump,
        theme::DANGER,
        format!("Your answer wasn't accepted — {reason}"),
    )
    .debug_selector(move || selector)
    .into_any_element()
}

pub(super) fn body_text(text: impl Into<SharedString>, bump: f32) -> AnyElement {
    components::text(theme::size::NODE_TITLE + bump, theme::MUTED, text)
        .line_height(px(theme::size::CONVERSATION_LINE + bump))
        .into_any_element()
}

/// Inset block for commands, excerpts and addresses.
pub(super) fn detail_block() -> Div {
    components::sub_card()
        .flex_none()
        .px(px(12.0))
        .py(px(10.0))
        .gap(px(6.0))
}

/// A resolved approval, policy or browser tab: label over meta, controls on the right.
pub(super) fn history_row(
    title: AnyElement,
    meta: AnyElement,
    controls: impl IntoIterator<Item = AnyElement>,
) -> Div {
    row()
        .gap(px(12.0))
        .px(px(16.0))
        .py(px(10.0))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(px(2.0))
                .child(div().min_w_0().truncate().child(title))
                .child(div().min_w_0().truncate().child(meta)),
        )
        .children(controls)
}

pub(super) fn section_heading(label: &'static str, count: usize) -> Div {
    row()
        .h(px(28.0))
        .gap(px(8.0))
        .child(components::section_label(label))
        .child(components::count_pill(count, Tone::Neutral))
}
