//! The artboard and layer the owner selected, and where a click places a note.

use std::sync::Arc;

use gpui::Context;

use super::loader::LoadedDesign;
use super::picture_canvas::PictureCanvasState;
use super::review::is_loaded;
use super::scene::{Artboard, LayerKind, LayerRow, PageRect};
use super::state::{ArtifactCacheKey, DesignInspectorUiState, PendingPin};
use akort_ui_session::session::DesktopSession;

/// The shown artboard: the selected one, falling back to the design's first.
pub(super) fn active_artboard<'a>(
    design: &'a LoadedDesign,
    selected: Option<&str>,
) -> Option<&'a Artboard> {
    selected
        .and_then(|id| design.scene.artboard(id))
        .or_else(|| design.scene.artboards.first())
}

/// A note at `at`, or in the middle of the layer; `None` for a layer without a place.
fn pin_on(
    artboard: &str,
    layer: &LayerRow,
    at: Option<[f64; 2]>,
    artifact: &ArtifactCacheKey,
) -> Option<PendingPin> {
    let middle = |place: PageRect| [place.x + place.width / 2.0, place.y + place.height / 2.0];
    let [x, y] = at.or_else(|| layer.bounds.map(middle))?;
    let is_layer = layer.kind != LayerKind::Artboard;
    Some(PendingPin {
        artifact: artifact.clone(),
        artboard_id: artboard.to_owned(),
        layer_id: is_layer.then(|| layer.id.clone()),
        layer_kind: is_layer.then_some(layer.kind),
        x,
        y,
        layer_bounds: layer.bounds,
    })
}

/// What the owner clicked: a layer in the list, or a page point in the picture.
#[derive(Clone, Copy)]
pub(super) struct LayerClick<'a> {
    pub artboard: &'a str,
    pub layer: &'a LayerRow,
    pub at: Option<[f64; 2]>,
}

/// Selects a layer of the design in `artifact`, or of a standalone preview when `None`; a pin needs a design under review.
pub(super) fn select_layer(
    ui: &mut DesignInspectorUiState,
    click: LayerClick<'_>,
    artifact: Option<&ArtifactCacheKey>,
    takes_notes: bool,
) {
    if artifact.is_some_and(|key| !is_loaded(ui, key)) {
        return;
    }
    let LayerClick {
        artboard,
        layer,
        at,
    } = click;
    let is_beside_layers = at.is_some() && layer.kind == LayerKind::Artboard;
    ui.selected_layer_id = (!is_beside_layers).then(|| layer.id.clone());
    ui.last_status = None;
    let Some(key) = artifact.filter(|_| ui.pin_mode) else {
        return;
    };
    let placed = takes_notes.then(|| pin_on(artboard, layer, at, key));
    match placed {
        Some(Some(pin)) => ui.pending_pin = Some(pin),
        Some(None) => ui.last_status = Some("This layer has no place to put a note on".to_owned()),
        None => ui.last_status = Some("This picture cannot take notes".to_owned()),
    }
}

/// Handles a click on a layer of `design`; notes need its picture and the place of that on the page.
pub(super) fn click_layer(
    design: &Arc<LoadedDesign>,
    click: LayerClick<'_>,
    artifact: Option<&ArtifactCacheKey>,
    cx: &mut Context<DesktopSession>,
) {
    let takes_notes = cx
        .try_global::<PictureCanvasState>()
        .is_some_and(|canvas| canvas.is_showing(design) && canvas.has_origin());
    let ui = cx.default_global::<DesignInspectorUiState>();
    select_layer(ui, click, artifact, takes_notes);
    cx.notify();
}

pub fn select_artboard(artboard_id: &str, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.selected_artboard_id = Some(artboard_id.to_owned());
    ui.selected_layer_id = None;
    ui.hovered_layer_id = None;
    ui.last_status = None;
    cx.notify();
}

pub fn toggle_layer_collapse(layer_id: &str, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    if !ui.collapsed_layers.remove(layer_id) {
        ui.collapsed_layers.insert(layer_id.to_owned());
    }
    cx.notify();
}
