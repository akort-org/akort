//! Pop-out windows: identity, opening and titles.

use gpui::{
    AppContext as _, Bounds, Context, TitlebarOptions, Window, WindowBounds, WindowOptions, px,
    size,
};

use super::{DesktopSession, PopoutSurface, WindowKey, WindowSlot, agent};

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
        self.window_registry
            .insert(key.clone(), WindowSlot::Opening);
        let title = self.popout_title(&key);
        let bounds = Bounds::centered(
            window.display(cx).map(|d| d.id()),
            size(px(1100.0), px(820.0)),
            cx,
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some(title.into()),
                ..Default::default()
            }),
            app_id: Some("akort".to_owned()),
            ..Default::default()
        };
        let session = cx.entity();
        let view_key = key.clone();
        let task = cx.open_window(options, move |window, cx| {
            cx.new(|cx| crate::views::popout::PopoutView::new(session, view_key, window, cx))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |session, cx| {
                match result {
                    Ok(handle) => {
                        session
                            .window_registry
                            .insert(key, WindowSlot::Open(handle.into()));
                    }
                    Err(error) => {
                        session.window_registry.remove(&key);
                        session.last_error = Some(format!("open window: {error}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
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
