//! The Coordinator's composer.

use super::*;
use crate::thread_chat::composer::{ComposerConfig, ComposerIds};
use akort_ui_kit::repaint;
use akort_ui_session::composer::inputs::ComposerMount;
use akort_ui_session::session::AgentAction;

pub(super) fn coordinator_queue_is_primary_for(
    active_tab: PanelTab,
    inline_agent_open: bool,
    overlay_owns_focus: bool,
    settings_or_management_open: bool,
) -> bool {
    let panel_owns_primary =
        inline_agent_open || active_tab == PanelTab::NeedsYou || settings_or_management_open;
    !overlay_owns_focus && !panel_owns_primary
}

fn coordinator_queue_is_primary(session: &DesktopSession) -> bool {
    coordinator_queue_is_primary_for(
        session.active_tab,
        session.inline_agent.is_some(),
        session.main_window_overlay_open(),
        session.full_page_open(),
    )
}

pub(super) fn render_composer(
    session: &DesktopSession,
    layout: &LayoutRects,
    target: &AgentTarget,
    queue_strip: Option<AnyElement>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let draft_key = match session.main_window_id {
        Some(win_id) => format!("coordinator-composer:main:{win_id:?}:{}", target.agent_id),
        None => format!("coordinator-composer:main:{}", target.agent_id),
    };
    let config = ComposerConfig {
        target,
        mount: ComposerMount::Coordinator,
        ids: ComposerIds {
            card: format!("composer-box-{draft_key}").into(),
            input: format!("composer-input-{draft_key}").into(),
            send: "composer-queue",
            stop: "composer-stop",
            route: "composer-route-pill",
        },
        draft_key,
        placeholder: "Message Coordinator…".to_owned(),
        block: phase::composer_block,
        bump: layout.type_bump,
        compact: false,
        shows_context: true,
        send_is_primary: coordinator_queue_is_primary(session),
        stop: agent_chat::StopButtonSpec {
            icon: "square",
            label: "Stop",
            action: AgentAction::StopAgentOrSubtree,
        },
        on_stop: |s, target, _, _, cx| {
            s.stop_agent(&target.agent_id, cx);
        },
        route_picker_active: session.route_picker_open
            && session
                .route_picker_target_agent
                .as_deref()
                .is_none_or(|id| id == target.agent_id),
        repaint: repaint::chat,
        queue_strip,
    };
    let input = config.mount_input(session, cx);
    let handle = input.focus_handle(cx);
    cx.default_global::<CoordinatorComposerState>().focus_handle = Some(handle);
    config.render(session, input, cx)
}
