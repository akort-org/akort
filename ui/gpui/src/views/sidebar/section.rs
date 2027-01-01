//! Draws the project list of the expanded sidebar.

use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, ListState, MouseButton, MouseDownEvent, ParentElement, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, div, list, px,
};

use super::project_row::{render_empty_project, render_project_header};
use super::rows::{MissionRow, RailContent, RailRow};
use super::thread_menu;
use super::truncated_notice::{render_load_failed_notice, render_truncated_notice};
use super::{ProjectsModel, ThreadStatus, col, hrow, icon_btn, rail_favicon};
use crate::views::shell::ShellUiState;
use akort_ui_kit::components;
use akort_ui_kit::theme::{self, AgentState, radius};
use akort_ui_session::favicon_cache::{FaviconCache, FaviconSurface};
use akort_ui_session::session::{DesktopSession, MenuAnchor};

/// What every row needs besides its own data.
pub(super) struct RailView<'a> {
    pub(super) shell_ui: Option<&'a Entity<ShellUiState>>,
    pub(super) in_drawer: bool,
    pub(super) bump: f32,
}

/// The project list. Only the rows in and near the viewport are built.
pub(crate) fn render_projects_section(
    model: &ProjectsModel,
    list_state: ListState,
    shell_ui: Option<&Entity<ShellUiState>>,
    in_drawer: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    cx.default_global::<FaviconCache>()
        .begin_render_pass(FaviconSurface::Rail);
    let menu_overlay = model
        .thread_menu
        .as_ref()
        .zip(shell_ui)
        .and_then(|(menu, ui)| {
            let RailContent::Rows(rows) = &*model.content.0 else {
                return None;
            };
            let row = rows.iter().find_map(|row| match row {
                RailRow::Mission(mission) if mission.id.as_ref() == menu.thread_id => Some(mission),
                _ => None,
            })?;
            Some(thread_menu::render_thread_menu(
                menu,
                row,
                model.thread_menu_selected,
                ui,
                bump,
                cx,
            ))
        });
    let (model_for_list, shell_ui_for_list, entity) =
        (model.clone(), shell_ui.cloned(), cx.entity());
    let rows = list(list_state, move |ix, _, cx| {
        let RailContent::Rows(rows) = &*model_for_list.content.0 else {
            return div().into_any_element();
        };
        let Some(row) = rows.get(ix) else {
            return div().into_any_element();
        };
        let view = RailView {
            shell_ui: shell_ui_for_list.as_ref(),
            in_drawer,
            bump,
        };
        let active_thread = model_for_list.active_thread.as_deref();
        let open_menu_thread = model_for_list
            .thread_menu
            .as_ref()
            .map(|m| m.thread_id.as_str());
        let element = entity.update(cx, |session, cx| {
            let favicon = match row {
                RailRow::Project { project, .. } => rail_favicon(project, session, cx),
                _ => None,
            };
            render_row(&view, row, favicon, active_thread, open_menu_thread, cx)
        });
        col()
            .w_full()
            .pt(px(row.gap()))
            .child(element)
            .into_any_element()
    });
    col()
        .id("rail-projects-scroll")
        .flex_1()
        .min_h_0()
        .child(rows.size_full())
        .children(menu_overlay)
        .into_any_element()
}

fn render_row(
    view: &RailView,
    row: &RailRow,
    favicon: Option<Arc<RenderImage>>,
    active_thread: Option<&str>,
    open_menu_thread: Option<&str>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    akort_ui_kit::scale_counters::built(akort_ui_kit::scale_counters::Surface::Sidebar);
    match row {
        RailRow::Header { filter_active } => render_list_header(view, *filter_active, cx),
        RailRow::NewProject => render_new_project(view, cx),
        RailRow::Project {
            project,
            collapsed,
            remote_host,
        } => render_project_header(
            view,
            project,
            *collapsed,
            remote_host.as_deref(),
            favicon,
            cx,
        ),
        RailRow::Empty {
            project_id,
            archived,
        } => render_empty_project(view, project_id, *archived, cx),
        RailRow::Mission(row) => {
            let active = active_thread == Some(row.id.as_ref());
            let menu_open = open_menu_thread == Some(row.id.as_ref());
            render_mission_row(view, row, active, menu_open, cx)
        }
        RailRow::ArchivedThreadsToggle {
            project_id,
            count,
            expanded,
        } => render_archived_threads_toggle(view, project_id, *count, *expanded, cx),
        RailRow::ArchivedToggle { count, expanded } => {
            render_archived_toggle(view, *count, *expanded, cx)
        }
        RailRow::LoadFailed { reason } => render_load_failed_notice(reason, view.bump, cx),
        RailRow::Truncated => render_truncated_notice(view.bump),
    }
}

/// Every state is the same 7px dot in the same 12px slot, so titles never shift.
fn thread_dot(status: ThreadStatus) -> Div {
    let color = status.state().map_or(theme::EDGE_IDLE, AgentState::color);
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(12.0))
        .child(div().size(px(7.0)).rounded_full().bg(color))
}

fn render_mission_row(
    view: &RailView,
    row: &MissionRow,
    active: bool,
    menu_open: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let RailView { shell_ui, bump, .. } = *view;
    let MissionRow {
        id,
        title,
        status,
        route,
        archived,
        ..
    } = row.clone();
    if let Some(input) = thread_menu::renaming_input(id.as_ref(), cx) {
        let input_selector = format!("rail-mission-rename-input-{id}");
        return hrow()
            .id(SharedString::from(format!("rail-mission-{id}")))
            .debug_selector({
                let id = id.clone();
                move || format!("rail-mission-{id}")
            })
            .flex_none()
            .min_w_0()
            .h(px(32.0))
            .gap(px(8.0))
            .mx(px(8.0))
            .px(px(10.0))
            .rounded(px(radius::BTN))
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::BORDER_PRIMARY)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .capture_key_down(cx.listener(|_, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key.as_str() == "escape" {
                    cx.stop_propagation();
                    thread_menu::cancel_rename(window, cx);
                }
            }))
            .child(thread_dot(status))
            .child(
                div()
                    .debug_selector(move || input_selector)
                    .flex_1()
                    .min_w_0()
                    .child(input),
            )
            .into_any_element();
    }

    let summary = status.summary(route);
    let count = status.agent_count();
    let row_focus = thread_menu::row_focus(id.as_ref(), cx);
    let hover_group = SharedString::from(format!("rail-mission-group-{id}"));
    let menu_ui = shell_ui.cloned();
    let menu_btn = icon_btn(
        format!("rail-mission-menu-{id}"),
        24.0,
        radius::CHIP,
        "ellipsis",
        13.0,
        theme::TERTIARY,
        "Thread actions",
    )
    .hover(|s| s.bg(theme::SURFACE_ACTIVE))
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .on_click(cx.listener({
        let id = id.to_string();
        let menu_ui = menu_ui.clone();
        move |_, event: &ClickEvent, window, cx| {
            cx.stop_propagation();
            if let Some(ui) = &menu_ui {
                let pos = event.position();
                thread_menu::open_menu(
                    id.clone(),
                    MenuAnchor::new(f32::from(pos.x), f32::from(pos.y)),
                    ui,
                    window,
                    cx,
                );
            }
        }
    }));
    let mut actions = hrow()
        .absolute()
        .right(px(4.0))
        .top(px(4.0))
        .rounded(px(radius::CHIP))
        .bg(theme::RAISED)
        .child(menu_btn);
    if !menu_open {
        actions = actions
            .invisible()
            .group_hover(hover_group.clone(), |s| s.visible());
    }
    let text_color = if active {
        theme::INK
    } else if archived {
        theme::MUTED
    } else {
        theme::BODY
    };
    let right_click_ui = shell_ui.cloned();
    let key_ui = shell_ui.cloned();
    let row = hrow()
        .id(SharedString::from(format!("rail-mission-{id}")))
        .debug_selector({
            let id = id.clone();
            move || format!("rail-mission-{id}")
        })
        .group(hover_group)
        .relative()
        .track_focus(&row_focus)
        .flex_none()
        .min_w_0()
        .h(px(32.0))
        .gap(px(8.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(radius::BTN))
        .cursor_pointer()
        .child(thread_dot(status))
        .child(
            components::text(theme::size::NODE_TITLE + bump, text_color, title.clone())
                .flex_1()
                .min_w_0()
                .truncate()
                .font_weight(if active {
                    FontWeight::MEDIUM
                } else {
                    FontWeight::NORMAL
                }),
        )
        .children((count > 0).then(|| {
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                count.to_string(),
            )
            .flex_none()
        }))
        .child(actions)
        .tooltip(components::text_tooltip(format!("{title} · {summary}")))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener({
                let id = id.to_string();
                move |_, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    if let Some(ui) = &right_click_ui {
                        thread_menu::open_menu(
                            id.clone(),
                            MenuAnchor::new(
                                f32::from(event.position.x),
                                f32::from(event.position.y),
                            ),
                            ui,
                            window,
                            cx,
                        );
                    }
                }
            }),
        )
        .on_key_down(cx.listener({
            let id = id.to_string();
            let title = title.to_string();
            move |s, event: &KeyDownEvent, window, cx| {
                let ks = &event.keystroke;
                if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
                    return;
                }
                match ks.key.as_str() {
                    "enter" | "space" => {
                        cx.stop_propagation();
                        s.select_mission(id.clone(), cx);
                    }
                    "f2" => {
                        cx.stop_propagation();
                        thread_menu::start_rename(id.clone(), title.clone(), bump, window, cx);
                    }
                    "f10" if ks.modifiers.shift => {
                        cx.stop_propagation();
                        if let Some(ui) = &key_ui {
                            thread_menu::open_menu(
                                id.clone(),
                                MenuAnchor::new(220.0, 140.0),
                                ui,
                                window,
                                cx,
                            );
                        }
                    }
                    "m" if !ks.modifiers.shift => {
                        cx.stop_propagation();
                        if let Some(ui) = &key_ui {
                            thread_menu::open_menu(
                                id.clone(),
                                MenuAnchor::new(220.0, 140.0),
                                ui,
                                window,
                                cx,
                            );
                        }
                    }
                    _ => {}
                }
            }
        }))
        .on_click(cx.listener({
            let click_focus = row_focus.clone();
            move |s, _: &ClickEvent, window, cx| {
                window.focus(&click_focus, cx);
                s.select_mission(id.to_string(), cx);
            }
        }));
    if active {
        row.bg(theme::SURFACE_ACTIVE).into_any_element()
    } else {
        row.hover(|s| s.bg(theme::RAISED)).into_any_element()
    }
}

fn render_archived_threads_toggle(
    view: &RailView,
    project_id: &str,
    count: usize,
    expanded: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let RailView { shell_ui, bump, .. } = *view;
    let toggle_ui = shell_ui.cloned();
    let key_ui = shell_ui.cloned();
    let pid = project_id.to_owned();
    let key_pid = project_id.to_owned();
    let focus_key = format!("archived-threads-{project_id}");
    let focus = thread_menu::row_focus(&focus_key, cx);
    let chevron = if expanded {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let toggle_id = SharedString::from(format!("rail-archived-threads-{project_id}"));
    hrow()
        .id(toggle_id.clone())
        .debug_selector(move || toggle_id.to_string())
        .track_focus(&focus)
        .gap(px(6.0))
        .h(px(28.0))
        .mx(px(8.0))
        .pl(px(22.0))
        .pr(px(10.0))
        .rounded(px(radius::BTN))
        .hover(|s| s.bg(theme::RAISED))
        .cursor_pointer()
        .child(components::icon(chevron, 11.0, theme::TERTIARY))
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                format!("Archived ({count})"),
            )
            .font_weight(FontWeight::MEDIUM),
        )
        .on_key_down(cx.listener(move |_, event: &KeyDownEvent, _, cx| {
            let ks = &event.keystroke;
            if ks.modifiers.control || ks.modifiers.platform || ks.modifiers.alt {
                return;
            }
            if matches!(ks.key.as_str(), "enter" | "space")
                && let Some(ui) = &key_ui
            {
                cx.stop_propagation();
                ui.update(cx, |s, cx| {
                    if !s.archived_threads.remove(&key_pid) {
                        s.archived_threads.insert(key_pid.clone());
                    }
                    cx.notify();
                });
            }
        }))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            if let Some(ui) = &toggle_ui {
                ui.update(cx, |s, cx| {
                    if !s.archived_threads.remove(&pid) {
                        s.archived_threads.insert(pid.clone());
                    }
                    cx.notify();
                });
            }
        }))
        .into_any_element()
}

fn render_list_header(
    view: &RailView,
    filter_active: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let RailView {
        shell_ui,
        in_drawer,
        ..
    } = *view;
    let filter_ui = shell_ui.cloned();
    let new_btn = icon_btn(
        "rail-new-project",
        24.0,
        radius::CHIP,
        "plus",
        13.0,
        theme::TERTIARY,
        "New project",
    )
    .hover(|s| s.bg(theme::RAISED))
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        if in_drawer {
            s.set_drawer_open(false, cx);
        }
        s.open_create_project_flow(cx);
    }));
    let (f_color, f_tip) = if filter_active {
        (theme::ACCENT, "Show all threads")
    } else {
        (theme::TERTIARY, "Active threads")
    };
    let filter_btn = icon_btn(
        "rail-projects-filter",
        24.0,
        radius::CHIP,
        "list-filter",
        13.0,
        f_color,
        f_tip,
    )
    .bg(if filter_active {
        theme::PANEL
    } else {
        theme::NAV
    })
    .hover(|s| s.bg(theme::RAISED))
    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
        if let Some(ui) = &filter_ui {
            ui.update(cx, |s, cx| {
                s.filter_active_missions = !s.filter_active_missions;
                cx.notify();
            });
        }
    }));

    hrow()
        .justify_between()
        .flex_none()
        .pl(px(18.0))
        .pr(px(12.0))
        .child(components::section_label("PROJECTS"))
        .child(hrow().gap(px(2.0)).child(new_btn).child(filter_btn))
        .into_any_element()
}

fn render_new_project(view: &RailView, cx: &mut Context<DesktopSession>) -> AnyElement {
    let RailView {
        in_drawer, bump, ..
    } = *view;
    hrow()
        .id("rail-empty-new-project")
        .gap(px(8.0))
        .mx(px(10.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(radius::BTN))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .child(components::icon("plus", 13.0, theme::ACCENT))
        .child(
            components::text(theme::size::CHROME_SMALL + bump, theme::INK, "New project")
                .font_weight(FontWeight::MEDIUM),
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            if in_drawer {
                s.set_drawer_open(false, cx);
            }
            s.open_create_project_flow(cx);
        }))
        .into_any_element()
}

fn render_archived_toggle(
    view: &RailView,
    count: usize,
    expanded: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let RailView { shell_ui, bump, .. } = *view;
    let archived_ui = shell_ui.cloned();
    let chevron = if expanded {
        "chevron-down"
    } else {
        "chevron-right"
    };
    hrow()
        .id("rail-archived-projects-toggle")
        .debug_selector(|| "rail-archived-projects-toggle".to_owned())
        .gap(px(8.0))
        .h(px(32.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(radius::BTN))
        .hover(|s| s.bg(theme::RAISED))
        .cursor_pointer()
        .child(components::icon(chevron, 12.0, theme::TERTIARY))
        .child(components::icon("archive", 12.0, theme::TERTIARY))
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                theme::TERTIARY,
                format!("Archived ({})", count),
            )
            .font_weight(FontWeight::MEDIUM),
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            if let Some(ui) = &archived_ui {
                ui.update(cx, |s, cx| {
                    s.toggle_archived_projects();
                    cx.notify();
                });
            }
        }))
        .into_any_element()
}
