//! Stop in the thread menu and by its shortcut: the first step arms the open thread, the second stops what was armed.

use gpui::{Context, Entity};

use super::ShellUiState;
use crate::views::command_center::arming::when_stop_expires;
use akort_ui_session::session::{DesktopSession, StopTarget};

impl ShellUiState {
    fn arm_stop(&mut self, target: StopTarget, cx: &mut Context<Self>) {
        self.pause_menu_open = true;
        self.stop = Some(target.clone());
        let ui = cx.weak_entity();
        when_stop_expires(target, cx, move |target, cx| {
            ui.update(cx, |ui, cx| {
                // A later click has its own time.
                if ui.stop.as_ref() == Some(&target) {
                    ui.stop = None;
                    cx.notify();
                }
            })
            .ok();
        });
        cx.notify();
    }
}

/// Opens the menu with Stop at its second step, or says why it cannot.
pub(super) fn arm_open_thread(
    session: &mut DesktopSession,
    shell_ui: &Entity<ShellUiState>,
    cx: &mut Context<DesktopSession>,
) {
    let now = cx.background_executor().now();
    match StopTarget::arm(&session.active_mission_id, &session.snapshot, now) {
        Ok(target) => shell_ui.update(cx, |ui, cx| ui.arm_stop(target, cx)),
        Err(refused) => session.refuse_stop(refused, cx),
    }
}

/// Stops the armed thread, whichever one is open now, and closes the menu.
pub(super) fn confirm(
    session: &mut DesktopSession,
    shell_ui: &Entity<ShellUiState>,
    cx: &mut Context<DesktopSession>,
) {
    let now = cx.background_executor().now();
    let armed = shell_ui.update(cx, |ui, cx| {
        let armed = ui.stop.take();
        ui.close_menus();
        cx.notify();
        armed
    });
    if let Some(target) = armed.filter(|target| target.is_waiting(now)) {
        session.stop_mission(target, cx);
    }
}
