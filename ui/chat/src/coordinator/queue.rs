//! The Coordinator's queue strip: a summary that opens the editable list.

use super::*;
use crate::thread_chat::queue::{Collapse, EditSurface, QueueStripConfig, render_queue_strip};

pub(super) fn render_queue_section(
    session: &DesktopSession,
    target: &AgentTarget,
    ui: Option<&Entity<CoordinatorUiState>>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let open = session.queue_editor_open || ui.is_some_and(|u| u.read(cx).queue_editor_open);
    let ui = ui.cloned();
    let config = QueueStripConfig {
        target,
        surface: EditSurface::coordinator(&target.thread_id),
        list_id: "coordinator-queue-list",
        id_prefix: "q",
        max_height: 200.0,
        reorder: true,
        collapse: Some(Collapse {
            id: "coordinator-queue-summary",
            open,
            set_open: Box::new(move |s, open, cx| {
                s.queue_editor_open = open;
                if let Some(ui) = &ui {
                    ui.update(cx, |ui, cx| {
                        ui.queue_editor_open = open;
                        cx.notify();
                    });
                }
            }),
        }),
        bump,
    };
    render_queue_strip(session, config, cx)
}
