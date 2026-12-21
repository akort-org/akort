//! Sidebar project grouping, active/archived sections, project icons, and folded project tiles.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    MouseButton, ParentElement, RenderImage, SharedString, Stateful, StatefulInteractiveElement,
    Styled, div, px,
};

use crate::components;
use crate::favicon_cache::{FaviconCache, favicon_cache_key};
use crate::layout::LayoutRects;
pub use crate::project_icon::project_monogram;
use crate::project_icon::{project_wants_favicon, render_project_icon};
use crate::session::DesktopSession;
use crate::theme;
use crate::v1;
use crate::views::onboarding;
use crate::views::shell::ShellUiState;

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectGroup {
    pub id: String,
    pub name: String,
    pub host: String,
    pub env_id: String,
    pub settings: Option<v1::ProjectSettings>,
    pub archived: bool,
    pub revision: u64,
    pub missions: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct GroupedProjects {
    pub active: Vec<ProjectGroup>,
    pub archived: Vec<ProjectGroup>,
}

struct ProjectMeta {
    name: String,
    env_id: String,
    settings: Option<v1::ProjectSettings>,
    archived: bool,
    revision: u64,
}

fn hrow() -> Div {
    div().flex().flex_row().items_center()
}

fn col() -> Div {
    div().flex().flex_col()
}

fn icon_btn(
    id: impl Into<SharedString>,
    size: f32,
    radius: f32,
    icon_name: &'static str,
    icon_px: f32,
    color: theme::Token,
    tooltip: &'static str,
) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded(px(radius))
        .cursor_pointer()
        .child(components::icon(icon_name, icon_px, color))
        .tooltip(components::text_tooltip(tooltip))
}

fn active_accent_bar(left: f32, top: f32, h: Option<f32>, bottom: Option<f32>) -> Div {
    let mut bar = div()
        .absolute()
        .left(px(left))
        .top(px(top))
        .w(px(2.0))
        .rounded(px(1.0))
        .bg(theme::ACCENT);
    if let Some(height) = h {
        bar = bar.h(px(height));
    }
    if let Some(b) = bottom {
        bar = bar.bottom(px(b));
    }
    bar
}

fn project_label_from_id(project_id: &str) -> String {
    let trimmed = project_id
        .trim()
        .strip_prefix("proj-")
        .or_else(|| project_id.trim().strip_prefix("project-"))
        .unwrap_or(project_id.trim());
    if trimmed.is_empty() {
        return "Workspace".to_owned();
    }
    trimmed
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |c| {
                format!("{}{}", c.to_ascii_uppercase(), chars.as_str())
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_local_env(session: &DesktopSession, env_id: &str) -> bool {
    env_id.is_empty() || env_id == session.snapshot.environment_id
}

fn route_kind_label(session: &DesktopSession, env_id: &str) -> &'static str {
    use v1::ConnectionRouteKind as Kind;
    match session
        .snapshot
        .preferred_route(env_id)
        .and_then(|r| r.kind)
        .and_then(|k| Kind::try_from(k).ok())
    {
        Some(Kind::Local) => "Local",
        Some(Kind::Lan) => "LAN",
        Some(Kind::Tailscale) => "Tailscale",
        Some(Kind::Ssh) => "SSH",
        Some(Kind::SelfHostedRelay) => "Sync",
        Some(Kind::DirectPublic) => "Direct",
        None if is_local_env(session, env_id) => "Local",
        None => "Sync",
    }
}

fn mission_counts<'a>(session: &'a DesktopSession, id: &str) -> Option<&'a v1::AgentCounts> {
    session.snapshot.missions.get(id)?.counts.as_ref()
}

fn mission_is_active(session: &DesktopSession, id: &str) -> bool {
    mission_counts(session, id).is_some_and(|c| c.running > 0 || c.needs_you > 0)
}

fn mission_status_indicator(session: &DesktopSession, id: &str) -> AnyElement {
    let counts = mission_counts(session, id);
    if counts.is_some_and(|c| c.needs_you == 0 && c.running > 0) {
        return div()
            .mt(px(3.0))
            .flex_none()
            .child(components::running_icon(
                SharedString::from(format!("rail-thread-running-{id}")),
                12.0,
                theme::RUNNING_DOT,
            ))
            .into_any_element();
    }
    let dot_color = match counts {
        Some(c) if c.needs_you > 0 => theme::NEEDS_YOU_DOT,
        Some(c) if c.running > 0 => theme::RUNNING_DOT,
        _ => theme::WAITING_DOT,
    };
    div()
        .mt(px(5.0))
        .size(px(8.0))
        .rounded_full()
        .flex_none()
        .bg(dot_color)
        .into_any_element()
}

fn mission_status_summary(session: &DesktopSession, mission_id: &str, env_id: &str) -> String {
    let mut parts = Vec::new();
    if let Some(c) = mission_counts(session, mission_id) {
        if c.running > 0 {
            parts.push(format!("{} Running", c.running));
        }
        if c.waiting > 0 {
            parts.push(format!("{} Waiting", c.waiting));
        }
        if parts.len() < 2 && c.needs_you > 0 {
            parts.push(format!("{} Needs you", c.needs_you));
        }
        if parts.is_empty() && c.done > 0 {
            parts.push(format!("{} Done", c.done));
        }
    }
    if !is_local_env(session, env_id) {
        let route_label = route_kind_label(session, env_id);
        if route_label != "Local" {
            parts.push(route_label.to_owned());
        }
    }
    if parts.is_empty() {
        "Idle".to_owned()
    } else {
        parts.join(" · ")
    }
}

fn group_env_id(session: &DesktopSession, missions: &[(String, String)], fallback: &str) -> String {
    missions
        .first()
        .and_then(|(id, _)| session.snapshot.missions.get(id))
        .and_then(|m| m.r#ref.as_ref())
        .map(|r| r.environment_id.as_str())
        .filter(|id| !id.is_empty())
        .or_else(|| (!fallback.is_empty()).then_some(fallback))
        .unwrap_or(session.snapshot.environment_id.as_str())
        .to_owned()
}

pub fn grouped_projects(session: &DesktopSession, active_only: bool) -> GroupedProjects {
    let mut meta: BTreeMap<String, ProjectMeta> = BTreeMap::new();
    for project in session.all_projects() {
        let Some(r) = project.r#ref.as_ref().filter(|r| !r.id.trim().is_empty()) else {
            continue;
        };
        let id = r.id.trim().to_owned();
        let name = if project.name.trim().is_empty() {
            project_label_from_id(&id)
        } else {
            project.name.trim().to_owned()
        };
        let archived = project.settings.as_ref().is_some_and(|s| s.archived);
        meta.insert(
            id,
            ProjectMeta {
                name,
                env_id: r.environment_id.clone(),
                settings: project.settings.clone(),
                archived,
                revision: r.revision,
            },
        );
    }

    let mut by_project: BTreeMap<String, Vec<(String, String)>> =
        meta.keys().map(|pid| (pid.clone(), Vec::new())).collect();
    for (id, m) in session.snapshot.missions.iter() {
        if m.archived
            || (active_only && !mission_is_active(session, id) && id != &session.active_mission_id)
        {
            continue;
        }
        let pid = if m.project_id.trim().is_empty() {
            "workspace".to_owned()
        } else {
            m.project_id.clone()
        };
        meta.entry(pid.clone()).or_insert_with(|| ProjectMeta {
            name: project_label_from_id(&pid),
            env_id: String::new(),
            settings: None,
            archived: false,
            revision: 0,
        });
        by_project
            .entry(pid)
            .or_default()
            .push((id.clone(), m.title.clone()));
    }

    let (mut active, mut archived) = (Vec::new(), Vec::new());
    for (pid, mut missions) in by_project {
        if active_only && missions.is_empty() {
            continue;
        }
        missions.sort_by(|(a_id, a_t), (b_id, b_t)| {
            (b_id == &session.active_mission_id)
                .cmp(&(a_id == &session.active_mission_id))
                .then_with(|| a_t.cmp(b_t))
                .then_with(|| a_id.cmp(b_id))
        });
        let m = meta.remove(&pid);
        let (name, proj_env, settings, is_archived, revision) = m.map_or_else(
            || (project_label_from_id(&pid), String::new(), None, false, 0),
            |m| (m.name, m.env_id, m.settings, m.archived, m.revision),
        );
        let env_id = group_env_id(session, &missions, &proj_env);
        let host = if is_local_env(session, &env_id) {
            route_kind_label(session, &env_id).to_owned()
        } else {
            session
                .snapshot
                .environments
                .get(&env_id)
                .map(|e| e.name.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| route_kind_label(session, &env_id).to_owned())
        };
        let group = ProjectGroup {
            id: pid,
            name,
            host,
            env_id,
            settings,
            archived: is_archived,
            revision,
            missions,
        };
        if group.archived {
            archived.push(group);
        } else {
            active.push(group);
        }
    }
    active.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    archived.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    GroupedProjects { active, archived }
}

fn resolve_project_favicon(
    group: &ProjectGroup,
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Option<Arc<RenderImage>> {
    if !project_wants_favicon(group.settings.as_ref()) {
        return None;
    }
    let path = group
        .settings
        .as_ref()
        .map_or("", |s| s.favicon_path.as_str());
    let key = favicon_cache_key(group.revision, path);
    FaviconCache::ensure_loaded(&group.id, &key, session, cx)
}

fn render_mission_row(
    session: &DesktopSession,
    id: String,
    title: String,
    env_id: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let active = id == session.active_mission_id
        && session.active_management.is_none()
        && !session.settings_open;
    let summary = mission_status_summary(session, &id, env_id);
    let mut row = div()
        .id(SharedString::from(format!("rail-mission-{id}")))
        .debug_selector({
            let id = id.clone();
            move || format!("rail-mission-{id}")
        })
        .relative()
        .flex()
        .flex_row()
        .items_start()
        .min_w_0()
        .gap(px(8.0))
        .py(px(6.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .cursor_pointer();
    row = if active {
        row.bg(theme::PANEL)
            .child(active_accent_bar(0.0, 6.0, None, Some(6.0)))
    } else {
        row.hover(|s| s.bg(theme::PANEL))
    };
    let weight = if active {
        FontWeight::MEDIUM
    } else {
        FontWeight::NORMAL
    };
    let color = if active { theme::INK } else { theme::BODY };
    row.child(mission_status_indicator(session, &id))
        .child(
            col()
                .flex_1()
                .min_w_0()
                .gap(px(2.0))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .truncate()
                        .text_size(theme::type_px(theme::size::CHROME, bump))
                        .font_weight(weight)
                        .text_color(color)
                        .child(title),
                )
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, summary)
                        .w_full()
                        .min_w_0()
                        .truncate(),
                ),
        )
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.select_mission(id.clone(), cx)))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_project_group(
    group: ProjectGroup,
    session: &DesktopSession,
    collapsed_projects: &HashSet<String>,
    shell_ui: Option<&Entity<ShellUiState>>,
    in_drawer: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let collapsed = collapsed_projects.contains(&group.id);
    let favicon = resolve_project_favicon(&group, session, cx);
    let icon_tile = render_project_icon(&group.name, group.settings.as_ref(), favicon, 20.0);
    let (pid, settings_pid, archive_pid) = (group.id.clone(), group.id.clone(), group.id.clone());
    let next_archived = !group.archived;
    let toggle_ui = shell_ui.cloned();

    let settings_btn = icon_btn(
        format!("rail-project-settings-{}", group.id),
        20.0,
        4.0,
        "settings",
        12.0,
        theme::TERTIARY,
        "Project settings",
    )
    .hover(|s| s.bg(theme::RAISED))
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        cx.stop_propagation();
        if in_drawer {
            s.set_drawer_open(false, cx);
        }
        s.open_project_settings(settings_pid.clone(), cx);
    }));

    let (arch_icon, arch_tip) = if group.archived {
        ("rotate-ccw", "Unarchive project")
    } else {
        ("archive", "Archive project")
    };
    let archive_btn = icon_btn(
        format!("rail-project-archive-{}", group.id),
        20.0,
        4.0,
        arch_icon,
        12.0,
        theme::TERTIARY,
        arch_tip,
    )
    .hover(|s| s.bg(theme::RAISED))
    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        cx.stop_propagation();
        s.toggle_project_archived(archive_pid.clone(), next_archived, cx);
    }));

    let name_color = if group.archived {
        theme::MUTED
    } else {
        theme::BODY
    };
    let chevron = if collapsed {
        "chevron-right"
    } else {
        "chevron-down"
    };
    let host_badge = div()
        .px(px(4.0))
        .py(px(1.0))
        .rounded(px(4.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::HAIRLINE)
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            group.host.clone(),
        ));
    let header = hrow()
        .id(SharedString::from(format!("rail-project-{}", group.id)))
        .debug_selector({
            let id = group.id.clone();
            move || format!("rail-project-{id}")
        })
        .justify_between()
        .gap(px(4.0))
        .px(px(10.0))
        .py(px(3.0))
        .rounded(px(6.0))
        .hover(|s| s.bg(theme::PANEL))
        .cursor_pointer()
        .child(
            hrow()
                .flex_1()
                .min_w_0()
                .gap(px(6.0))
                .child(components::icon(chevron, 12.0, theme::TERTIARY))
                .child(icon_tile)
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, name_color, group.name)
                        .font_weight(FontWeight::MEDIUM)
                        .truncate(),
                ),
        )
        .child(
            hrow()
                .flex_none()
                .gap(px(2.0))
                .child(settings_btn)
                .child(archive_btn)
                .child(host_badge),
        )
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            if let Some(ui) = &toggle_ui {
                ui.update(cx, |s, cx| {
                    s.toggle_project(&pid);
                    cx.notify();
                });
            }
        }));

    let mut section = col().gap(px(2.0)).child(header);
    if !collapsed {
        if group.missions.is_empty() {
            let empty_pid = group.id.clone();
            let archived_empty = group.archived;
            let empty_label = if archived_empty {
                "Project archived — Open settings to unarchive"
            } else {
                "No threads · New thread"
            };
            section = section.child(
                div()
                    .id(SharedString::from(format!(
                        "rail-project-empty-{}",
                        group.id
                    )))
                    .debug_selector({
                        let id = group.id.clone();
                        move || format!("rail-project-empty-{id}")
                    })
                    .mx(px(10.0))
                    .px(px(10.0))
                    .py(px(5.0))
                    .rounded(px(6.0))
                    .hover(|s| s.bg(theme::PANEL))
                    .cursor_pointer()
                    .child(components::text(
                        theme::size::CHROME_SMALL + bump,
                        theme::MUTED,
                        empty_label,
                    ))
                    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                        if in_drawer {
                            s.set_drawer_open(false, cx);
                        }
                        if archived_empty {
                            s.open_project_settings(empty_pid.clone(), cx);
                        } else {
                            s.open_new_thread_popover_for(Some(empty_pid.clone()), cx);
                        }
                    })),
            );
        }
        for (id, title) in group.missions {
            section = section.child(render_mission_row(
                session,
                id,
                title,
                &group.env_id,
                bump,
                cx,
            ));
        }
    }
    section.into_any_element()
}

pub(crate) fn render_projects_section(
    session: &DesktopSession,
    layout: &LayoutRects,
    shell_ui: Option<&Entity<ShellUiState>>,
    in_drawer: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    cx.default_global::<FaviconCache>().begin_render_pass();
    let bump = layout.type_bump;
    let (collapsed, filter_active, archived_expanded) = shell_ui
        .map(|ui| {
            let s = ui.read(cx);
            (
                s.collapsed_projects.clone(),
                s.filter_active_missions,
                s.archived_projects_expanded,
            )
        })
        .unwrap_or_default();

    let filter_ui = shell_ui.cloned();
    let new_btn = icon_btn(
        "rail-new-project",
        22.0,
        5.0,
        "plus",
        13.0,
        theme::TERTIARY,
        "New project",
    )
    .hover(|s| s.bg(theme::PANEL))
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        if in_drawer {
            s.set_drawer_open(false, cx);
        }
        onboarding::open_create_project_flow(s, cx);
    }));
    let (f_color, f_tip) = if filter_active {
        (theme::ACCENT, "Show all threads")
    } else {
        (theme::TERTIARY, "Active threads")
    };
    let filter_btn = icon_btn(
        "rail-projects-filter",
        22.0,
        5.0,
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
    .hover(|s| s.bg(theme::PANEL))
    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
        if let Some(ui) = &filter_ui {
            ui.update(cx, |s, cx| {
                s.filter_active_missions = !s.filter_active_missions;
                cx.notify();
            });
        }
    }));

    let header = hrow()
        .justify_between()
        .px(px(14.0))
        .child(components::section_label("PROJECTS"))
        .child(hrow().gap(px(2.0)).child(new_btn).child(filter_btn));

    let grouped = grouped_projects(session, filter_active);
    let mut list = col()
        .id("rail-projects-scroll")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .pt(px(10.0))
        .gap(px(8.0))
        .child(header);

    if grouped.active.is_empty() && grouped.archived.is_empty() && !filter_active {
        list = list.child(
            hrow()
                .id("rail-empty-new-project")
                .gap(px(8.0))
                .mx(px(10.0))
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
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
                    onboarding::open_create_project_flow(s, cx);
                })),
        );
    }

    for group in grouped.active {
        list = list.child(render_project_group(
            group, session, &collapsed, shell_ui, in_drawer, bump, cx,
        ));
    }

    if !grouped.archived.is_empty() {
        let archived_ui = shell_ui.cloned();
        let chevron = if archived_expanded {
            "chevron-down"
        } else {
            "chevron-right"
        };
        let toggle = hrow()
            .id("rail-archived-projects-toggle")
            .debug_selector(|| "rail-archived-projects-toggle".to_owned())
            .gap(px(6.0))
            .mx(px(8.0))
            .px(px(6.0))
            .py(px(4.0))
            .rounded(px(6.0))
            .hover(|s| s.bg(theme::PANEL))
            .cursor_pointer()
            .child(components::icon(chevron, 12.0, theme::TERTIARY))
            .child(components::icon("archive", 12.0, theme::TERTIARY))
            .child(
                components::text(
                    theme::size::CHROME_SMALL + bump,
                    theme::TERTIARY,
                    format!("Archived ({})", grouped.archived.len()),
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
            }));
        let mut archived_box = col()
            .gap(px(4.0))
            .pt(px(4.0))
            .border_t_1()
            .border_color(theme::HAIRLINE)
            .child(toggle);
        if archived_expanded {
            for group in grouped.archived {
                archived_box = archived_box.child(render_project_group(
                    group, session, &collapsed, shell_ui, in_drawer, bump, cx,
                ));
            }
        }
        list = list.child(archived_box);
    }
    list.into_any_element()
}

pub(crate) fn render_folded_project_tiles(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    cx.default_global::<FaviconCache>().begin_render_pass();
    let active_mgmt = session.active_management;
    let active_project = session
        .active_mission()
        .map(|m| m.project_id.as_str())
        .filter(|id| !id.is_empty());
    let grouped = grouped_projects(session, false);
    if grouped.active.is_empty() {
        return vec![
            icon_btn(
                "folded-new-project",
                36.0,
                8.0,
                "folder",
                15.0,
                theme::ACCENT,
                "New project",
            )
            .bg(theme::PANEL)
            .border_1()
            .border_color(theme::CARD_EDGE)
            .hover(|s| s.border_color(theme::HOVER_EDGE))
            .on_click(cx.listener(|s, _: &ClickEvent, _, cx| {
                onboarding::open_create_project_flow(s, cx);
            }))
            .into_any_element(),
        ];
    }

    grouped
        .active
        .into_iter()
        .map(|group| {
            let active = active_project == Some(group.id.as_str())
                && active_mgmt.is_none()
                && !session.settings_open;
            let favicon = resolve_project_favicon(&group, session, cx);
            let icon_tile =
                render_project_icon(&group.name, group.settings.as_ref(), favicon, 36.0);
            let first_mission = group.missions.first().map(|(id, _)| id.clone());
            let pid = group.id.clone();
            let mut tile = div()
                .id(SharedString::from(format!("folded-proj-{}", group.id)))
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .size(px(36.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .tooltip(components::text_tooltip(group.name))
                .child(icon_tile);
            if active {
                tile = tile.child(active_accent_bar(-12.0, 8.0, Some(20.0), None));
            }
            tile.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                if let Some(mission_id) = &first_mission {
                    s.select_mission(mission_id.clone(), cx);
                } else {
                    s.open_new_thread_popover_for(Some(pid.clone()), cx);
                }
            }))
            .into_any_element()
        })
        .collect()
}
