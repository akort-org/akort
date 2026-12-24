//! A project's row in the expanded sidebar, and the row that stands for its missing threads.

use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, RenderImage, SharedString, StatefulInteractiveElement, Styled, div, px,
};

use super::section::RailView;
use super::{hrow, icon_btn};
use akort_ui_kit::components;
use akort_ui_kit::project_icon::render_project_icon;
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::project_index::ProjectFace;
use akort_ui_session::session::DesktopSession;

pub(super) fn render_project_header(
    view: &RailView,
    group: &ProjectFace,
    collapsed: bool,
    remote_host: Option<&str>,
    favicon: Option<Arc<RenderImage>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let RailView {
        shell_ui,
        in_drawer,
        bump,
        ..
    } = *view;
    let icon_tile = render_project_icon(&group.name, group.settings.as_ref(), favicon, 20.0);
    let (pid, settings_pid, archive_pid) = (group.id.clone(), group.id.clone(), group.id.clone());
    let next_archived = !group.archived;
    let toggle_ui = shell_ui.cloned();

    let settings_btn = icon_btn(
        format!("rail-project-settings-{}", group.id),
        24.0,
        radius::CHIP,
        "settings",
        12.0,
        theme::TERTIARY,
        "Project settings",
    )
    .hover(|s| s.bg(theme::SURFACE_ACTIVE))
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
        24.0,
        radius::CHIP,
        arch_icon,
        12.0,
        theme::TERTIARY,
        arch_tip,
    )
    .hover(|s| s.bg(theme::SURFACE_ACTIVE))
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
    let host_badge = remote_host.map(|host| {
        div()
            .flex_none()
            .max_w(px(96.0))
            .px(px(6.0))
            .py(px(1.0))
            .rounded_full()
            .bg(theme::RAISED)
            .child(
                components::text(
                    theme::size::MONO_COUNTER + bump,
                    theme::TERTIARY,
                    host.to_owned(),
                )
                .truncate(),
            )
    });
    let hover_group = SharedString::from(format!("rail-project-group-{}", group.id));
    let actions = hrow()
        .absolute()
        .right(px(4.0))
        .top(px(4.0))
        .rounded(px(radius::CHIP))
        .bg(theme::RAISED)
        .invisible()
        .group_hover(hover_group.clone(), |s| s.visible())
        .child(settings_btn)
        .child(archive_btn);
    hrow()
        .id(SharedString::from(format!("rail-project-{}", group.id)))
        .debug_selector({
            let id = group.id.clone();
            move || format!("rail-project-{id}")
        })
        .group(hover_group)
        .relative()
        .flex_none()
        .min_w_0()
        .h(px(32.0))
        .gap(px(8.0))
        .mx(px(8.0))
        .px(px(10.0))
        .rounded(px(radius::BTN))
        .hover(|s| s.bg(theme::RAISED))
        .cursor_pointer()
        .child(components::icon(chevron, 12.0, theme::TERTIARY))
        .child(icon_tile)
        .child(
            components::text(
                theme::size::NODE_TITLE + bump,
                name_color,
                group.name.clone(),
            )
            .flex_1()
            .min_w_0()
            .font_weight(FontWeight::MEDIUM)
            .truncate(),
        )
        .children(host_badge)
        .child(actions)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
            if let Some(ui) = &toggle_ui {
                ui.update(cx, |s, cx| {
                    s.toggle_project(&pid);
                    cx.notify();
                });
            }
        }))
        .into_any_element()
}

pub(super) fn render_empty_project(
    view: &RailView,
    project_id: &str,
    archived: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let RailView {
        in_drawer, bump, ..
    } = *view;
    let empty_pid = project_id.to_owned();
    let empty_label = if archived {
        "Archived · Open settings"
    } else {
        "No threads · New thread"
    };
    div()
        .id(SharedString::from(format!(
            "rail-project-empty-{}",
            empty_pid
        )))
        .debug_selector({
            let id = empty_pid.clone();
            move || format!("rail-project-empty-{id}")
        })
        .flex()
        .items_center()
        .h(px(32.0))
        .mx(px(8.0))
        .pl(px(30.0))
        .pr(px(10.0))
        .rounded(px(radius::BTN))
        .hover(|s| s.bg(theme::RAISED))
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
            if archived {
                s.open_project_settings(empty_pid.clone(), cx);
            } else {
                s.open_new_thread_popover_for(Some(empty_pid.clone()), cx);
            }
        }))
        .into_any_element()
}
