//! Design inspector: a design's review state, its canvas, and what is on it.

use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, ClipboardItem, Context, FontWeight, InteractiveElement,
    IntoElement, ListAlignment, ListOffset, ListState, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, list, prelude::FluentBuilder as _, px,
};

use crate::v1;
use akort_ui_kit::components;
use akort_ui_kit::layout::LayoutRects;
use akort_ui_kit::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use akort_ui_kit::theme::{self, AgentState, radius};
use akort_ui_session::session::DesktopSession;

pub mod akdesign;
pub mod canvas;
pub mod decision;
mod gate;
mod layers;
pub mod loader;
pub mod model;
#[doc(hidden)]
pub mod open;
pub mod picture_canvas;
mod pin;
mod receipt;
pub mod redline;
pub mod review;
pub mod scene;
mod sections;
pub mod state;
pub mod steer;
pub mod tokens;

pub use akdesign::{
    AkDesignPreviewState, AkDesignSource, close_akdesign_source, open_akdesign_source,
    refresh_akdesign_source,
};

pub use decision::{
    GateDecision, PendingDecision, trigger_approve, trigger_revise, trigger_revoke_waiver,
    trigger_waive,
};
pub use model::{
    Bounds, DesignDocument, ExternalFigMeta, FigRef, FlatLayerList, FlatLayerRow, LaidOutLayer,
    LayerKind, MAX_INSPECTOR_ARTBOARDS, MAX_INSPECTOR_ARTIFACT_BYTES, MAX_INSPECTOR_DEPTH,
    MAX_INSPECTOR_LAYERS, SCHEMA_VERSION, Stack, Tokens,
};
pub use pin::trigger_pin_note;
pub use review::{
    DisplayedDesign, confirm_feedback, feedback_block, pin_block, review_block,
    review_newer_design, sync_displayed_design,
};
pub use state::{
    ArtifactCacheKey, ArtifactFetchState, DesignInspectorUiState, GateFeedbackMode, PendingPin,
    active_design_artifact, cached_canvas_layers, cached_tree_layers, canonical_expected_sha256,
    ensure_artifact_loaded, reset_ui_state, resolve_inspector_node_id, retry_artifact_fetch,
    select_node, sync_selected_node, toggle_layer_collapse,
};

const PIN_INPUT_KEY: &str = "design-inspector-pin-note";
const GATE_INPUT_KEY: &str = "design-inspector-gate-reason";
const RIGHT_PANE_W: f32 = 296.0;
const RIGHT_PANE_MIN_W: f32 = 236.0;
const CENTER_MIN_W: f32 = 300.0;

/// Fills `layout.panel` (36px toolbar + Design Inspector body).
pub fn render_design_inspector(
    session: &DesktopSession,
    layout: &LayoutRects,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let bump = layout.type_bump;
    div()
        .flex()
        .flex_col()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .flex_none()
                .h(px(akort_ui_kit::layout::PANEL_TOOLBAR_H))
                .px(px(14.0))
                .gap(px(8.0))
                .border_b_1()
                .border_color(theme::HAIRLINE)
                .child(components::icon("drafting-compass", 14.0, theme::MUTED))
                .child(
                    components::text(theme::size::CHROME + bump, theme::INK, "Design Inspector")
                        .font_weight(FontWeight::MEDIUM),
                ),
        )
        .child(render_design_inspector_body(session, bump, cx))
        .into_any_element()
}

fn ensure_design_input(
    key: &str,
    placeholder: &str,
    is_pin: bool,
    cx: &mut Context<DesktopSession>,
) -> gpui::Entity<TextInput> {
    let input = text_input::input_for(key, TextInputConfig::single_line(placeholder), cx);
    let already = cx.try_global::<DesignInspectorUiState>().is_some_and(|ui| {
        if is_pin {
            ui.pin_input_sub.is_some()
        } else {
            ui.gate_input_sub.is_some()
        }
    });
    if !already {
        let sub = cx.subscribe(&input, |_, _, event, cx| {
            if matches!(event, TextInputEvent::Change(_) | TextInputEvent::Submit) {
                cx.notify();
            }
        });
        let ui = cx.default_global::<DesignInspectorUiState>();
        if is_pin {
            ui.pin_input_sub = Some(sub);
        } else {
            ui.gate_input_sub = Some(sub);
        }
    }
    input
}

fn row(gap: f32) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .min_w_0()
        .gap(px(gap))
}

fn col(gap: f32) -> gpui::Div {
    div().flex().flex_col().min_w_0().gap(px(gap))
}

fn quiet(message: impl Into<SharedString>, bump: f32) -> gpui::Div {
    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, message)
}

fn section_card(label: &'static str, bump: f32) -> gpui::Div {
    section_card_with(label, None, bump)
}

/// A right-column section: a card with its name and an optional trailing action.
fn section_card_with(label: &'static str, action: Option<AnyElement>, bump: f32) -> gpui::Div {
    components::card()
        .flex_none()
        .gap(px(8.0))
        .p(px(14.0))
        .child(
            row(8.0)
                .justify_between()
                .min_h(px(24.0))
                .child(components::title(theme::size::NODE_TITLE + bump, label))
                .children(action),
        )
}

fn format_number(v: f64) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    format!("{v}")
}

/// The result of the last action in the inspector.
fn render_status_line(bump: f32, cx: &mut Context<DesktopSession>) -> Option<gpui::Div> {
    let status = cx
        .default_global::<DesignInspectorUiState>()
        .last_status
        .clone()?;
    Some(
        row(6.0)
            .child(components::icon("info", 12.0, theme::MUTED))
            .child(quiet(status, bump).truncate()),
    )
}

/// The slim bar above the canvas; `modes` is empty for previews without notes.
fn render_canvas_bar(
    modes: Option<gpui::Div>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    row(12.0)
        .flex_none()
        .h(px(44.0))
        .px(px(12.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .children(modes)
        .child(div().flex_1())
        .child(canvas::render_zoom_control(bump, cx))
}

fn render_center_pane(
    session: &DesktopSession,
    artifact: Option<&v1::DesignArtifact>,
    artboard_id: Option<&str>,
    fetch_state: &ArtifactFetchState,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let empty = |icon, title: &'static str, body: String| {
        components::empty_state(icon, title, body).into_any_element()
    };
    let Some(artifact) = artifact else {
        return empty(
            "drafting-compass",
            "No design attached",
            "The agent has not attached a design to this step yet.".to_owned(),
        );
    };
    if !is_native(artifact) {
        return col(0.0)
            .size_full()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(420.0))
                    .child(sections::render_external_fig_card(
                        Some(artifact),
                        None,
                        bump,
                    )),
            )
            .into_any_element();
    }
    let (key, doc) = match fetch_state {
        ArtifactFetchState::Loaded { key, doc } => (key, doc),
        ArtifactFetchState::Error { message, .. } => {
            return empty(
                "circle-x",
                "This design could not be opened",
                message.clone(),
            );
        }
        ArtifactFetchState::Loading { .. } | ArtifactFetchState::Idle => {
            return empty(
                "drafting-compass",
                "Opening the design",
                format!("Fetching version {}.", artifact.revision),
            );
        }
    };
    let modes = pin::render_mode_switch(cx);
    col(0.0)
        .size_full()
        .child(render_canvas_bar(Some(modes), bump, cx))
        .child(canvas::render_canvas(doc, key, artboard_id, bump, cx))
        .children(pin::render_pin_composer(session, bump, cx))
        .into_any_element()
}

fn is_native(artifact: &v1::DesignArtifact) -> bool {
    !model::is_external_fig_artifact(artifact) && model::is_native_design_artifact(artifact)
}

/// The selected artboard, falling back to the document's first.
fn active_artboard_id(doc: &DesignDocument, selected: Option<&str>) -> Option<String> {
    selected
        .filter(|id| doc.artboards.iter().any(|board| board.id == *id))
        .or_else(|| doc.artboards.first().map(|board| board.id.as_str()))
        .map(str::to_owned)
}

/// Renders the inspector body mounted by Details; returns the full gate header and panes.
pub fn render_design_inspector_body(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    if cx
        .try_global::<DesignInspectorUiState>()
        .and_then(DesignInspectorUiState::akdesign_source)
        .is_some()
    {
        return akdesign::render_akdesign_inspector(session, bump, cx);
    }
    if session.snapshot.design_gates.is_empty() && session.snapshot.design_artifacts.is_empty() {
        return components::empty_state(
            "drafting-compass",
            "No designs to review yet",
            "When an agent attaches a design to a step in the plan, you can inspect and approve it here.",
        )
        .into_any_element();
    }
    let Some(node_id) = sync_selected_node(session, cx) else {
        return components::empty_state(
            "drafting-compass",
            "Nothing selected",
            "Pick a step in the plan to see its design.",
        )
        .into_any_element();
    };

    let shown = sync_displayed_design(session, &node_id, cx);
    let artifact = shown.as_ref().map(|shown| &shown.artifact);
    if let Some(artifact) = artifact.filter(|a| is_native(a)) {
        ensure_artifact_loaded(session, &node_id, artifact, cx);
    }
    let (fetch_state, selected_artboard) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        (ui.fetch_state.clone(), ui.selected_artboard_id.clone())
    };
    let loaded = match &fetch_state {
        ArtifactFetchState::Loaded { doc, .. } if artifact.is_some_and(is_native) => {
            active_artboard_id(doc, selected_artboard.as_deref()).map(|id| (doc.clone(), id))
        }
        _ => None,
    };
    let right = loaded.as_ref().map(|(doc, artboard_id)| {
        let ui = cx.default_global::<DesignInspectorUiState>();
        if ui.selected_artboard_id.is_none() {
            ui.selected_artboard_id = Some(artboard_id.clone());
        }
        let tree = cached_tree_layers(doc, artboard_id, cx);
        let canvas = cached_canvas_layers(doc, artboard_id, cx);
        let inspected = sections::Inspected {
            doc,
            artifact,
            key: shown.as_ref().map(|shown| &shown.key),
            artboard_id,
            tree: &tree,
            canvas: &canvas,
        };
        sections::render_inspector_pane(session, Some(inspected), None, bump, cx)
    });
    let artboard_id = loaded.as_ref().map(|(_, id)| id.as_str());
    let header = gate::render_gate_header(session, &node_id, shown.as_ref(), bump, cx);
    let center = render_center_pane(session, artifact, artboard_id, &fetch_state, bump, cx);
    render_split(header, center, right)
}

fn render_split(header: AnyElement, center: AnyElement, right: Option<AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .size_full()
        .bg(theme::BG)
        .font_family(theme::FONT_SANS)
        .child(header)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(CENTER_MIN_W))
                        .h_full()
                        .child(center),
                )
                .children(right),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::AssetSource;

    use super::*;

    #[test]
    fn design_inspector_icons_exist_in_assets() {
        let assets = akort_ui_kit::assets::AkortAssets;
        for name in [
            "drafting-compass",
            "pin",
            "check",
            "rotate-cw",
            "rotate-ccw",
            "chevron-down",
            "chevron-right",
            "box",
            "square",
            "file-text",
            "film",
            "triangle",
            "clipboard-check",
            "external-link",
            "circle-check",
            "circle-x",
            "info",
            "layers",
            "x",
        ] {
            let path = components::icon_path(name);
            assert!(
                assets.load(&path).unwrap().is_some(),
                "missing design inspector icon: {path}"
            );
        }
    }

    #[test]
    fn design_inspector_source_has_no_animations() {
        let with_animation = format!(".with_{}(", "animation");
        let animation_new = format!("{}::new(", "Animation");
        let request_frame = format!("request_{}_frame", "animation");
        let running = format!("{}_icon(", "running");
        for source in [
            include_str!("design_inspector.rs"),
            include_str!("design_inspector/akdesign.rs"),
            include_str!("design_inspector/akdesign/view.rs"),
            include_str!("design_inspector/canvas.rs"),
            include_str!("design_inspector/decision.rs"),
            include_str!("design_inspector/gate.rs"),
            include_str!("design_inspector/layers.rs"),
            include_str!("design_inspector/open.rs"),
            include_str!("design_inspector/pin.rs"),
            include_str!("design_inspector/receipt.rs"),
            include_str!("design_inspector/review.rs"),
            include_str!("design_inspector/sections.rs"),
            include_str!("design_inspector/state.rs"),
        ] {
            assert!(!source.contains(&with_animation), "animation found");
            assert!(!source.contains(&animation_new), "animation found");
            assert!(!source.contains(&request_frame), "animation found");
            assert!(!source.contains(&running), "animation found");
        }
    }
}
