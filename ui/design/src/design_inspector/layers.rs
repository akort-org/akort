//! The artboard switcher and the layer tree; both build only the rows in view.

use gpui::uniform_list;

use super::loader::LoadedDesign;
use super::scene::{Artboard, LayerRow};
use super::selection::{
    LayerClick, NOTHING_VISIBLE, click_layer, select_artboard, toggle_layer_collapse,
};
use super::viewer::Viewed;
use super::*;

pub(super) const ROW_H: f32 = 28.0;
pub(super) const LIST_MAX_H: f32 = 252.0;

/// The look that rows of both lists share.
fn list_row(id: String, selected: bool, hovered: bool) -> gpui::Stateful<gpui::Div> {
    row(4.0)
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id)
        .w_full()
        .h(px(ROW_H))
        .px(px(6.0))
        .rounded(px(radius::CHIP))
        .bg(if selected {
            theme::TINT
        } else if hovered {
            theme::RAISED
        } else {
            theme::PANEL
        })
        .hover(|style| style.bg(if selected { theme::TINT } else { theme::RAISED }))
        .cursor_pointer()
}

fn list_label(icon: &'static str, label: &str, selected: bool, bump: f32) -> gpui::Div {
    let (tint, ink) = if selected {
        (theme::ACCENT, theme::INK)
    } else {
        (theme::MUTED, theme::BODY)
    };
    row(4.0)
        .flex_1()
        .child(components::icon(icon, 11.0, tint))
        .child(
            components::text(theme::size::CHROME_SMALL + bump, ink, label.to_owned())
                .flex_1()
                .min_w_0()
                .truncate(),
        )
}

/// `None` when there is nothing to switch between.
pub(super) fn render_artboard_card(
    viewed: Viewed<'_>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let design = Arc::clone(viewed.design);
    let count = design.scene.artboards.len();
    if count < 2 {
        return None;
    }
    let (current, weak) = (viewed.artboard.id.clone(), cx.weak_entity());
    let rows = uniform_list("design-artboards", count, move |range, _, _| {
        design.scene.artboards[range]
            .iter()
            .map(|board| artboard_row(board, board.id == current, &weak, bump))
            .collect::<Vec<_>>()
    });
    let height = (count as f32 * ROW_H).min(LIST_MAX_H);
    let badge = components::count_pill(count, components::Tone::Neutral).into_any_element();
    Some(
        section_card_with("Artboards", Some(badge), bump)
            .child(rows.h(px(height)).w_full())
            .into_any_element(),
    )
}

fn artboard_row(
    board: &Artboard,
    selected: bool,
    weak: &gpui::WeakEntity<DesktopSession>,
    bump: f32,
) -> AnyElement {
    let size = board.layers.first().and_then(|layer| layer.bounds);
    let size = size.map(|place| sections::format_size(place.width, place.height));
    let (weak, id) = (weak.clone(), board.id.clone());
    list_row(format!("design-artboard-{id}"), selected, false)
        .child(list_label("drafting-compass", &board.name, selected, bump))
        .children(size.map(|size| {
            components::mono(theme::size::MONO_COUNTER + bump, theme::TERTIARY, size).flex_none()
        }))
        .on_click(move |_: &ClickEvent, _, cx: &mut App| {
            weak.update(cx, |_, cx| select_artboard(&id, cx)).ok();
        })
        .into_any_element()
}

fn render_toggle(
    layer: &LayerRow,
    collapsed: bool,
    weak: &gpui::WeakEntity<DesktopSession>,
) -> AnyElement {
    let (weak, id) = (weak.clone(), layer.id.clone());
    let icon = if collapsed {
        "chevron-right"
    } else {
        "chevron-down"
    };
    let selector = format!("design-toggle-{id}");
    div()
        .id(SharedString::from(selector.clone()))
        .debug_selector(move || selector)
        .flex()
        .items_center()
        .justify_center()
        .size(px(16.0))
        .cursor_pointer()
        .hover(|style| style.bg(theme::RAISED))
        .child(components::icon(icon, 11.0, theme::MUTED))
        .on_click(move |_: &ClickEvent, _, cx: &mut App| {
            cx.stop_propagation();
            weak.update(cx, |_, cx| toggle_layer_collapse(&id, cx)).ok();
        })
        .into_any_element()
}

/// What every row of one layer list needs.
struct LayerList {
    design: Arc<LoadedDesign>,
    artboard: String,
    artifact: Option<ArtifactCacheKey>,
    /// Indices of the rows that no collapsed ancestor hides.
    open: Vec<usize>,
    selected: Option<String>,
    hovered: Option<String>,
    collapsed: std::collections::BTreeSet<String>,
    pin_mode: bool,
    weak: gpui::WeakEntity<DesktopSession>,
    bump: f32,
}

impl LayerList {
    fn render_row(&self, board: &Artboard, index: usize) -> Option<AnyElement> {
        let layer = board.layers.get(index)?;
        let selected = self.selected.as_ref() == Some(&layer.id);
        let hovered = self.hovered.as_ref() == Some(&layer.id);
        let toggle = if board.has_children(index) {
            render_toggle(layer, self.collapsed.contains(&layer.id), &self.weak)
        } else {
            div().size(px(16.0)).into_any_element()
        };
        let (weak_hover, hover_id) = (self.weak.clone(), layer.id.clone());
        let (weak, design) = (self.weak.clone(), Arc::clone(&self.design));
        let (board_id, artifact) = (self.artboard.clone(), self.artifact.clone());
        let layer_id = layer.id.clone();
        let takes_no_note = self.pin_mode && layer.visible_middle().is_none();
        let row = list_row(format!("design-layer-{}", layer.id), selected, hovered)
            .pl(px(8.0 + layer.depth as f32 * 12.0))
            .child(div().flex_none().child(toggle))
            .child(list_label(
                layer.kind.icon(),
                &layer.name,
                selected,
                self.bump,
            ))
            .when(takes_no_note, |row| {
                row.cursor_not_allowed()
                    .tooltip(components::text_tooltip(NOTHING_VISIBLE))
            })
            .on_hover(move |is_over: &bool, _, cx: &mut App| {
                let update = weak_hover.update(cx, |_, cx| {
                    let ui = cx.default_global::<DesignInspectorUiState>();
                    if *is_over {
                        ui.hovered_layer_id = Some(hover_id.clone());
                    } else if ui.hovered_layer_id.as_ref() == Some(&hover_id) {
                        ui.hovered_layer_id = None;
                    }
                    cx.notify();
                });
                update.ok();
            })
            .on_click(move |_: &ClickEvent, _, cx: &mut App| {
                let Some(board) = design.scene.artboard(&board_id) else {
                    return;
                };
                let Some(layer) = board.layer(&layer_id) else {
                    return;
                };
                let click = LayerClick {
                    artboard: &board.id,
                    layer,
                    at: None,
                };
                let update = weak.update(cx, |_, cx| {
                    click_layer(&design, click, artifact.as_ref(), cx);
                });
                update.ok();
            });
        Some(row.into_any_element())
    }
}

pub(super) fn render_layer_card(
    viewed: Viewed<'_>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let board = viewed.artboard;
    let ui = cx.default_global::<DesignInspectorUiState>();
    let list = LayerList {
        design: Arc::clone(viewed.design),
        artboard: board.id.clone(),
        artifact: viewed.artifact.cloned(),
        open: board.uncollapsed(&ui.collapsed_layers),
        selected: ui.selected_layer_id.clone(),
        hovered: ui.hovered_layer_id.clone(),
        collapsed: ui.collapsed_layers.clone(),
        pin_mode: viewed.artifact.is_some() && ui.pin_mode,
        weak: cx.weak_entity(),
        bump,
    };
    let count = list.open.len();
    let height = (count as f32 * ROW_H).min(LIST_MAX_H);
    let list_id = SharedString::from(format!("design-layers-{}", board.id));
    let rows = uniform_list(list_id, count, move |range, _, _| {
        let Some(board) = list.design.scene.artboard(&list.artboard) else {
            return Vec::new();
        };
        list.open[range]
            .iter()
            .filter_map(|index| list.render_row(board, *index))
            .collect::<Vec<_>>()
    });
    let hidden = board.hidden;
    section_card("Layers", bump)
        .child(rows.h(px(height)).w_full())
        .when(hidden > 0, |card| {
            let message = if hidden == 1 {
                "1 hidden layer is not listed.".to_owned()
            } else {
                format!("{hidden} hidden layers are not listed.")
            };
            card.child(quiet(message, bump))
        })
        .into_any_element()
}
