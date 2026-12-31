//! Popovers, modals and context menus over a window.

use gpui::Context;

use super::{AgentTarget, ContextMenuState, DesktopSession, MenuAnchor, WindowSlot};
use crate::v1;

impl DesktopSession {
    #[doc(hidden)]
    pub fn new_thread_open_seq(&self) -> u64 {
        self.new_thread_open_seq
    }

    /// Every open starts in the default mode, so the mode of an earlier one never stays.
    pub(super) fn set_new_thread_popover_open(&mut self, open: bool) {
        if open {
            self.new_thread_open_mode = self.default_interaction_mode;
        }
        if self.new_thread_popover_open != open {
            self.new_thread_popover_open = open;
            self.new_thread_open_seq = self.new_thread_open_seq.wrapping_add(1);
        }
    }

    pub fn open_new_thread_popover(&mut self, cx: &mut Context<Self>) {
        self.open_new_thread_popover_for(None, cx);
    }

    pub fn open_new_thread_popover_with_mode(
        &mut self,
        mode: v1::InteractionMode,
        cx: &mut Context<Self>,
    ) {
        self.open_new_thread_popover(cx);
        self.new_thread_open_mode = mode;
    }

    pub fn close_new_thread_popover(&mut self, cx: &mut Context<Self>) {
        if self.new_thread_popover_open || self.new_thread_initial_project_id.is_some() {
            self.set_new_thread_popover_open(false);
            self.new_thread_initial_project_id = None;
            cx.notify();
        }
    }

    pub fn toggle_account_popover(&mut self, cx: &mut Context<Self>) {
        let next = !self.account_popover_open;
        if next {
            self.clear_main_window_context_menu();
            self.set_new_thread_popover_open(false);
            self.route_picker_open = false;
            self.command_palette_open = false;
            self.command_palette_query.clear();
        }
        self.account_popover_open = next;
        cx.notify();
    }

    pub fn close_account_popover(&mut self, cx: &mut Context<Self>) {
        if self.account_popover_open {
            self.account_popover_open = false;
            cx.notify();
        }
    }

    pub fn open_route_picker_for(&mut self, agent_id: Option<String>, cx: &mut Context<Self>) {
        self.clear_main_window_context_menu();
        self.set_new_thread_popover_open(false);
        self.new_thread_initial_project_id = None;
        self.account_popover_open = false;
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.route_picker_target_agent = agent_id.or_else(|| self.composer_target_agent_id());
        self.route_picker_open = true;
        cx.notify();
    }

    pub fn open_import_modal(&mut self, cx: &mut Context<Self>) {
        self.clear_main_window_context_menu();
        self.account_popover_open = false;
        self.route_picker_open = false;
        self.set_new_thread_popover_open(false);
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.reset_palette_search_state();
        self.center.drawer_open = false;
        self.center.pending_agent_jump = None;
        self.import_modal_open = true;
        self.refresh_imports(cx);
        cx.notify();
    }

    pub fn close_import_modal(&mut self, cx: &mut Context<Self>) {
        if self.import_modal_open {
            self.import_modal_open = false;
            cx.notify();
        }
    }

    pub fn toggle_import_modal(&mut self, cx: &mut Context<Self>) {
        if self.import_modal_open {
            self.close_import_modal(cx);
        } else {
            self.open_import_modal(cx);
        }
    }

    fn is_main_window_id(&self, window_id: Option<gpui::WindowId>) -> bool {
        match (window_id, self.main_window_id) {
            (None, _) => true,
            (Some(owner), Some(main_id)) => owner == main_id,
            (Some(owner), None) => !self.window_registry.values().any(
                |slot| matches!(slot, WindowSlot::Open(handle) if handle.window_id() == owner),
            ),
        }
    }

    pub(super) fn context_menu_owned_by_main_window(&self) -> bool {
        self.context_menu
            .as_ref()
            .is_some_and(|menu| self.is_main_window_id(menu.window_id))
    }

    pub(super) fn clear_main_window_context_menu(&mut self) {
        if self.context_menu_owned_by_main_window() {
            self.context_menu = None;
        }
    }

    pub fn open_context_menu_in_window(
        &mut self,
        agent_id: String,
        position: (f32, f32),
        window_id: Option<gpui::WindowId>,
        cx: &mut Context<Self>,
    ) {
        let target = self.resolve_agent_target(&agent_id);
        if self.is_main_window_id(window_id) {
            self.selected_agent_id = Some(agent_id.clone());
        }
        self.context_menu = Some(ContextMenuState {
            agent_id,
            position,
            target,
            selected_index: 0,
            window_id,
        });
        cx.notify();
    }

    pub fn open_context_menu_for_target_in_window(
        &mut self,
        target: AgentTarget,
        anchor: MenuAnchor,
        window_id: Option<gpui::WindowId>,
        cx: &mut Context<Self>,
    ) {
        if self.is_main_window_id(window_id) {
            self.selected_agent_id = Some(target.agent_id.clone());
        }
        self.context_menu = Some(ContextMenuState {
            agent_id: target.agent_id.clone(),
            position: anchor.as_tuple(),
            target: Some(target),
            selected_index: 0,
            window_id,
        });
        cx.notify();
    }

    pub fn open_recovery_drawer(&mut self, recovery_id: String, cx: &mut Context<Self>) {
        self.center.drawer_open = false;
        self.center.recovery_drawer_batch = Some(recovery_id);
        self.recovery_drawer_open = true;
        cx.notify();
    }

    pub fn close_recovery_drawer(&mut self, cx: &mut Context<Self>) {
        if self.recovery_drawer_open || self.center.recovery_drawer_batch.is_some() {
            self.recovery_drawer_open = false;
            self.center.recovery_drawer_batch = None;
            cx.notify();
        }
    }

    /// The batch whose drawer is drawn; one that has left the snapshot is not.
    pub fn open_recovery_drawer_id(&self) -> Option<&str> {
        let batch = self.center.recovery_drawer_batch.as_deref();
        batch.filter(|id| {
            self.recovery_drawer_open && self.snapshot.recovery_batches.contains_key(*id)
        })
    }

    /// The flag without a batch, which only tests set, still takes one Escape.
    pub(super) fn recovery_drawer_takes_escape(&self) -> bool {
        self.open_recovery_drawer_id().is_some()
            || (self.recovery_drawer_open && self.center.recovery_drawer_batch.is_none())
    }

    pub fn active_recovery_banner(&self) -> Option<akort_client::RecoveryBanner> {
        if let Some(batch) = self
            .open_recovery_drawer_id()
            .and_then(|id| self.snapshot.recovery_batches.get(id))
        {
            return Some(akort_client::RecoveryBanner {
                recovery_id: batch.recovery_id.clone(),
                unresolved_count: batch.unresolved_count,
                total_leads: batch.total_leads,
            });
        }
        self.snapshot
            .recovery_banner_except(&self.center.seen_recoveries)
    }

    /// Dismisses the batch the banner showed, even if a newer one has arrived since.
    pub fn dismiss_recovery_banner(&mut self, recovery_id: &str, cx: &mut Context<Self>) {
        if self.center.recovery_drawer_batch.as_deref() == Some(recovery_id) {
            self.center.recovery_drawer_batch = None;
            self.recovery_drawer_open = false;
        }
        self.center.seen_recoveries.insert(recovery_id.to_owned());
        self.store.dismiss_recovery(recovery_id);
        cx.notify();
    }
}
