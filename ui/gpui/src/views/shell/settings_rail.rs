//! The sidebar while Settings is open: the way back, search, pages and projects.

use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, Div, InteractiveElement, IntoElement, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, px, uniform_list,
};

use crate::views::sidebar::rail_favicon;
use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::project_icon::render_project_icon;
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::favicon_cache::{FaviconCache, FaviconSurface};
use akort_ui_session::project_index::ProjectFace;
use akort_ui_session::session::{DesktopSession, SettingsPage};
use akort_ui_settings::settings::page::{ADVANCED, EVERYDAY, page_name_fixed};
use akort_ui_settings::settings::search_field::{focus_search, render_search, unfold};

use super::folded_rail::{folded_footer, folded_frame, folded_nav_button, folded_needs};
use super::models::rail::RailModel;
use super::models::settings_rail::SettingsRailModel;
use super::rail::{bottom_bar, brand_row, needs_row, rail_frame, rail_nav_row, rail_row};

pub(super) fn render_settings_rail(
    model: &RailModel,
    settings: &SettingsRailModel,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if model.folded {
        return render_folded(model, settings, cx);
    }
    let bump = layout.type_bump;
    let mut rail = rail_frame()
        .debug_selector(|| "settings-rail".to_owned())
        .child(brand_row(model, bump, cx))
        .child(render_return(settings, bump, cx))
        .child(render_search(&settings.query, cx).mx(px(8.0)).mb(px(12.0)));
    for (page, icon) in EVERYDAY {
        rail = rail.child(page_row(settings, page, icon, bump, cx));
    }
    rail = rail.child(group_label("ADVANCED"));
    for (page, icon) in ADVANCED {
        rail = rail.child(page_row(settings, page, icon, bump, cx));
    }
    if !settings.projects.is_empty() {
        rail = rail.child(group_label("PROJECTS"));
    }
    rail.child(render_projects(settings, false, bump, cx))
        .child(needs_row(model, bump, cx).mb(px(6.0)))
        .child(bottom_bar(model, cx))
        .into_any_element()
}

fn group_label(label: &'static str) -> Div {
    components::section_label(label)
        .flex_none()
        .px(px(18.0))
        .pt(px(14.0))
        .pb(px(6.0))
}

fn render_return(
    settings: &SettingsRailModel,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    div()
        .id("settings-return")
        .debug_selector(|| "settings-return".to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(10.0))
        .h(px(36.0))
        .mx(px(8.0))
        .mb(px(8.0))
        .px(px(9.0))
        .rounded(px(radius::BTN))
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .hover(|s| s.border_color(theme::HOVER_EDGE))
        .cursor_pointer()
        .child(components::icon("arrow-left", 14.0, theme::INK))
        .child(
            components::title(theme::size::NODE_TITLE + bump, settings.return_to.clone())
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .children(
            settings
                .query
                .is_empty()
                .then(|| components::keycap("Esc").flex_none()),
        )
        .tooltip(components::tooltip_with_shortcut(
            format!("Back to {}", settings.return_to),
            "Esc",
        ))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.close_settings(cx)))
}

fn page_id(page: &SettingsPage) -> SharedString {
    match page {
        SettingsPage::Project(id) => format!("settings-nav-project-{id}").into(),
        page => format!(
            "settings-nav-{}",
            page_name_fixed(page).unwrap_or_default().to_lowercase()
        )
        .into(),
    }
}

fn unsaved_mark(bump: f32) -> Div {
    components::text(
        theme::size::CHROME_SMALL + bump,
        theme::NEEDS_YOU_DOT,
        "Unsaved",
    )
    .debug_selector(|| "settings-nav-unsaved".to_owned())
    .flex_none()
}

fn open_page(
    row: Stateful<Div>,
    page: SettingsPage,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    row.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| s.open_settings(page.clone(), cx)))
}

fn page_row(
    settings: &SettingsRailModel,
    page: SettingsPage,
    icon: &'static str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let active = settings.active.as_ref() == Some(&page);
    let unsaved = settings.unsaved.contains(&page);
    let row = rail_nav_row(
        page_id(&page),
        icon,
        page_name_fixed(&page).unwrap_or_default(),
        active,
        bump,
    )
    .children(unsaved.then(|| unsaved_mark(bump)));
    open_page(row, page, cx)
}

/// Only the projects in the viewport are built, so a long list stays cheap.
fn render_projects(
    settings: &SettingsRailModel,
    folded: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    cx.default_global::<FaviconCache>()
        .begin_render_pass(FaviconSurface::Rail);
    let (settings, entity) = (settings.clone(), cx.entity());
    let rows = uniform_list(
        "settings-projects",
        settings.projects.len(),
        move |range, _, cx| {
            entity.update(cx, |session, cx| {
                settings.projects[range]
                    .iter()
                    .map(|project| {
                        if folded {
                            folded_project(session, &settings, project, cx)
                        } else {
                            project_row(session, &settings, project, bump, cx)
                        }
                    })
                    .collect::<Vec<_>>()
            })
        },
    );
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .child(rows.flex_1())
}

fn project_row(
    session: &DesktopSession,
    settings: &SettingsRailModel,
    project: &Arc<ProjectFace>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let page = SettingsPage::Project(project.id.clone());
    let active = settings.active.as_ref() == Some(&page);
    let unsaved = settings.unsaved.contains(&page);
    let favicon = rail_favicon(project, session, cx);
    let icon = render_project_icon(&project.name, project.settings.as_ref(), favicon, 20.0);
    let row = rail_row(
        page_id(&page),
        icon.into_any_element(),
        project.name.clone(),
        active,
        bump,
    )
    .children(unsaved.then(|| unsaved_mark(bump)));
    div()
        .flex()
        .flex_col()
        .w_full()
        .child(open_page(row, page, cx))
        .into_any_element()
}

fn render_folded(
    model: &RailModel,
    settings: &SettingsRailModel,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let back = folded_nav_button("settings-return", "arrow-left", false)
        .bg(theme::RAISED)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .tooltip(components::tooltip_with_shortcut(
            format!("Back to {}", settings.return_to),
            "Esc",
        ))
        .on_click(cx.listener(|s, _: &ClickEvent, _, cx| s.close_settings(cx)));
    let searching = !settings.query.is_empty();
    let search = folded_nav_button("settings-search", "search", searching)
        .tooltip(components::tooltip_with_shortcut("Search settings", "/"))
        .on_click(cx.listener(|s, _: &ClickEvent, window, cx| {
            unfold(s, cx);
            focus_search(window, cx);
        }));
    let mut rail = folded_frame(cx)
        .debug_selector(|| "settings-rail".to_owned())
        .child(back)
        .child(search);
    for (page, icon) in EVERYDAY.into_iter().chain(ADVANCED) {
        let name = page_name_fixed(&page).unwrap_or_default();
        let active = settings.active.as_ref() == Some(&page);
        let button = folded_nav_button(page_id(&page), icon, active)
            .tooltip(components::text_tooltip(name))
            .relative()
            .children(settings.unsaved.contains(&page).then(unsaved_dot));
        rail = rail.child(open_page(button, page, cx));
    }
    rail.child(components::hairline_h().w(px(32.0)))
        .child(render_projects(settings, true, 0.0, cx))
        .child(folded_needs(model, cx))
        .child(folded_footer(model, cx))
        .into_any_element()
}

fn unsaved_dot() -> Div {
    div()
        .absolute()
        .top(px(2.0))
        .right(px(2.0))
        .size(px(6.0))
        .rounded_full()
        .bg(Tone::Warn.fg())
}

fn folded_project(
    session: &DesktopSession,
    settings: &SettingsRailModel,
    project: &Arc<ProjectFace>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let page = SettingsPage::Project(project.id.clone());
    let active = settings.active.as_ref() == Some(&page);
    let favicon = rail_favicon(project, session, cx);
    let id = page_id(&page);
    let tile = div()
        .id(gpui::ElementId::from(id.clone()))
        .debug_selector(move || id.to_string())
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .size(px(34.0))
        .rounded(px(radius::BTN))
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED))
        .child(render_project_icon(
            &project.name,
            project.settings.as_ref(),
            favicon,
            24.0,
        ))
        .children(settings.unsaved.contains(&page).then(unsaved_dot))
        .tooltip(components::text_tooltip(project.name.clone()));
    let tile = if active {
        tile.bg(theme::SURFACE_ACTIVE)
    } else {
        tile
    };
    div()
        .flex()
        .w_full()
        .justify_center()
        .pb(px(4.0))
        .child(open_page(tile, page, cx))
        .into_any_element()
}
