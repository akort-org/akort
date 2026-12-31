//! Pop-out windows: identity, opening and titles.

use gpui::{Context, Window};

use super::{DesktopSession, PopoutSurface, WindowKey, WindowSlot, agent, failures::Failure};

/// Opens the window of a key whose registry slot is `Opening`.
pub type OpenPopout = fn(&mut DesktopSession, WindowKey, &mut Window, &mut Context<DesktopSession>);

impl DesktopSession {
    pub fn active_popout_key(&self) -> Option<WindowKey> {
        let selected_mission = self
            .selected_agent_id
            .as_deref()
            .map(|id| self.mission_id_for_agent(id));
        agent::resolve_active_popout_key(
            self.settings_open,
            self.visible_management().is_some(),
            self.inline_agent.as_ref(),
            self.active_tab,
            &self.active_mission_id,
            self.selected_agent_id.as_deref(),
            selected_mission.as_deref(),
            &self.selected_pr_id,
        )
    }

    // ---- windows ---------------------------------------------------------

    /// Every window whose content can ask for a pop-out installs this before it draws.
    pub fn set_popout_opener(&mut self, open: OpenPopout) {
        self.popout_opener = Some(open);
    }

    /// Focuses a live pop-out for `key`, coalesces a pending open, or opens one sharing this session.
    pub fn open_or_focus_popout(
        &mut self,
        key: WindowKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.window_registry.get(&key).copied() {
            Some(WindowSlot::Opening) => return,
            Some(WindowSlot::Open(handle)) => {
                if handle
                    .update(cx, |_, window, _| window.activate_window())
                    .is_ok()
                {
                    return;
                }
                self.window_registry.remove(&key);
            }
            None => {}
        }
        let Some(open) = self.popout_opener else {
            tracing::error!(?key, "no window installed a pop-out opener");
            return self.report_failure(
                Failure::action("This window cannot open pop-outs", None),
                cx,
            );
        };
        self.window_registry
            .insert(key.clone(), WindowSlot::Opening);
        open(self, key, window, cx);
    }

    /// Project, mission, target and machine, per the window title contract.
    pub fn popout_title(&self, key: &WindowKey) -> String {
        let mission = self
            .snapshot
            .missions
            .get(&key.mission_id)
            .map_or(key.mission_id.as_str(), |m| m.title.as_str());
        let target = match key.surface {
            PopoutSurface::Agent => self
                .agent(&key.target_id)
                .map_or(key.target_id.as_str(), |a| a.title.as_str()),
            surface => surface.label(),
        };
        format!("{mission} · {target} · {}", self.snapshot.environment_id)
    }
}
