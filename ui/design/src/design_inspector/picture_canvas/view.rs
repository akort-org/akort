//! The stage that shows a design picture: zoom, pan, outlines, pins and the request for a sharper one.

use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, BorderStyle, Bounds, ClickEvent, Context, Corners, CursorStyle, Div, Hsla,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement,
    Pixels, ScrollEvent, StatefulInteractiveElement, Styled, Window, canvas, div, fill, outline,
    point, prelude::FluentBuilder as _, px, size,
};

use akort_ui_kit::components;
use akort_ui_kit::dot_grid;
use akort_ui_kit::perf::Camera;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

use super::state::{
    PictureCanvasState, ShownPicture, ask_for_sharper, pan_by, refuse_picture, retry_picture,
    zoom_by,
};
use super::{StageView, ZOOM_STEP};
use crate::design_inspector::format_number;
use crate::design_inspector::loader::DesignLoadError;
use crate::design_inspector::presence::note_painted;
use crate::design_inspector::scene::{LayerRow, PageRect};
use crate::design_inspector::state::ArtifactCacheKey;

const NO_ORIGIN: &str =
    "Outlines and notes are off, because this picture's place on its page is unknown.";

#[derive(Debug, Clone, PartialEq)]
pub enum CanvasEvent {
    /// The layer under the pointer; `None` for the artboard itself and outside.
    Hovered(Option<String>),
    /// A press on the picture at a page point; `None` for the artboard itself.
    Pressed { layer: Option<String>, at: [f64; 2] },
}

pub type CanvasHandler = Rc<dyn Fn(&mut DesktopSession, CanvasEvent, &mut Context<DesktopSession>)>;

pub struct CanvasProps {
    /// The design under review; `None` for a standalone preview, which nobody approves.
    pub review: Option<ArtifactCacheKey>,
    pub selected: Option<String>,
    pub hovered: Option<String>,
    /// Page points.
    pub pins: Vec<[f64; 2]>,
    pub pin_mode: bool,
    pub on_event: CanvasHandler,
}

/// Zoom out, the current zoom (click to fit), zoom in.
pub fn render_zoom_control(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let zoom = cx.default_global::<PictureCanvasState>().zoom;
    let label = zoom.map_or_else(|| "Fit".to_owned(), |z| format!("{:.0}%", z * 100.0));
    let step = |id: &'static str, icon: &'static str, tip: &'static str, factor: f64| {
        components::icon_button(id, icon, false)
            .debug_selector(move || id.to_owned())
            .tooltip(components::text_tooltip(tip))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| zoom_by(factor, cx)))
    };
    let mono = components::mono(theme::size::MONO_COUNTER + bump, theme::MUTED, label);
    let fit = components::ghost_button("design-zoom-fit", "")
        .min_w(px(48.0))
        .px(px(6.0))
        .child(mono)
        .tooltip(components::text_tooltip("Fit to view"))
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let state = cx.default_global::<PictureCanvasState>();
            state.zoom = None;
            state.pan = [0.0, 0.0];
            cx.notify();
        }));
    let (out, into) = (1.0 / ZOOM_STEP, ZOOM_STEP);
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .child(step("design-zoom-out", "minus", "Zoom out", out))
        .child(fit)
        .child(step("design-zoom-in", "plus", "Zoom in", into))
}

fn stage_bounds(stage: Bounds<Pixels>, corner: [f64; 2], extent: [f64; 2]) -> Bounds<Pixels> {
    let at = point(px(corner[0] as f32), px(corner[1] as f32));
    Bounds::new(
        stage.origin + at,
        size(px(extent[0] as f32), px(extent[1] as f32)),
    )
}

/// What lies on top of the picture.
struct Marks {
    hovered: Option<PageRect>,
    selected: Option<PageRect>,
    pins: Vec<[f64; 2]>,
}

#[cfg(test)]
thread_local! {
    /// Stands in for a graphics card without room, because the headless window takes every image.
    pub(super) static REFUSE_IMAGES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether any of the picture was in view.
fn paint_picture(
    stage: Bounds<Pixels>,
    view: StageView,
    picture: &ShownPicture,
    marks: &Marks,
    window: &mut Window,
) -> Result<bool, DesignLoadError> {
    let map = &picture.map;
    let extent = map.page_size().map(|side| side * view.zoom);
    let place = stage_bounds(stage, view.offset, extent);
    let image = Arc::clone(&picture.image);
    let in_view = place
        .intersect(&stage)
        .intersect(&window.content_mask().bounds);
    #[cfg(test)]
    if REFUSE_IMAGES.get() {
        return Err(DesignLoadError::Paint("no room".to_owned()));
    }
    window
        .paint_image(place, place, Corners::default(), image, 0, false)
        .map_err(|error| {
            DesignLoadError::Paint(format!("the window could not take the picture: {error}"))
        })?;
    let mut frame = |rect: Option<PageRect>, color: Hsla, width: f32| {
        if let Some([corner, extent]) = rect.and_then(|rect| view.rect_to_stage(map, rect)) {
            let place = stage_bounds(stage, corner, extent);
            let mut quad = outline(place, color, BorderStyle::Solid);
            quad.border_widths = px(width).into();
            window.paint_quad(quad);
        }
    };
    frame(marks.selected, theme::PRIMARY.hsla(), 1.5);
    frame(marks.hovered, theme::ACCENT.alpha(0.85), 1.0);
    for [x, y] in marks
        .pins
        .iter()
        .filter_map(|pin| view.page_to_stage(map, *pin))
    {
        let badge = stage_bounds(stage, [x - 6.0, y - 6.0], [12.0, 12.0]);
        let mut quad = fill(badge, theme::ACCENT.hsla());
        quad.corner_radii = Corners::all(px(6.0));
        quad.border_widths = px(2.0).into();
        quad.border_color = theme::INK.hsla();
        window.paint_quad(quad);
    }
    Ok(!in_view.is_empty())
}

fn notice(message: String, retry: bool, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let text = components::text(theme::size::CHROME_SMALL + bump, theme::BODY, message);
    div()
        .debug_selector(|| "design-canvas-notice".to_owned())
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(8.0))
        .border_b_1()
        .border_color(theme::HAIRLINE)
        .child(components::icon("info", 12.0, theme::MUTED))
        .child(text.flex_1().min_w_0())
        .when(retry, |row| row.child(retry_button(cx)))
}

fn retry_button(cx: &mut Context<DesktopSession>) -> impl IntoElement + use<> {
    components::secondary_button("design-picture-retry", "Try again")
        .debug_selector(|| "design-picture-retry".to_owned())
        .on_click(cx.listener(|session, _: &ClickEvent, _, cx| retry_picture(session, cx)))
}

/// The artboard passed to [`show_design`], or why it cannot be seen yet.
pub fn render_picture_canvas(
    id: &'static str,
    props: CanvasProps,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let state = cx.default_global::<PictureCanvasState>();
    let board = state.board();
    let Some(board) = board else {
        return components::empty_state(
            "drafting-compass",
            "Nothing to show",
            "This design has no artboards.",
        )
        .into_any_element();
    };
    let problem = state
        .problem()
        .map(|error| format!("{error} ({})", error.code()));
    let Some(picture) = state.picture.clone() else {
        return match problem {
            Some(problem) => {
                components::empty_state("circle-x", "This artboard could not be drawn", problem)
                    .child(div().pt(px(8.0)).child(retry_button(cx)))
            }
            None => components::empty_state(
                "drafting-compass",
                "Drawing the design",
                board.name.clone(),
            ),
        }
        .into_any_element();
    };
    let bounds_of = |id: &Option<String>| {
        let layer: Option<&LayerRow> = id.as_deref().and_then(|id| board.layer(id));
        layer.and_then(|layer| layer.bounds)
    };
    let hovered = props
        .hovered
        .clone()
        .filter(|_| props.hovered != props.selected);
    let marks = Marks {
        hovered: bounds_of(&hovered),
        selected: bounds_of(&props.selected),
        pins: props.pins,
    };
    let [width, height] = picture.map.page_size();
    let is_drawing = if state.queue.is_busy() {
        " · drawing"
    } else {
        ""
    };
    let label = format!(
        "{width:.0} × {height:.0} · {}x{is_drawing}",
        format_number(picture.map.scale())
    );
    let has_origin = picture.map.has_origin();
    let frame = state.frame_of(props.review);
    let known = props.hovered;
    let weak = cx.weak_entity();
    let weak_paint = weak.clone();
    let drawing = canvas(
        move |bounds, window, cx| {
            cx.default_global::<PictureCanvasState>().stage = Some(bounds);
            ask_for_sharper(&weak, window, cx);
        },
        move |bounds, (), window, cx| {
            dot_grid::paint_dot_grid(bounds, Camera::default(), window);
            if let Some((view, _)) = cx.default_global::<PictureCanvasState>().view() {
                match (paint_picture(bounds, view, &picture, &marks, window), frame) {
                    (Ok(true), Some(frame)) => {
                        note_painted(window.window_handle().window_id(), frame, cx);
                    }
                    (Ok(_), _) => {}
                    (Err(error), _) => refuse_picture(&weak_paint, &picture, error, cx),
                }
            }
        },
    )
    .size_full();
    let (pressed, moved, left) = (
        Rc::clone(&props.on_event),
        Rc::clone(&props.on_event),
        props.on_event,
    );
    let stage = div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .relative()
        .flex_1()
        .min_h_0()
        .w_full()
        .bg(theme::BG)
        .overflow_hidden()
        .when(props.pin_mode && has_origin, |el| {
            el.cursor(CursorStyle::Crosshair)
        })
        .on_scroll(cx.listener(|_, event: &ScrollEvent, _, cx| {
            let delta = event.delta.pixel_delta(px(20.0));
            pan_by([f64::from(delta.x), f64::from(delta.y)], cx);
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |session, event: &MouseDownEvent, _, cx| {
                let state = cx.default_global::<PictureCanvasState>();
                if let Some(at) = state.pointer_to_page(event.position) {
                    let layer = state.layer_at(at);
                    pressed(session, CanvasEvent::Pressed { layer, at }, cx);
                }
            }),
        )
        .on_mouse_move(cx.listener(move |session, event: &MouseMoveEvent, _, cx| {
            let state = cx.default_global::<PictureCanvasState>();
            let at = state.pointer_to_page(event.position);
            let layer = at.and_then(|at| state.layer_at(at));
            if layer != known {
                moved(session, CanvasEvent::Hovered(layer), cx);
            }
        }))
        .on_hover(cx.listener(move |session, is_over: &bool, _, cx| {
            if !is_over {
                left(session, CanvasEvent::Hovered(None), cx);
            }
        }))
        .child(drawing)
        .child(
            components::mono(theme::size::MONO_COUNTER + bump, theme::TERTIARY, label)
                .absolute()
                .left(px(10.0))
                .bottom(px(10.0))
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(theme::radius::CHIP))
                .bg(theme::NAV),
        );
    let notices = [
        (!has_origin).then(|| notice(NO_ORIGIN.to_owned(), false, bump, cx)),
        problem.map(|problem| {
            let message = format!("The sharper picture could not be drawn: {problem}");
            notice(message, true, bump, cx)
        }),
    ];
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .children(notices.into_iter().flatten())
        .child(stage)
        .into_any_element()
}
