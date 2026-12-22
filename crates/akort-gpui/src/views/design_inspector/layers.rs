//! The layer tree card: a virtualized list bounded by the document cap.

use super::*;

const LAYER_ROW_H: f32 = 28.0;
const LAYER_LIST_MAX_H: f32 = 252.0;

fn sync_layer_list_state(ui: &mut DesignInspectorUiState, key: String, count: usize) -> ListState {
    if ui.layer_list_state.is_none() {
        ui.layer_list_state = Some(ListState::new(
            count,
            ListAlignment::Top,
            px(LAYER_ROW_H * 8.0),
        ));
        ui.layer_list_key = key;
        ui.layer_list_count = count;
        return ui.layer_list_state.clone().expect("layer list state");
    }
    let state = ui.layer_list_state.clone().expect("layer list state");
    if ui.layer_list_key != key {
        state.reset(count);
        ui.layer_list_key = key;
        ui.layer_list_count = count;
    } else if ui.layer_list_count != count {
        let top = state.logical_scroll_top();
        state.splice(0..ui.layer_list_count, count);
        if count > 0 {
            state.scroll_to(ListOffset {
                item_ix: top.item_ix.min(count - 1),
                offset_in_item: top.offset_in_item,
            });
        }
        ui.layer_list_count = count;
    }
    state
}

fn select_layer_row(
    weak: &gpui::WeakEntity<DesktopSession>,
    row: &FlatLayerRow,
    artifact: Option<&ArtifactCacheKey>,
    cx: &mut App,
) {
    let _ = weak.update(cx, |_, cx| {
        let ui = cx.default_global::<DesignInspectorUiState>();
        state::select_layer(ui, row, Some(row.id.clone()), artifact);
        cx.notify();
    });
}

pub(super) fn layer_kind_icon(kind: LayerKind) -> &'static str {
    match kind {
        LayerKind::Artboard => "drafting-compass",
        LayerKind::Frame => "box",
        LayerKind::Rect => "square",
        LayerKind::Text => "file-text",
        LayerKind::Image => "film",
    }
}

fn render_layer_row(
    row: &FlatLayerRow,
    selected: bool,
    hovered: bool,
    artifact: Option<&ArtifactCacheKey>,
    weak: &gpui::WeakEntity<DesktopSession>,
    bump: f32,
) -> AnyElement {
    let indent = 8.0 + row.depth as f32 * 12.0;
    let row_id = row.id.clone();
    let row_id_for_toggle = row.id.clone();
    let row_id_for_hover = row.id.clone();
    let has_children = row.has_children;
    let collapsed = row.collapsed;
    let kind = row.kind;
    let label = row.label.clone();

    let toggle: AnyElement = if has_children {
        let weak_toggle = weak.clone();
        let toggle_id = row_id_for_toggle.clone();
        let toggle_click = move |_: &ClickEvent, _: &mut gpui::Window, cx: &mut gpui::App| {
            let _ = weak_toggle.update(cx, |_, cx| {
                state::toggle_layer_collapse_raw(&toggle_id, cx);
                cx.notify();
            });
        };
        div()
            .id(SharedString::from(format!(
                "design-toggle-{row_id_for_toggle}"
            )))
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .cursor_pointer()
            .hover(|s| s.bg(theme::RAISED))
            .child(components::icon(
                if collapsed {
                    "chevron-right"
                } else {
                    "chevron-down"
                },
                11.0,
                theme::MUTED,
            ))
            .on_click(toggle_click)
            .into_any_element()
    } else {
        div()
            .flex()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .into_any_element()
    };

    let weak_row = weak.clone();
    let weak_hover = weak.clone();
    let (clicked, artifact) = (row.clone(), artifact.cloned());
    let row = div()
        .id(SharedString::from(format!("design-layer-{row_id}")))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .h(px(LAYER_ROW_H))
        .pl(px(indent))
        .pr(px(6.0))
        .rounded(px(radius::CHIP))
        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
        .text_color(if selected { theme::INK } else { theme::BODY })
        .bg(if selected {
            theme::TINT
        } else if hovered {
            theme::RAISED
        } else {
            theme::PANEL
        })
        .cursor_pointer()
        .child(toggle)
        .child(components::icon(
            layer_kind_icon(kind),
            11.0,
            if selected {
                theme::ACCENT
            } else {
                theme::MUTED
            },
        ))
        .child(
            components::text(
                theme::size::CHROME_SMALL + bump,
                if selected { theme::INK } else { theme::BODY },
                label,
            )
            .flex_1()
            .min_w_0()
            .truncate(),
        )
        .on_hover(move |hovered: &bool, _, cx: &mut App| {
            let _ = weak_hover.update(cx, |_, cx| {
                let ui = cx.default_global::<DesignInspectorUiState>();
                if *hovered {
                    ui.hovered_layer_id = Some(row_id_for_hover.clone());
                } else if ui.hovered_layer_id.as_deref() == Some(row_id_for_hover.as_str()) {
                    ui.hovered_layer_id = None;
                }
                cx.notify();
            });
        })
        .on_click(move |_: &ClickEvent, _, cx: &mut App| {
            select_layer_row(&weak_row, &clicked, artifact.as_ref(), cx);
        });
    row.into_any_element()
}

pub(super) fn render_layer_card(
    session: &DesktopSession,
    doc: &DesignDocument,
    artboard_id: &str,
    flat: &Arc<FlatLayerList>,
    artifact: Option<&ArtifactCacheKey>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let count = flat.rows.len();
    let ui = cx.default_global::<DesignInspectorUiState>();
    let (selected_id, hovered_id) = (ui.selected_layer_id.clone(), ui.hovered_layer_id.clone());
    let list_key = format!("{}::{artboard_id}", session.active_mission_id);
    let list_state = sync_layer_list_state(ui, list_key, count);
    let card = section_card("Layers", bump);
    if count == 0 {
        return card
            .child(quiet("This artboard has no layers.", bump))
            .into_any_element();
    }
    let hidden = flat.truncated + doc.truncated_layers;
    let (rows, weak, artifact) = (Arc::clone(flat), cx.weak_entity(), artifact.cloned());
    let height = (count as f32 * LAYER_ROW_H).min(LAYER_LIST_MAX_H);
    card.child(
        div().h(px(height)).w_full().child(
            list(list_state, move |ix, _window, _cx| {
                let Some(row) = rows.rows.get(ix) else {
                    return div().into_any_element();
                };
                let selected = selected_id.as_deref() == Some(row.id.as_str());
                let hovered = hovered_id.as_deref() == Some(row.id.as_str());
                render_layer_row(row, selected, hovered, artifact.as_ref(), &weak, bump)
            })
            .size_full(),
        ),
    )
    .when(hidden > 0, |card| {
        card.child(components::text(
            theme::size::CHROME_SMALL + bump,
            AgentState::NeedsYou.color(),
            format!("{hidden} more layers are not shown; the limit is {MAX_INSPECTOR_LAYERS}."),
        ))
    })
    .into_any_element()
}
