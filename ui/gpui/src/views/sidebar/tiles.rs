//! Draws the projects of the folded sidebar.

use std::sync::Arc;

use gpui::{
    AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ListState, ParentElement,
    RenderImage, SharedString, StatefulInteractiveElement, Styled, div, list, px,
};

use super::rows::{ProjectTile, RailContent};
use super::{ProjectsModel, icon_btn, rail_favicon};
use akort_ui_kit::components;
use akort_ui_kit::project_icon::render_project_icon;
use akort_ui_kit::theme::{self, radius};
use akort_ui_session::favicon_cache::{FaviconCache, FaviconSurface};
use akort_ui_session::projects_cache;
use akort_ui_session::session::DesktopSession;

const TILE_GAP: f32 = 4.0;

/// One tile per project. Only the ones in and near the viewport are built.
pub(crate) fn render_folded_project_tiles(
    model: &ProjectsModel,
    list_state: ListState,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    cx.default_global::<FaviconCache>()
        .begin_render_pass(FaviconSurface::Rail);
    let (model, entity) = (model.clone(), cx.entity());
    let tiles = list(list_state, move |ix, _, cx| {
        let RailContent::Tiles(tiles) = &*model.content.0 else {
            return div().into_any_element();
        };
        let element = entity.update(cx, |session, cx| match tiles.get(ix) {
            Some(tile) => {
                let active = model.active_project.as_deref() == Some(tile.project.id.as_str());
                let favicon = rail_favicon(&tile.project, session, cx);
                render_tile(tile, active, favicon, cx)
            }
            None => render_new_project_tile(cx),
        });
        div()
            .flex()
            .w_full()
            .justify_center()
            .pt(px(if ix == 0 { 0.0 } else { TILE_GAP }))
            .child(element)
            .into_any_element()
    });
    div()
        .id("folded-projects-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .child(tiles.size_full())
        .into_any_element()
}

fn render_new_project_tile(cx: &mut Context<DesktopSession>) -> AnyElement {
    icon_btn(
        "folded-new-project",
        36.0,
        radius::BTN,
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
        projects_cache::open_create_project_flow(s, cx);
    }))
    .into_any_element()
}

fn render_tile(
    tile: &ProjectTile,
    active: bool,
    favicon: Option<Arc<RenderImage>>,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    #[cfg(test)]
    akort_ui_kit::scale_counters::built(akort_ui_kit::scale_counters::Surface::Sidebar);
    let (group, first_mission) = (&tile.project, tile.first_thread.clone());
    let icon_tile = render_project_icon(&group.name, group.settings.as_ref(), favicon, 24.0);
    let pid = group.id.clone();
    let mut tile = div()
        .id(SharedString::from(format!("folded-proj-{}", group.id)))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(px(36.0))
        .rounded(px(radius::BTN))
        .cursor_pointer()
        .tooltip(components::text_tooltip(group.name.clone()))
        .child(icon_tile);
    tile = if active {
        tile.bg(theme::SURFACE_ACTIVE)
    } else {
        tile.hover(|s| s.bg(theme::RAISED))
    };
    tile.on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        if let Some(mission_id) = &first_mission {
            s.select_mission(mission_id.clone(), cx);
        } else {
            s.open_new_thread_popover_for(Some(pid.clone()), cx);
        }
    }))
    .into_any_element()
}
