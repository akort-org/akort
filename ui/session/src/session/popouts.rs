//! Pop-out windows: identity, opening and titles.

use gpui::{AnyWindowHandle, Context, Window, WindowId};

use super::{
    AgentTarget, DesktopSession, PopoutSurface, WindowKey, WindowSlot, agent, failures::Failure,
};

/// Opens the window of a key whose registry slot is `Opening`.
pub type OpenPopout = fn(&mut DesktopSession, WindowKey, &mut Window, &mut Context<DesktopSession>);

/// Brings a window to the front; `false` when it is gone.
fn activate(
    handle: AnyWindowHandle,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) -> bool {
    if handle.window_id() == window.window_handle().window_id() {
        window.activate_window();
        return true;
    }
    handle
        .update(cx, |_, window, _| window.activate_window())
        .is_ok()
}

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
        while let Some(handle) = self.popout_for(&key) {
            let window_id = handle.window_id();
            if activate(handle, window, cx) {
                self.return_popout_to(&key, window_id, cx);
                return;
            }
            self.close_popout_chat(window_id);
            self.window_registry.retain(
                |_, slot| !matches!(slot, WindowSlot::Open(gone) if gone.window_id() == window_id),
            );
        }
        if self.window_registry.contains_key(&key) {
            return;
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

    /// The open window for `key`: one that shows its agent now, else the one opened with it.
    fn popout_for(&self, key: &WindowKey) -> Option<AnyWindowHandle> {
        let open = |slot: &WindowSlot| match slot {
            WindowSlot::Open(handle) => Some(*handle),
            WindowSlot::Opening => None,
        };
        let shows = |handle: &AnyWindowHandle| {
            self.popout_target(handle.window_id())
                .is_some_and(|target| target.popout_key() == *key)
        };
        let own = self.window_registry.get(key).and_then(open);
        own.filter(shows)
            .or_else(|| self.window_registry.values().filter_map(open).find(shows))
            .or(own)
    }

    /// Brings a chat window that moved on to another agent back to the agent of `key`.
    fn return_popout_to(&mut self, key: &WindowKey, window_id: WindowId, cx: &mut Context<Self>) {
        let has_moved_on = self
            .popout_target(window_id)
            .is_some_and(|target| target.popout_key() != *key);
        if !has_moved_on {
            return;
        }
        let Some(target) = self.resolve_agent_target(&key.target_id) else {
            tracing::warn!(
                code = "popout_agent_unknown",
                ?key,
                "the agent is not loaded; its window keeps the chat it shows"
            );
            return;
        };
        let target = AgentTarget {
            mission_id: key.mission_id.clone(),
            ..target
        };
        self.show_chat(Some(window_id), target, cx);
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
