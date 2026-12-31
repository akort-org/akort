//! Thread creation outcome: whose form it belongs to and whether the new thread opens itself.

use gpui::Context;

use super::{AgentTarget, DesktopSession, ManagementView, PanelTab, ToastKind, ToastUndoAction};
use akort_ui_kit::shortcuts::DismissTarget;

/// What became of a thread launch, for the form that submitted it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadLaunch {
    Accepted,
    /// Accepted after its form closed, or ignored because another launch is running.
    Detached,
    /// `reason` is already shown as an error toast; `form_open` is false once the form went away.
    Failed {
        reason: String,
        form_open: bool,
    },
}

impl ThreadLaunch {
    pub(super) fn failed(reason: &str, form_open: bool) -> Self {
        Self::Failed {
            reason: reason.to_owned(),
            form_open,
        }
    }
}

/// The surface a launch was submitted from; any difference later means the user moved on.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct LaunchOrigin {
    navigation_gen: u64,
    page: Option<ManagementView>,
    settings_open: bool,
    tab: PanelTab,
    mission_id: String,
    inline_agent: Option<AgentTarget>,
    overlay: Option<DismissTarget>,
    popover_seq: Option<u64>,
}

impl DesktopSession {
    pub(super) fn note_navigation(&mut self) {
        self.navigation_gen = self.navigation_gen.wrapping_add(1);
        self.center.drawer_open = false;
        self.center.reveal_request = None;
        self.release_grid_turns(&None);
    }

    pub(super) fn launch_origin(&self) -> LaunchOrigin {
        LaunchOrigin {
            navigation_gen: self.navigation_gen,
            page: self.visible_management(),
            settings_open: self.settings_open,
            tab: self.active_tab,
            mission_id: self.active_mission_id.clone(),
            inline_agent: self.inline_agent.clone(),
            overlay: self.top_overlay(),
            popover_seq: self
                .new_thread_popover_open
                .then_some(self.new_thread_open_seq),
        }
    }

    /// Opens the new thread only if the user is still where they launched it; else offers it.
    pub(super) fn finish_thread_launch(
        &mut self,
        stayed: bool,
        created: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let opens = stayed && !self.new_thread_popover_open;
        if opens && matches!(self.active_management, Some(ManagementView::Onboarding(_))) {
            self.open_management(None, cx);
        }
        let offer = match created {
            Some(mission_id) if opens => {
                self.select_mission(mission_id, cx);
                None
            }
            Some(mission_id) => Some(ToastUndoAction::OpenThread { mission_id }),
            None => {
                tracing::warn!("thread created without an id; it cannot be opened from here");
                None
            }
        };
        let label = offer.is_some().then(|| "Open thread".into());
        self.push_toast(
            ToastKind::Info,
            "Thread created",
            None,
            label,
            offer,
            None,
            cx,
        );
    }
}
