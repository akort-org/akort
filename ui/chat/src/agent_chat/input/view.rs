//! The composer of an agent chat, inline or popped out.

use super::*;
use crate::thread_chat::composer::{ComposerConfig, ComposerIds};
use akort_ui_kit::repaint;

/// Narrower panels keep the footer to route, mode and Send.
pub(in crate::agent_chat) const ROOMY_PANEL_W: f32 = 640.0;

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_composer(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    agent_title: &str,
    layout: &LayoutRects,
    queue_strip: Option<AnyElement>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    links::ensure_project_roots_loaded(session, cx);
    let draft_key = composer_draft_key(presentation, window_id, &target.agent_id);
    let steers = session.delivery_mode(&target.thread_id, cx) == session.steer_delivery_mode();
    let overlay_owns_focus =
        presentation == AgentPresentation::Inline && session.main_window_overlay_open();
    let config = ComposerConfig {
        target,
        mount: ComposerMount::Agent(presentation),
        ids: ComposerIds {
            card: format!("agent-chat-composer-{draft_key}").into(),
            input: "agent-chat-input".into(),
            send: "agent-chat-queue",
            stop: "agent-chat-stop",
            route: "agent-chat-route-pill",
        },
        draft_key,
        placeholder: if steers {
            format!("Steer {agent_title} on the current turn…")
        } else {
            format!("Message {agent_title}…")
        },
        block: |_, _| None,
        bump: layout.type_bump,
        compact: layout.panel.h < 500.0,
        shows_context: layout.panel.w >= ROOMY_PANEL_W,
        send_is_primary: !overlay_owns_focus,
        stop: composer_stop_spec(session, &target.agent_id),
        on_stop: |s, target, action, window, cx| {
            s.dispatch_agent_action(target.clone(), action, window, cx);
        },
        route_picker_active: session.route_picker_open
            && session.route_picker_target_agent.as_deref() == Some(target.agent_id.as_str()),
        repaint: repaint::panel,
        queue_strip,
    };
    let input = config.mount_input(session, cx);
    config.render(session, input, cx)
}
