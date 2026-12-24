//! Pop-out window: one surface of the shared session in its own OS window; closing it never stops work.

mod breadcrumb;
mod open;

pub use open::open_popout_window;

use std::sync::atomic::{AtomicU64, Ordering};

use akort_client::{AkortStore, Collection, InterestSpec, StoreSnapshot};
use gpui::{
    AnyElement, AppContext as _, ClickEvent, Context, Entity, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render,
    StatefulInteractiveElement, Styled, Subscription, Window, div, px,
};

use crate::brand;
use crate::components;
use crate::layout::{CHROME_H, LayoutRects, PANEL_TOOLBAR_H, Rect, popout_layout};
use crate::session::{
    AgentPresentation, AgentTarget, DesktopSession, PanelTab, PopoutSurface, PrSubTab,
    SessionEvent, WindowKey, close_thread_interest_pair,
};
use crate::theme;
use crate::v1;
use crate::views::chat_view::registry::{self, Surface};
use crate::views::prs::PrInteractionTarget;
use crate::views::tree::{TreeCache, TreeInteractionTarget, TreeViewState};
use crate::views::{agent_chat, grid, overlays, placed, plan, prs, repaint, tree};

static NEXT_POPOUT_INTEREST_ID: AtomicU64 = AtomicU64::new(1);

/// Window-local view state; only this pop-out's handlers mutate it.
#[derive(Debug, Default)]
pub struct PopoutLocalState {
    pub mission_id: String,
    pub tree: TreeViewState,
    pub cache: TreeCache,
    pub selected_pr_id: String,
    pub pr_sub_tab: PrSubTab,
    pub pr_diff_open: bool,
}

impl PopoutLocalState {
    pub fn dismiss_local_layer(&mut self) -> bool {
        if self.pr_diff_open {
            self.pr_diff_open = false;
            if self.pr_sub_tab == PrSubTab::Changes {
                self.pr_sub_tab = PrSubTab::Overview;
            }
            return true;
        }
        self.tree.selected_agent_id.take().is_some()
    }
}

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
mod tests {
    use super::*;
    use akort_client::shadow::atlas::ENV_LOCAL;
    use akort_client::shadow::atlas::{AGENT_MAP_VIEW, MISSION_LIVE, THREAD_MAP_VIEW};
    use akort_client::{BackendMode, DeviceScope, connect};

    use crate::session::{
        bootstrap_store, open_inline_interest_pair, open_thread_interest_pair,
        thread_interests_live,
    };

    #[test]
    fn escape_dismisses_only_popout_local_layers_in_order() {
        let mut local = PopoutLocalState {
            mission_id: "mission-live-courier".to_owned(),
            tree: TreeViewState {
                selected_agent_id: Some("agent-map-view".to_owned()),
                ..TreeViewState::default()
            },
            cache: TreeCache::default(),
            selected_pr_id: "pr-248".to_owned(),
            pr_sub_tab: PrSubTab::Changes,
            pr_diff_open: true,
        };

        assert!(local.dismiss_local_layer());
        assert!(!local.pr_diff_open);
        assert_eq!(local.pr_sub_tab, PrSubTab::Overview);
        assert_eq!(
            local.tree.selected_agent_id.as_deref(),
            Some("agent-map-view")
        );

        assert!(local.dismiss_local_layer());
        assert!(local.tree.selected_agent_id.is_none());

        assert!(!local.dismiss_local_layer());
    }

    #[test]
    fn detached_grid_nested_popout_key_carries_detached_mission_id() {
        let detached_grid_key = WindowKey {
            mission_id: "mission-live-courier".to_owned(),
            surface: PopoutSurface::Grid,
            target_id: "grid".to_owned(),
        };
        let nested = grid::grid_pane_popout_key(&detached_grid_key.mission_id, "agent-map-view");
        assert_eq!(nested.mission_id, "mission-live-courier");
        assert_eq!(nested.surface, PopoutSurface::Agent);
        assert_eq!(nested.target_id, "agent-map-view");
    }

    #[tokio::test]
    async fn popout_thread_interests_are_unique_and_isolated_from_inline() {
        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        bootstrap_store(&store).await.expect("store bootstraps");

        let mut inline_gen = 0u64;
        let mut inline_transcript = None;
        let mut inline_queue = None;
        let (inline_t, inline_q) = open_inline_interest_pair(
            &store,
            &mut inline_gen,
            &mut inline_transcript,
            &mut inline_queue,
            MISSION_LIVE,
            THREAD_MAP_VIEW,
        );

        let prefix_1 = next_popout_interest_prefix();
        let prefix_2 = next_popout_interest_prefix();
        assert_ne!(prefix_1, prefix_2);
        assert!(prefix_1.starts_with("popout-"));
        assert!(prefix_2.starts_with("popout-"));

        let (p1_t, p1_q) =
            open_thread_interest_pair(&store, &prefix_1, MISSION_LIVE, THREAD_MAP_VIEW);
        let (p2_t, p2_q) =
            open_thread_interest_pair(&store, &prefix_2, MISSION_LIVE, THREAD_MAP_VIEW);

        assert_ne!(p1_t, inline_t);
        assert_ne!(p1_q, inline_q);
        assert_ne!(p1_t, p2_t);
        assert_ne!(p1_q, p2_q);
        assert!(!p1_t.starts_with("inline-"));
        assert!(!p2_t.starts_with("inline-"));

        store
            .wait_for({
                let (inline_t, inline_q) = (inline_t.clone(), inline_q.clone());
                let (p1_t, p1_q) = (p1_t.clone(), p1_q.clone());
                let (p2_t, p2_q) = (p2_t.clone(), p2_q.clone());
                move |s| {
                    thread_interests_live(s, &inline_t, &inline_q)
                        && thread_interests_live(s, &p1_t, &p1_q)
                        && thread_interests_live(s, &p2_t, &p2_q)
                }
            })
            .await
            .expect("all three thread interest pairs become live");

        close_thread_interest_pair(&store, &p1_t, &p1_q);
        store
            .wait_for({
                let (p1_t, p1_q) = (p1_t.clone(), p1_q.clone());
                move |s| s.interest(&p1_t).is_none() && s.interest(&p1_q).is_none()
            })
            .await
            .expect("first popout interest pair closes");

        let snap = store.snapshot();
        assert!(thread_interests_live(&snap, &p2_t, &p2_q));
        assert!(thread_interests_live(&snap, &inline_t, &inline_q));

        close_thread_interest_pair(&store, &p2_t, &p2_q);
        store
            .wait_for({
                let (p2_t, p2_q) = (p2_t.clone(), p2_q.clone());
                move |s| s.interest(&p2_t).is_none() && s.interest(&p2_q).is_none()
            })
            .await
            .expect("second popout interest pair closes");

        let snap = store.snapshot();
        assert!(thread_interests_live(&snap, &inline_t, &inline_q));
        store.close();
    }

    #[tokio::test]
    async fn popout_agent_target_stays_bound_to_immutable_window_key() {
        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        bootstrap_store(&store).await.expect("store bootstraps");
        let snap = store.snapshot();

        let key = WindowKey::agent(MISSION_LIVE, AGENT_MAP_VIEW);
        let resolved = resolve_popout_agent_target(&snap, &key)
            .expect("agent popout target resolves from immutable key");
        assert_eq!(resolved.mission_id, MISSION_LIVE);
        assert_eq!(resolved.agent_id, AGENT_MAP_VIEW);
        assert_eq!(resolved.thread_id, THREAD_MAP_VIEW);

        // Even if the main window switches to another mission, the key's mission_id is authoritative.
        let other_mission_key = WindowKey::agent("mission-other", AGENT_MAP_VIEW);
        let resolved_other = resolve_popout_agent_target(&snap, &other_mission_key)
            .expect("agent popout preserves its own key.mission_id");
        assert_eq!(resolved_other.mission_id, "mission-other");
        assert_eq!(resolved_other.agent_id, AGENT_MAP_VIEW);
        assert_eq!(resolved_other.thread_id, THREAD_MAP_VIEW);

        assert!(resolve_popout_agent_target(&snap, &WindowKey::tree(MISSION_LIVE)).is_none());
        store.close();
    }

    #[gpui::test]
    fn detached_tree_popout_supports_context_menu_overlay_and_keyboard_navigation(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Arc;

        use akort_client::shadow::atlas::AGENT_PR_WATCH;
        use gpui::{Modifiers, MouseButton, VisualContext as _, point, size};

        use crate::perf::layout_tree;
        use crate::views::tree::{build_topology, effective_camera, metrics_for_layout};

        let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt, store, shadow, "shadow", mission_id.clone(), false, cx)
        });
        let key = WindowKey::tree(mission_id);
        let (popout, vcx) =
            cx.add_window_view(|window, cx| PopoutView::new(session.clone(), key, window, cx));
        let mut vcx = vcx.clone();
        vcx.simulate_resize(size(px(1100.0), px(820.0)));
        vcx.run_until_parked();

        let pr_watch_center = session.read_with(&vcx, |s, _| {
            let mut layout = popout_layout(1100.0, 820.0);
            layout.chrome = Rect::new(0.0, 0.0, 1100.0, CHROME_H);
            layout.panel = Rect::new(0.0, CHROME_H, 1100.0, 820.0 - CHROME_H);
            let (panel_toolbar, panel_body) = layout.panel.take_top(PANEL_TOOLBAR_H);
            layout.panel_toolbar = panel_toolbar;
            layout.panel_body = panel_body;
            let root_id = s
                .active_mission()
                .map(|m| m.root_id.clone())
                .unwrap_or_default();
            let metrics = metrics_for_layout(&layout);
            let topo = build_topology(&s.snapshot.agents, &root_id, None, false, None, layout.mode);
            let tree_layout = layout_tree(&topo.nodes, metrics);
            let camera = effective_camera(&TreeViewState::default(), &layout, tree_layout.world);
            let card = tree_layout
                .card(AGENT_PR_WATCH)
                .expect("PR watch card visible");
            let (sx, sy) = camera.world_to_screen((card.rect.x, card.rect.y));
            (
                layout.panel_body.x + sx + (card.rect.w * camera.zoom) * 0.5,
                layout.panel_body.y + sy + (card.rect.h * camera.zoom) * 0.5,
            )
        });

        // Right-clicking a card in the detached Tree window opens the context menu overlay.
        let popout_win_id = vcx.window_handle().window_id();
        vcx.simulate_mouse_down(
            point(px(pr_watch_center.0), px(pr_watch_center.1)),
            MouseButton::Right,
            Modifiers::default(),
        );
        vcx.run_until_parked();
        session.read_with(&vcx, |s, _| {
            assert_eq!(
                s.context_menu.as_ref().map(|m| m.agent_id.as_str()),
                Some(AGENT_PR_WATCH)
            );
            assert_eq!(
                s.context_menu.as_ref().and_then(|m| m.window_id),
                Some(popout_win_id)
            );
            assert_eq!(s.context_menu.as_ref().map(|m| m.selected_index), Some(0));
        });

        // Up wraps 0 -> 9, Down wraps 9 -> 0, and Escape dismisses the menu cleanly.
        vcx.simulate_keystrokes("up");
        assert_eq!(
            session.read_with(&vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(9)
        );
        vcx.simulate_keystrokes("down");
        assert_eq!(
            session.read_with(&vcx, |s, _| s
                .context_menu
                .as_ref()
                .map(|m| m.selected_index)),
            Some(0)
        );
        popout
            .read_with(&vcx, |view, _| view.local_state().clone())
            .update(&mut vcx, |local, _| {
                local.tree.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
            });
        vcx.simulate_keystrokes("escape");
        session.read_with(&vcx, |s, _| {
            assert!(s.context_menu.is_none());
        });
        let local_sel = popout.read_with(&vcx, |view, cx| {
            view.local_state().read(cx).tree.selected_agent_id.clone()
        });
        assert_eq!(local_sel.as_deref(), Some(AGENT_MAP_VIEW));
    }

    #[gpui::test]
    fn popout_never_renders_or_dismisses_main_or_sibling_window_overlays(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Arc;

        use akort_client::shadow::atlas::AGENT_PR_WATCH;
        use gpui::{Modifiers, MouseButton, VisualContext as _, point, size};

        use crate::RootView;
        use crate::perf::layout_tree;
        use crate::shortcuts::register_keybindings;
        use crate::views::tree::{build_topology, effective_camera, metrics_for_layout};

        let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        cx.update(register_keybindings);
        let session = cx.new(|cx| {
            DesktopSession::new(rt, store, shadow, "shadow", mission_id.clone(), false, cx)
        });

        let (_root, main_vcx) =
            cx.add_window_view(|window, cx| RootView::new(session.clone(), window, cx));
        let mut main_vcx = main_vcx.clone();
        main_vcx.simulate_resize(size(px(1440.0), px(900.0)));
        main_vcx.run_until_parked();
        let main_win_id = main_vcx.window_handle().window_id();

        let (popout_a, popout_a_vcx) = cx.add_window_view(|window, cx| {
            PopoutView::new(
                session.clone(),
                WindowKey::tree(mission_id.clone()),
                window,
                cx,
            )
        });
        let mut popout_a_vcx = popout_a_vcx.clone();
        popout_a_vcx.simulate_resize(size(px(1100.0), px(820.0)));
        popout_a_vcx.run_until_parked();
        let popout_a_id = popout_a_vcx.window_handle().window_id();

        let (_popout_b, popout_b_vcx) = cx.add_window_view(|window, cx| {
            PopoutView::new(session.clone(), WindowKey::tree(mission_id), window, cx)
        });
        let mut popout_b_vcx = popout_b_vcx.clone();
        popout_b_vcx.simulate_resize(size(px(1100.0), px(820.0)));
        popout_b_vcx.run_until_parked();
        let popout_b_id = popout_b_vcx.window_handle().window_id();

        let card_center_in_popout = |agent_id: &str| {
            session.read_with(&popout_a_vcx, |s, _| {
                let mut layout = popout_layout(1100.0, 820.0);
                layout.chrome = Rect::new(0.0, 0.0, 1100.0, CHROME_H);
                layout.panel = Rect::new(0.0, CHROME_H, 1100.0, 820.0 - CHROME_H);
                let (panel_toolbar, panel_body) = layout.panel.take_top(PANEL_TOOLBAR_H);
                layout.panel_toolbar = panel_toolbar;
                layout.panel_body = panel_body;
                let root_id = s
                    .active_mission()
                    .map(|m| m.root_id.clone())
                    .unwrap_or_default();
                let metrics = metrics_for_layout(&layout);
                let topo =
                    build_topology(&s.snapshot.agents, &root_id, None, false, None, layout.mode);
                let tree_layout = layout_tree(&topo.nodes, metrics);
                let camera =
                    effective_camera(&TreeViewState::default(), &layout, tree_layout.world);
                let card = tree_layout.card(agent_id).expect("card visible in popout");
                let (sx, sy) = camera.world_to_screen((card.rect.x, card.rect.y));
                (
                    layout.panel_body.x + sx + (card.rect.w * camera.zoom) * 0.5,
                    layout.panel_body.y + sy + (card.rect.h * camera.zoom) * 0.5,
                )
            })
        };
        let pr_watch_center = card_center_in_popout(AGENT_PR_WATCH);
        let map_view_center = card_center_in_popout(AGENT_MAP_VIEW);

        // Open main-window overlays; pop-out A must neither render their scrims nor dismiss them.
        session.update(&mut main_vcx, |s, cx| {
            s.command_palette_open = true;
            s.route_picker_open = true;
            s.open_context_menu_in_window(
                AGENT_MAP_VIEW.to_owned(),
                (300.0, 200.0),
                Some(main_win_id),
                cx,
            );
        });
        popout_a
            .read_with(&popout_a_vcx, |view, _| view.local_state().clone())
            .update(&mut popout_a_vcx, |local, _| {
                local.tree.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
            });
        popout_a_vcx.run_until_parked();

        popout_a_vcx.simulate_keystrokes("down");
        popout_a_vcx.simulate_keystrokes("escape");
        session.read_with(&main_vcx, |s, _| {
            assert!(
                s.command_palette_open,
                "pop-out Escape must not close palette"
            );
            assert!(
                s.route_picker_open,
                "pop-out Escape must not close route picker"
            );
            assert_eq!(
                s.context_menu.as_ref().and_then(|m| m.window_id),
                Some(main_win_id),
                "pop-out Escape must not close main window context menu"
            );
            assert_eq!(s.context_menu.as_ref().map(|m| m.selected_index), Some(0));
        });
        let local_sel = popout_a.read_with(&popout_a_vcx, |view, cx| {
            view.local_state().read(cx).tree.selected_agent_id.clone()
        });
        assert!(
            local_sel.is_none(),
            "pop-out Escape should dismiss its own local selection"
        );

        // Right-clicking in pop-out A succeeds (no main-window scrim/backdrop rendered here).
        popout_a_vcx.simulate_mouse_down(
            point(px(pr_watch_center.0), px(pr_watch_center.1)),
            MouseButton::Right,
            Modifiers::default(),
        );
        popout_a_vcx.run_until_parked();
        session.read_with(&popout_a_vcx, |s, _| {
            assert_eq!(
                s.context_menu.as_ref().map(|m| m.agent_id.as_str()),
                Some(AGENT_PR_WATCH)
            );
            assert_eq!(
                s.context_menu.as_ref().and_then(|m| m.window_id),
                Some(popout_a_id)
            );
        });

        // Sibling pop-out B must ignore pop-out A's context menu keys, Escape, and backdrop.
        popout_b_vcx.simulate_keystrokes("down");
        popout_b_vcx.simulate_keystrokes("escape");
        session.read_with(&popout_b_vcx, |s, _| {
            assert_eq!(
                s.context_menu.as_ref().and_then(|m| m.window_id),
                Some(popout_a_id)
            );
            assert_eq!(s.context_menu.as_ref().map(|m| m.selected_index), Some(0));
        });

        popout_b_vcx.simulate_mouse_down(
            point(px(map_view_center.0), px(map_view_center.1)),
            MouseButton::Right,
            Modifiers::default(),
        );
        popout_b_vcx.run_until_parked();
        session.read_with(&popout_b_vcx, |s, _| {
            assert_eq!(
                s.context_menu.as_ref().map(|m| m.agent_id.as_str()),
                Some(AGENT_MAP_VIEW)
            );
            assert_eq!(
                s.context_menu.as_ref().and_then(|m| m.window_id),
                Some(popout_b_id)
            );
        });

        popout_b_vcx.simulate_keystrokes("escape");
        session.read_with(&popout_b_vcx, |s, _| {
            assert!(s.context_menu.is_none());
        });
    }

    #[gpui::test]
    fn return_to_main_same_mission_preserves_camera_and_selection(cx: &mut gpui::TestAppContext) {
        use std::sync::Arc;

        use akort_client::shadow::atlas::AGENT_MAP_VIEW;

        let rt = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            DesktopSession::new(rt, store, shadow, "shadow", mission_id.clone(), false, cx)
        });
        session.update(cx, |s, _| {
            s.tree_zoom = 1.42;
            s.tree_pan = (120.0, -45.0);
            s.tree_camera_custom = true;
            s.selected_agent_id = Some(AGENT_MAP_VIEW.to_owned());
        });
        let key = WindowKey::tree(mission_id);
        let (popout, vcx) = cx.add_window_view(|window, cx| {
            PopoutView::new(session.clone(), key.clone(), window, cx)
        });
        let mut vcx = vcx.clone();
        let local = popout.read_with(&vcx, |view, _| view.local_state().clone());
        vcx.update(|window, cx| {
            session.update(cx, |s, cx| {
                return_to_main(s, &key, None, &local, window, cx);
            });
        });

        session.read_with(cx, |s, _| {
            assert_eq!(s.tree_zoom, 1.42);
            assert_eq!(s.tree_pan, (120.0, -45.0));
            assert!(s.tree_camera_custom);
            assert_eq!(s.selected_agent_id.as_deref(), Some(AGENT_MAP_VIEW));
        });
    }
}
