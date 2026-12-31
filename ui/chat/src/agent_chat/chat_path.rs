//! The way to the chat on screen, at the start of its header: Back, Tree and the parent agent.

use super::header::header_button;
use super::*;
use akort_ui_kit::theme::radius;

const PARENT_MAX_W: f32 = 180.0;

struct Parent {
    agent_id: String,
    title: String,
}

pub(super) struct ChatPath {
    window_id: Option<WindowId>,
    can_go_back: bool,
    parent: Option<Parent>,
}

impl ChatPath {
    pub(super) fn of(
        session: &DesktopSession,
        target: &AgentTarget,
        window_id: Option<WindowId>,
    ) -> Self {
        Self {
            window_id,
            can_go_back: session.can_go_back(window_id),
            parent: parent_of(&session.snapshot, target),
        }
    }

    pub(super) fn render(
        self,
        shows_tree: bool,
        bump: f32,
        cx: &mut Context<DesktopSession>,
    ) -> Vec<AnyElement> {
        let window_id = self.window_id;
        let mut path = Vec::new();
        if self.can_go_back {
            path.push(
                div()
                    .id("agent-chat-previous")
                    .debug_selector(|| "agent-chat-previous".to_owned())
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(26.0))
                    .rounded(px(radius::BTN))
                    .hover(|s| s.bg(theme::RAISED))
                    .cursor_pointer()
                    .tooltip(components::tooltip_with_shortcut(
                        "Back to the previous chat",
                        shortcuts::shift_chord("B"),
                    ))
                    .child(components::icon("arrow-left", 13.0, theme::MUTED))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.go_back(window_id, cx);
                    }))
                    .into_any_element(),
            );
        }
        if shows_tree {
            path.push(
                header_button("agent-chat-back", "network", "Tree", bump)
                    .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.back_to_tree(cx)))
                    .into_any_element(),
            );
            path.push(slash(bump));
        }
        if let Some(Parent { agent_id, title }) = self.parent {
            path.push(
                components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, title)
                    .id("agent-chat-parent")
                    .debug_selector(|| "agent-chat-parent".to_owned())
                    .min_w_0()
                    .max_w(px(PARENT_MAX_W))
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .hover(|s| s.text_color(theme::INK))
                    .cursor_pointer()
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        s.open_agent_from_chat(window_id, &agent_id, cx);
                    }))
                    .into_any_element(),
            );
            path.push(slash(bump));
        }
        path
    }
}

fn slash(bump: f32) -> AnyElement {
    components::text(theme::size::CHROME_SMALL + bump, theme::TERTIARY, "/")
        .flex_none()
        .into_any_element()
}

/// The agent above this one; `None` below the Coordinator, whose chat is always on screen.
fn parent_of(snapshot: &StoreSnapshot, target: &AgentTarget) -> Option<Parent> {
    let parent_id = snapshot.agents.get(&target.agent_id)?.parent_id.as_ref()?;
    let mission = snapshot.missions.get(&target.mission_id);
    if mission.is_some_and(|mission| mission.root_id == *parent_id) {
        return None;
    }
    Some(Parent {
        agent_id: parent_id.clone(),
        title: snapshot.agents.get(parent_id)?.title.clone(),
    })
}
