//! A loaded design on its canvas, for reviews and previews alike, or why it cannot be seen.

use std::rc::Rc;

use super::fetch::DesignProblem;
use super::loader::LoadedDesign;
use super::picture_canvas::{
    CanvasEvent, CanvasProps, render_picture_canvas, render_zoom_control, show_design,
};
use super::scene::Artboard;
use super::selection::{LayerClick, click_layer};
use super::*;

/// The artboard on show, and the attached design it belongs to unless it is a standalone preview.
#[derive(Clone, Copy)]
pub(super) struct Viewed<'a> {
    pub design: &'a Arc<LoadedDesign>,
    pub artboard: &'a Artboard,
    pub artifact: Option<&'a ArtifactCacheKey>,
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
        .child(render_zoom_control(bump, cx))
}

fn on_canvas_event(viewed: Viewed<'_>) -> picture_canvas::CanvasHandler {
    let design = Arc::clone(viewed.design);
    let board_id = viewed.artboard.id.clone();
    let artifact = viewed.artifact.cloned();
    Rc::new(move |_, event, cx| match event {
        CanvasEvent::Hovered(layer) => {
            cx.default_global::<DesignInspectorUiState>()
                .hovered_layer_id = layer;
            cx.notify();
        }
        CanvasEvent::Pressed { layer, at } => {
            let Some(board) = design.scene.artboard(&board_id) else {
                return;
            };
            let pressed = layer.as_deref().and_then(|id| board.layer(id));
            if let Some(layer) = pressed.or_else(|| board.layers.first()) {
                let click = LayerClick {
                    artboard: &board.id,
                    layer,
                    at: Some(at),
                };
                click_layer(&design, click, artifact.as_ref(), cx);
            }
        }
    })
}

/// Puts the design on the canvas; call it before anything asks whether the owner can see it.
pub(super) fn show(session: &DesktopSession, viewed: Viewed<'_>, cx: &mut Context<DesktopSession>) {
    show_design(session, Arc::clone(viewed.design), &viewed.artboard.id, cx);
}

/// The canvas with its bar, for the design that [`show`] put there.
pub(super) fn render_stage(
    id: &'static str,
    viewed: Viewed<'_>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let ui = cx.default_global::<DesignInspectorUiState>();
    let pins = ui
        .pending_pin
        .iter()
        .filter(|pin| {
            Some(&pin.artifact) == viewed.artifact && pin.artboard_id == viewed.artboard.id
        })
        .map(|pin| [pin.x, pin.y])
        .collect();
    let props = CanvasProps {
        review: viewed.artifact.cloned(),
        selected: ui.selected_layer_id.clone(),
        hovered: ui.hovered_layer_id.clone(),
        pins,
        pin_mode: viewed.artifact.is_some() && ui.pin_mode,
        on_event: on_canvas_event(viewed),
    };
    let modes = viewed.artifact.map(|_| pin::render_mode_switch(cx));
    col(0.0)
        .size_full()
        .child(render_canvas_bar(modes, bump, cx))
        .child(render_picture_canvas(id, props, bump, cx))
}

pub(super) fn render_no_artboards() -> AnyElement {
    components::empty_state(
        "drafting-compass",
        "Nothing to show",
        "This design has no artboards.",
    )
    .debug_selector(|| "design-no-artboards".to_owned())
    .into_any_element()
}

/// Says why the design cannot be seen; `retry_id` names the button that calls `retry`.
pub(super) fn render_problem(
    selector: &'static str,
    retry_id: &'static str,
    problem: &DesignProblem,
    retry: impl Fn(&mut DesktopSession, &mut Context<DesktopSession>) + 'static,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let icon = if problem.is_unsupported() {
        "triangle"
    } else {
        "circle-x"
    };
    let button = (!problem.is_unsupported()).then(|| {
        components::secondary_button(retry_id, "Try again")
            .debug_selector(move || retry_id.to_owned())
            .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| retry(session, cx)))
    });
    components::empty_state(icon, problem.heading(), problem.detail())
        .debug_selector(move || selector.to_owned())
        .children(button.map(|button| div().pt(px(8.0)).child(button)))
        .into_any_element()
}
