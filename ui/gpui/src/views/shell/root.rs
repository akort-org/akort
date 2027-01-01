//! `RootView` lifecycle, focus arbitration, portrait splitter drag and render.

use std::time::Duration;

use gpui::{
    AppContext as _, Context, CursorStyle, Entity, FocusHandle, InteractiveElement, IntoElement,
    MouseButton, MouseMoveEvent, MouseUpEvent, ParentElement, Render, Styled, Window, div,
};

use crate::views::command_center::keys::{self as center_keys, CenterUi};
use crate::views::{overlays, popout, sidebar};
use akort_ui_chat::coordinator::{CoordinatorUiState, coordinator_composer_focus_handle};
use akort_ui_design::design_inspector::open;
use akort_ui_kit::layout::{LayoutMode, mode_for, portrait_fraction_from_pointer_y};
use akort_ui_kit::repaint;
use akort_ui_kit::shortcuts::{DismissTarget, ROOT_KEY_CONTEXT};
use akort_ui_kit::theme;
use akort_ui_session::session::{DesktopSession, ManagementView, OnboardingStep, SessionEvent};
use akort_ui_settings::settings::search_field;
use akort_ui_work::needs_you;

use super::dismiss::TopLayer;
use super::{
    Regions, Reporters, RootModel, RootView, SharedUi, ShellRegion, ShellUiState, Splitter,
    WindowLayers, arrange, layout_for, should_start_setup,
};

/// How often relative ages such as "4m ago" are drawn again.
pub(super) const AGE_TICK: Duration = Duration::from_secs(30);

/// Opens Step 01 if it is due; `false` while the project list or the stored skip is still unknown.
fn decide_setup(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) -> bool {
    if !session.projects_loaded || session.store.setup_skipped().is_none() {
        return false;
    }
    if should_start_setup(session) {
        let connect = ManagementView::Onboarding(OnboardingStep::Connect);
        session.open_management(Some(connect), cx);
    }
    true
}

impl RootView {
    pub fn new(
        session: Entity<DesktopSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let shell_ui = cx.new(|_| ShellUiState::default());
        let coordinator_ui = cx.new(|_| CoordinatorUiState::default());
        let main_window_id = window.window_handle().window_id();
        let layers = WindowLayers {
            shell: Some(shell_ui.clone()),
            window_id: Some(main_window_id),
            covers: Default::default(),
            portrait: Default::default(),
        };
        let center_ui = CenterUi::open(&session, layers.clone(), cx);
        let center_focus = center_ui.read(cx).focus.clone();
        let observe_session = cx.observe(&session, |this, session, cx| {
            if !this.setup_decided {
                this.setup_decided = session.update(cx, decide_setup);
            }
            this.model = RootModel::of(session.read(cx));
            let switch_seq = session.read(cx).mission_switch_seq;
            if this.mission_switch_seq != switch_seq {
                this.mission_switch_seq = switch_seq;
                this.shell_ui.update(cx, |ui, cx| {
                    if ui.close_menus() {
                        cx.notify();
                    }
                });
            }
            cx.notify();
        });
        let observe_store =
            cx.subscribe(&session, |this, session, SessionEvent::StoreChanged, cx| {
                let model = RootModel::of(session.read(cx));
                if model != this.model {
                    this.model = model;
                    // Another page is a UI change for all who read which one is open, not only the root.
                    session.update(cx, |_, cx| cx.notify());
                }
            });
        let observe_activation = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.cancel_splitter_drag(cx);
                this.session.update(cx, |s, cx| s.release_toasts(cx));
            }
        });
        let observe_focus_lost = cx.on_focus_lost(window, |this, window, cx| {
            match this.page_overlay(window, cx) {
                Some(overlay) => this.focus_overlay(overlay, window, cx),
                None => this.focus.focus(window, cx),
            }
        });
        // Runs before the key is handled, and Escape decides in `handle_dismiss_top_layer`.
        let armed_ui = center_ui.downgrade();
        let watch_keys = cx.intercept_keystrokes(move |event, window, cx| {
            let ks = &event.keystroke;
            let is_ours = window.window_handle().window_id() == main_window_id;
            if is_ours && ks.key != "escape" {
                armed_ui
                    .update(cx, |ui, cx| {
                        ui.disarm(cx);
                    })
                    .ok();
            }
        });
        let setup_decided = session.update(cx, |s, cx| {
            s.main_window_id = Some(main_window_id);
            s.set_popout_opener(popout::open_popout_window);
            if std::mem::take(&mut s.capture_design_inspector) {
                s.seed_design_capture();
                open::open_design_inspector(s, None, cx);
            }
            if !s.projects_loaded {
                s.refresh_projects(cx);
            }
            decide_setup(s, cx)
        });
        let model = RootModel::of(session.read(cx));
        let mission_switch_seq = session.read(cx).mission_switch_seq;
        let focus = cx.focus_handle();
        let palette_focus = cx.focus_handle();
        let overlay_focus = cx.focus_handle();
        if session.read(cx).settings_searching() {
            search_field::focus_search(window, cx);
        } else {
            focus.focus(window, cx);
        }
        let regions = Regions::open(
            &session,
            &SharedUi {
                shell: &shell_ui,
                coordinator: &coordinator_ui,
                center: &center_ui,
                covers: &layers.covers,
            },
            &palette_focus,
            &overlay_focus,
            window,
            cx,
        );
        repaint::register(main_window_id, regions.surfaces(), cx);
        overlays::own_lightbox_focus(main_window_id, cx);
        let over_inbox = layers.clone();
        needs_you::follow_cover(
            main_window_id,
            move |session, cx| over_inbox.lie_over_page(session, cx),
            cx,
        );
        cx.on_release(move |this, cx| {
            overlays::release_lightbox_focus(main_window_id, cx);
            needs_you::forget_cover(main_window_id, cx);
            repaint::unregister(main_window_id, this.regions.surfaces(), cx);
        })
        .detach();
        let age_ticks = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(AGE_TICK).await;
                if this
                    .update(cx, |this, cx| this.regions.refresh_ages(cx))
                    .is_err()
                {
                    break;
                }
            }
        });
        Self {
            session,
            shell_ui,
            center_ui,
            layers,
            focus,
            palette_focus,
            overlay_focus,
            center_focus,
            prior_focus: None,
            focused_overlay: None,
            mission_switch_seq,
            page_was_covered: false,
            drawn_model: model.clone(),
            model,
            regions,
            splitter_dragging: false,
            splitter_grab_offset: 0.0,
            splitter_hovered: false,
            focused_region: ShellRegion::Panel,
            render_count: 0,
            setup_decided,
            _observe_session: observe_session,
            _observe_store: observe_store,
            _observe_activation: observe_activation,
            _observe_focus_lost: observe_focus_lost,
            _watch_keys: watch_keys,
            _age_ticks: age_ticks,
        }
    }

    /// What lets the drawer and the page report which rows are on screen, or that something covers them.
    fn reporters(&self, model: &RootModel, window: &Window, cx: &Context<Self>) -> Reporters {
        const MENU: TopLayer = TopLayer::Layer(DismissTarget::ShellDropdown);
        const DRAWER: TopLayer = TopLayer::Layer(DismissTarget::CommandCenterDrawer);
        // The menu's backdrop fills the window, though it takes no focus.
        let menu_open = self.layers.top(self.session.read(cx), cx) == Some(MENU);
        let cover = self.page_overlay(window, cx);
        let drawer_covered = menu_open || cover != Some(DRAWER);
        Reporters {
            covers: self.layers.covers.clone(),
            press_watch: model
                .center_open
                .then(|| center_keys::press_watch(&self.center_ui)),
            page_covered: menu_open || cover.is_some(),
            center: model
                .center_open
                .then(|| center_keys::reporter(&self.center_ui, drawer_covered, cx)),
        }
    }

    pub fn session(&self) -> &Entity<DesktopSession> {
        &self.session
    }

    pub fn root_focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    pub fn palette_focus_handle(&self) -> &FocusHandle {
        &self.palette_focus
    }

    pub fn focused_region(&self) -> ShellRegion {
        self.focused_region
    }

    pub fn render_count(&self) -> u64 {
        self.render_count
    }

    pub(super) fn start_splitter_drag(
        &mut self,
        pointer_y: f32,
        splitter_y: f32,
        cx: &mut Context<Self>,
    ) {
        self.splitter_dragging = true;
        self.splitter_grab_offset = pointer_y - splitter_y;
        cx.notify();
    }

    pub(super) fn set_splitter_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if self.splitter_hovered != hovered {
            self.splitter_hovered = hovered;
            cx.notify();
        }
    }

    fn cancel_splitter_drag(&mut self, cx: &mut Context<Self>) {
        if self.splitter_dragging {
            self.splitter_dragging = false;
            self.splitter_grab_offset = 0.0;
            cx.notify();
        }
    }

    fn handle_root_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.splitter_dragging {
            return;
        }
        let viewport = window.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
        if mode_for(width, height) != LayoutMode::Portrait
            || event.pressed_button != Some(MouseButton::Left)
        {
            self.cancel_splitter_drag(cx);
            return;
        }
        let grab_offset = self.splitter_grab_offset;
        let frac =
            portrait_fraction_from_pointer_y(f32::from(event.position.y), height, grab_offset);
        self.session.update(cx, |session, cx| {
            session.set_portrait_fraction(frac, cx);
        });
    }

    fn handle_root_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.button == MouseButton::Left {
            self.cancel_splitter_drag(cx);
        }
    }
}

impl Render for RootView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.render_count = self.render_count.saturating_add(1);
        let viewport = window.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
        let portrait = mode_for(width, height) == LayoutMode::Portrait;
        if !portrait && (self.splitter_dragging || self.splitter_hovered) {
            self.splitter_dragging = false;
            self.splitter_hovered = false;
            self.splitter_grab_offset = 0.0;
        }

        let (model, layout) = {
            let session = self.session.read(cx);
            (RootModel::of(session), layout_for(session, width, height))
        };
        self.layers.portrait.set(portrait);
        let covered = self.layers.lie_over_page(self.session.read(cx), cx);
        let uncovered = std::mem::replace(&mut self.page_was_covered, covered) && !covered;
        if uncovered && needs_you::waits_for_uncover(cx) {
            window.defer(cx, repaint::panel);
        }
        let drawn = &self.drawn_model;
        let same_mission = drawn.mission_id == model.mission_id;
        let surface_transitioned = !same_mission
            || drawn.inline_target.is_some() && drawn.inline_target != model.inline_target
            || drawn.active_tab != model.active_tab
            || drawn.settings_visit != model.settings_visit
            || drawn.full_page_open() != model.full_page_open();
        self.drawn_model = model.clone();

        let coordinator_focus = coordinator_composer_focus_handle(cx);
        let focused = window.focused(cx);
        let on_coordinator =
            !model.full_page_open() && same_mission && focused.as_ref() == Some(&coordinator_focus);
        let on_rail_row = !model.full_page_open() && sidebar::is_row_focused(focused.as_ref(), cx);
        let keeps_focus = on_coordinator || on_rail_row;

        let overlay_involved =
            self.sync_overlay_focus(surface_transitioned, keeps_focus, window, cx);
        if !overlay_involved
            && (focused.is_none() || surface_transitioned)
            && focused.as_ref() != Some(&self.focus)
            && !keeps_focus
        {
            self.prior_focus = None;
            self.focus.focus(window, cx);
        }
        search_field::fold_when_done(&self.session, window, cx);

        let splitter = Splitter {
            root: Some(cx.weak_entity()),
            dragging: self.splitter_dragging,
            hovered: self.splitter_hovered,
        };
        let reporters = self.reporters(&model, window, cx);
        let body = arrange(
            &model,
            &layout,
            &splitter,
            &self.session,
            reporters,
            |part| self.regions.element(part),
        );

        let mut root = div()
            .id("akort-root")
            .key_context(ROOT_KEY_CONTEXT)
            .track_focus(&self.focus)
            .size_full()
            .bg(theme::BG)
            .on_action(cx.listener(Self::handle_toggle_palette))
            .on_action(cx.listener(Self::handle_toggle_sidebar))
            .on_action(cx.listener(Self::handle_toggle_panel))
            .on_action(cx.listener(Self::handle_dismiss_top_layer))
            .on_action(cx.listener(Self::handle_switch_tab_1))
            .on_action(cx.listener(Self::handle_switch_tab_2))
            .on_action(cx.listener(Self::handle_switch_tab_3))
            .on_action(cx.listener(Self::handle_switch_tab_4))
            .on_action(cx.listener(Self::handle_switch_tab_5))
            .on_action(cx.listener(Self::handle_switch_tab_6))
            .on_action(cx.listener(Self::handle_new_thread))
            .on_action(cx.listener(Self::handle_open_route_picker))
            .on_action(cx.listener(Self::handle_open_settings))
            .on_action(cx.listener(Self::handle_pop_out_active))
            .on_action(cx.listener(Self::handle_quote_selection))
            .on_action(cx.listener(Self::handle_zoom_reset))
            .on_action(cx.listener(Self::handle_zoom_in))
            .on_action(cx.listener(Self::handle_zoom_out))
            .capture_key_down(cx.listener(Self::handle_capture_key_down))
            .on_key_down(cx.listener(Self::handle_shifted_key_down))
            .on_mouse_move(cx.listener(Self::handle_root_mouse_move))
            .capture_any_mouse_up(cx.listener(Self::handle_root_mouse_up))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_root_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::handle_root_mouse_up))
            .child(body);
        if self.splitter_dragging {
            root = root.cursor(CursorStyle::ResizeUpDown);
        }
        root
    }
}
