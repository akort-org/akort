//! Pop-out window: one surface of the shared session in its own OS window; closing it never stops work.

mod breadcrumb;
mod open;

use akort_ui_work::popout_state::PopoutLocalState;
pub use open::open_popout_window;

use std::sync::atomic::{AtomicU64, Ordering};

use akort_client::{AkortStore, Collection, InterestSpec, StoreSnapshot};
use gpui::{
    AnyElement, AppContext as _, ClickEvent, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

use crate::v1;
use crate::views::overlays;
use akort_ui_chat::agent_chat;
use akort_ui_chat::chat_view::registry::{self, Surface};
use akort_ui_kit::brand;
use akort_ui_kit::components;
use akort_ui_kit::layout::{CHROME_H, LayoutRects, PANEL_TOOLBAR_H, Rect, popout_layout};
use akort_ui_kit::repaint;
use akort_ui_kit::surface::placed;
use akort_ui_kit::theme;
use akort_ui_plan::plan;
use akort_ui_session::session::{
    AgentPresentation, AgentTarget, DesktopSession, PanelTab, PopoutSurface, SessionEvent,
    WindowKey, close_thread_interest_pair,
};
use akort_ui_work::grid;
use akort_ui_work::prs::{self, PrInteractionTarget};
use akort_ui_work::tree::{self, TreeCache, TreeInteractionTarget, TreeViewState};

static NEXT_POPOUT_INTEREST_ID: AtomicU64 = AtomicU64::new(1);

pub struct PopoutView {
    session: Entity<DesktopSession>,
    store: AkortStore,
    key: WindowKey,
    local: Entity<PopoutLocalState>,
    focus: FocusHandle,
    tree_interest_id: String,
    agent_target: Option<AgentTarget>,
    thread_interests: Option<(String, String)>,
    _observe: Subscription,
    _observe_store: Subscription,
    _observe_local: Subscription,
}

impl PopoutView {
    /// Opens per-window store interests for `key` and closes only this window's IDs on release.
    pub fn new(
        session: Entity<DesktopSession>,
        key: WindowKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        session.update(cx, |s, _| s.set_popout_opener(open_popout_window));
        let observe = cx.observe(&session, |_, _, cx| cx.notify());
        let observe_store = cx.subscribe(&session, |_, _, _: &SessionEvent, cx| cx.notify());
        let (selected_pr_id, pr_sub_tab, pr_diff_open) = {
            let s = session.read(cx);
            let pr_id = if matches!(key.surface, PopoutSurface::Prs) && !key.target_id.is_empty() {
                key.target_id.clone()
            } else {
                s.selected_pr_id.clone()
            };
            (pr_id, s.pr_sub_tab, s.pr_diff_open)
        };
        let local = cx.new(|_| PopoutLocalState {
            mission_id: key.mission_id.clone(),
            tree: TreeViewState {
                selected_agent_id: matches!(key.surface, PopoutSurface::Agent)
                    .then(|| key.target_id.clone()),
                ..TreeViewState::default()
            },
            cache: TreeCache::default(),
            selected_pr_id,
            pr_sub_tab,
            pr_diff_open,
        });
        let observe_local = cx.observe(&local, |_, _, cx| cx.notify());
        let focus = cx.focus_handle();
        focus.focus(window, cx);

        let store = session.read(cx).store.clone();
        let tree_interest_id = popout_interest_id(&key);
        let root_id = session
            .read(cx)
            .snapshot
            .missions
            .get(&key.mission_id)
            .map(|m| m.root_id.clone())
            .unwrap_or_default();
        store.open_interest(InterestSpec {
            interest_id: tree_interest_id.clone(),
            collection: Collection::Agents,
            target: v1::Target {
                mission_id: Some(key.mission_id.clone()),
                entity_id: (!root_id.is_empty()).then_some(root_id),
                ..Default::default()
            },
            filter: String::new(),
            page_size: 200,
        });

        let (agent_target, thread_interests) = {
            let s = session.read(cx);
            if let Some(target) = resolve_session_popout_agent_target(s, &key) {
                let prefix = next_popout_interest_prefix();
                let interests =
                    s.open_thread_interests(&prefix, &target.mission_id, &target.thread_id);
                (Some(target), Some(interests))
            } else {
                (None, None)
            }
        };

        let window_id = window.window_handle().window_id();
        let surfaces = repaint::Surfaces {
            panel: cx.entity_id(),
            chat: cx.entity_id(),
        };
        repaint::register(window_id, surfaces, cx);
        cx.on_release(move |view, cx| {
            repaint::unregister(window_id, surfaces, cx);
            registry::close(Surface::Popout, window_id, cx);
            view.store.close_interest(&view.tree_interest_id);
            if matches!(view.key.surface, PopoutSurface::Grid) {
                view.session
                    .read(cx)
                    .release_grid_turns(&Some(view.key.mission_id.clone()));
            }
            if let Some((transcript_id, queue_id)) = view.thread_interests.take() {
                view.session
                    .read(cx)
                    .close_thread_interests(&transcript_id, &queue_id);
            }
        })
        .detach();

        Self {
            session,
            store,
            key,
            local,
            focus,
            tree_interest_id,
            agent_target,
            thread_interests,
            _observe: observe,
            _observe_store: observe_store,
            _observe_local: observe_local,
        }
    }

    pub fn key(&self) -> &WindowKey {
        &self.key
    }

    pub fn local_state(&self) -> &Entity<PopoutLocalState> {
        &self.local
    }
}

impl Drop for PopoutView {
    fn drop(&mut self) {
        if let Some((transcript_id, queue_id)) = self.thread_interests.take() {
            close_thread_interest_pair(&self.store, &transcript_id, &queue_id);
        }
    }
}

pub fn next_popout_interest_prefix() -> String {
    let id = NEXT_POPOUT_INTEREST_ID.fetch_add(1, Ordering::Relaxed);
    format!("popout-{id}")
}

pub fn popout_interest_id(key: &WindowKey) -> String {
    format!("popout-{}-tree", key.interest_suffix())
}

/// Resolves a detached agent target strictly from its immutable `WindowKey`.
pub fn resolve_popout_agent_target(
    snapshot: &StoreSnapshot,
    key: &WindowKey,
) -> Option<AgentTarget> {
    if !matches!(key.surface, PopoutSurface::Agent) || key.target_id.is_empty() {
        return None;
    }
    let thread_id = snapshot.agents.get(&key.target_id)?.thread_id.clone();
    Some(AgentTarget {
        mission_id: key.mission_id.clone(),
        agent_id: key.target_id.clone(),
        thread_id,
    })
}

fn resolve_session_popout_agent_target(
    session: &DesktopSession,
    key: &WindowKey,
) -> Option<AgentTarget> {
    resolve_popout_agent_target(&session.snapshot, key)
        .or_else(|| resolve_popout_agent_target(&session.store.snapshot(), key))
}

impl Render for PopoutView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if matches!(self.key.surface, PopoutSurface::Agent) && self.thread_interests.is_none() {
            let s = self.session.read(cx);
            if let Some(target) = self
                .agent_target
                .clone()
                .or_else(|| resolve_session_popout_agent_target(s, &self.key))
            {
                let prefix = next_popout_interest_prefix();
                let interests =
                    s.open_thread_interests(&prefix, &target.mission_id, &target.thread_id);
                self.agent_target = Some(target);
                self.thread_interests = Some(interests);
            }
        }

        let viewport = window.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
        let mut layout = popout_layout(width, height);
        layout.chrome = Rect::new(0.0, 0.0, width.round(), CHROME_H);
        let panel_h = (height.round() - CHROME_H).max(0.0);
        layout.panel = Rect::new(0.0, CHROME_H, width.round(), panel_h);
        let (panel_toolbar, panel_body) = layout.panel.take_top(PANEL_TOOLBAR_H);
        layout.panel_toolbar = panel_toolbar;
        layout.panel_body = panel_body;

        let key = self.key.clone();
        let key_for_keys = key.clone();
        let agent_target = self.agent_target.clone();
        let agent_target_for_keys = agent_target.clone();
        let local = self.local.clone();
        let local_for_keys = local.clone();
        let window_id = window.window_handle().window_id();
        let body = self.session.update(cx, |session, cx| {
            let chrome =
                render_popout_chrome(session, &key, agent_target.as_ref(), &local, &layout, cx);
            let surface = render_surface(
                session,
                &key,
                agent_target.as_ref(),
                Some(window_id),
                &layout,
                &local,
                cx,
            );
            let overlay = overlays::render_overlays_for_window(
                session,
                &layout,
                Some(window_id),
                false,
                None,
                cx,
            );
            div()
                .relative()
                .size_full()
                .bg(theme::BG)
                .font_family(theme::FONT_SANS)
                .child(placed(layout.chrome).child(chrome))
                .child(placed(layout.panel).child(surface))
                .child(overlay)
        });
        div()
            .track_focus(&self.focus)
            .size_full()
            .bg(theme::BG)
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                let handled = this.session.update(cx, |s, cx| {
                    overlays::handle_context_menu_key_for_window(s, event, false, window, cx)
                });
                if handled {
                    cx.stop_propagation();
                    return;
                }
                let ks = &event.keystroke;
                if ks.key == "escape" {
                    let win_id = window.window_handle().window_id();
                    let dismissed_overlay = this.session.update(cx, |s, cx| {
                        if s.context_menu
                            .as_ref()
                            .is_some_and(|menu| menu.matches_window(win_id, false))
                        {
                            s.context_menu = None;
                            cx.notify();
                            return true;
                        }
                        false
                    });
                    if dismissed_overlay {
                        cx.stop_propagation();
                        return;
                    }
                    local_for_keys.update(cx, |local, cx| {
                        if local.dismiss_local_layer() {
                            cx.notify();
                        }
                    });
                } else if ks.modifiers.secondary(cx) && ks.key == "w" {
                    this.session.update(cx, |s, cx| {
                        return_to_main(
                            s,
                            &key_for_keys,
                            agent_target_for_keys.as_ref(),
                            &local_for_keys,
                            window,
                            cx,
                        );
                    });
                }
            }))
            .child(body)
    }
}

fn return_to_main(
    session: &mut DesktopSession,
    key: &WindowKey,
    agent_target: Option<&AgentTarget>,
    local: &Entity<PopoutLocalState>,
    window: &mut Window,
    cx: &mut Context<DesktopSession>,
) {
    let resolved_agent = if matches!(key.surface, PopoutSurface::Agent) {
        agent_target
            .cloned()
            .or_else(|| resolve_session_popout_agent_target(session, key))
    } else {
        None
    };
    if key.mission_id != session.active_mission_id {
        session.select_mission(key.mission_id.clone(), cx);
    }
    match key.surface {
        PopoutSurface::Tree => session.set_tab(PanelTab::Tree, cx),
        PopoutSurface::Grid => session.set_tab(PanelTab::Grid, cx),
        PopoutSurface::Plan => session.set_tab(PanelTab::Plan, cx),
        PopoutSurface::Prs => {
            let pr = local.read(cx);
            session.selected_pr_id = pr.selected_pr_id.clone();
            session.pr_sub_tab = pr.pr_sub_tab;
            session.pr_diff_open = pr.pr_diff_open;
            session.set_tab(PanelTab::Prs, cx);
        }
        PopoutSurface::Agent => {
            if let Some(target) = resolved_agent {
                session.open_agent_inline(target, cx);
            } else {
                session.select_agent(Some(key.target_id.clone()), cx);
            }
        }
    }
    session.window_registry.remove(key);
    cx.notify();
    window.remove_window();
}

fn render_popout_chrome(
    session: &DesktopSession,
    key: &WindowKey,
    agent_target: Option<&AgentTarget>,
    local: &Entity<PopoutLocalState>,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    let breadcrumb = breadcrumb::label(session, key);
    let return_key = key.clone();
    let return_target = agent_target.cloned();
    let return_local = local.clone();

    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .size_full()
        .px(px(14.0))
        .bg(theme::NAV)
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .overflow_hidden()
                .child(brand::pin_block_mark(18.0))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, breadcrumb)
                        .font_weight(FontWeight::MEDIUM)
                        .truncate(),
                ),
        )
        .child(
            components::secondary_button("popout-return", "Return to main window")
                .h(px(26.0))
                .px(px(10.0))
                .on_click(cx.listener(move |s, _: &ClickEvent, window, cx| {
                    return_to_main(
                        s,
                        &return_key,
                        return_target.as_ref(),
                        &return_local,
                        window,
                        cx,
                    );
                })),
        )
        .into_any_element()
}

/// Renders the pop-out's surface into `layout.panel`, bound to `key` and this window's local state.
fn render_surface(
    session: &mut DesktopSession,
    key: &WindowKey,
    agent_target: Option<&AgentTarget>,
    window_id: Option<gpui::WindowId>,
    layout: &LayoutRects,
    local: &Entity<PopoutLocalState>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    match key.surface {
        PopoutSurface::Tree => tree::render_tree_for_target(
            session,
            layout,
            &TreeInteractionTarget::Popout(local.clone()),
            cx,
        ),
        PopoutSurface::Agent => {
            let target = agent_target
                .cloned()
                .or_else(|| resolve_session_popout_agent_target(session, key))
                .unwrap_or_else(|| AgentTarget {
                    mission_id: key.mission_id.clone(),
                    agent_id: key.target_id.clone(),
                    thread_id: String::new(),
                });
            agent_chat::render_agent_chat_for_window(
                session,
                &target,
                AgentPresentation::Detached,
                window_id,
                layout,
                cx,
            )
        }
        PopoutSurface::Grid => grid::render_grid_for_mission(session, &key.mission_id, layout, cx),
        PopoutSurface::Plan => plan::render_plan_for_mission(session, &key.mission_id, layout, cx),
        PopoutSurface::Prs => prs::render_prs_for_target(
            session,
            layout,
            &PrInteractionTarget::Popout(local.clone()),
            cx,
        ),
    }
}

#[cfg(test)]
mod tests;
