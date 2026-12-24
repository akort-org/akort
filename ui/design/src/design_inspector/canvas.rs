//! The design canvas: dotted stage, fit/zoom/pan, native artboard painting, hover bounds, redlines and pins.

use std::sync::Arc;

use gpui::{
    AnyElement, App, BorderStyle, Bounds as GpuiBounds, ClickEvent, Context, Corners, CursorStyle,
    Div, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    ParentElement, PathBuilder, Pixels, RenderImage, ScrollEvent, SharedString, Stateful,
    StatefulInteractiveElement, Styled, TextAlign, TextRun, Window, canvas, div, fill, font,
    outline, point, prelude::FluentBuilder as _, px, size,
};

use super::model::{Bounds, DesignDocument, FlatLayerRow, LayerKind, parse_hex_color};
use super::redline::{compute_redlines, hit_test_layer};
use super::state::{ArtifactCacheKey, DesignInspectorUiState, cached_canvas_layers, select_layer};
use akort_ui_kit::components;
use akort_ui_kit::dot_grid;
use akort_ui_kit::perf::Camera;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

const PREVIEW_PAD: f32 = 16.0;
const ZOOM_MIN: f64 = 0.1;
const ZOOM_MAX: f64 = 4.0;
const ZOOM_STEP: f64 = 1.25;
const ZOOM_BELOW_FIT: f64 = 0.25;

#[derive(Default)]
struct CanvasViewportState {
    bounds: Option<GpuiBounds<Pixels>>,
    fit: Option<CanvasFit>,
    fitted_scale: Option<f64>,
}

impl gpui::Global for CanvasViewportState {}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CanvasFit {
    pub scale: f64,
    pub offset_x: f64,
    pub offset_y: f64,
}

pub fn fit_artboard(artboard: Bounds, viewport_w: f32, viewport_h: f32) -> CanvasFit {
    let avail_w = (viewport_w - PREVIEW_PAD * 2.0).max(1.0) as f64;
    let avail_h = (viewport_h - PREVIEW_PAD * 2.0).max(1.0) as f64;
    let content_w = artboard.width.max(1.0);
    let content_h = artboard.height.max(1.0);
    let scale = (avail_w / content_w).min(avail_h / content_h).max(0.0001);
    let drawn_w = content_w * scale;
    let drawn_h = content_h * scale;
    CanvasFit {
        scale,
        offset_x: (viewport_w as f64 - drawn_w) / 2.0 - artboard.x * scale,
        offset_y: (viewport_h as f64 - drawn_h) / 2.0 - artboard.y * scale,
    }
}

/// Keeps some of the artboard in reach; a drawing smaller than the viewport does not pan.
fn clamp_pan(artboard: Bounds, viewport: (f32, f32), scale: f64, pan: (f64, f64)) -> (f64, f64) {
    let limit = |drawn: f64, room: f32| {
        ((drawn * scale + f64::from(PREVIEW_PAD) * 2.0 - f64::from(room)) / 2.0).max(0.0)
    };
    let (x, y) = (
        limit(artboard.width, viewport.0),
        limit(artboard.height, viewport.1),
    );
    (pan.0.clamp(-x, x), pan.1.clamp(-y, y))
}

fn fitted_scale(artboard: Bounds, viewport: (f32, f32)) -> f64 {
    fit_artboard(artboard, viewport.0, viewport.1)
        .scale
        .min(1.0)
}

/// The artboard fitted to the viewport (never enlarged), or at an explicit zoom and pan.
pub fn view_artboard(
    artboard: Bounds,
    viewport: (f32, f32),
    zoom: Option<f64>,
    pan: (f64, f64),
) -> CanvasFit {
    let scale = zoom.unwrap_or_else(|| fitted_scale(artboard, viewport));
    let pan = clamp_pan(artboard, viewport, scale, pan);
    let centre = |room: f32, at: f64, extent: f64, pan: f64| {
        (f64::from(room) - extent.max(1.0) * scale) / 2.0 - at * scale + pan
    };
    CanvasFit {
        scale,
        offset_x: centre(viewport.0, artboard.x, artboard.width, pan.0),
        offset_y: centre(viewport.1, artboard.y, artboard.height, pan.1),
    }
}

impl CanvasFit {
    pub fn artboard_to_screen(&self, bounds: Bounds, origin: (f64, f64)) -> GpuiBounds<Pixels> {
        let x = origin.0 + self.offset_x + bounds.x * self.scale;
        let y = origin.1 + self.offset_y + bounds.y * self.scale;
        GpuiBounds::new(
            point(px(x as f32), px(y as f32)),
            size(
                px((bounds.width * self.scale).max(0.0) as f32),
                px((bounds.height * self.scale).max(0.0) as f32),
            ),
        )
    }

    pub fn screen_to_artboard(
        &self,
        screen_x: f64,
        screen_y: f64,
        origin: (f64, f64),
    ) -> (f64, f64) {
        let x = (screen_x - origin.0 - self.offset_x) / self.scale;
        let y = (screen_y - origin.1 - self.offset_y) / self.scale;
        (normalize_zero(x), normalize_zero(y))
    }
}

fn normalize_zero(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

fn paint_quad(window: &mut Window, bounds: GpuiBounds<Pixels>, color: gpui::Hsla, radius: f32) {
    if bounds.size.width <= px(0.0) || bounds.size.height <= px(0.0) {
        return;
    }
    let mut quad = fill(bounds, color);
    if radius > 0.0 {
        quad.corner_radii = Corners::all(px(radius));
    }
    window.paint_quad(quad);
}

fn outline_quad(window: &mut Window, bounds: GpuiBounds<Pixels>, color: gpui::Hsla, width: f32) {
    if bounds.size.width <= px(0.0) || bounds.size.height <= px(0.0) {
        return;
    }
    let mut quad = outline(bounds, color, BorderStyle::Solid);
    quad.border_widths = px(width).into();
    window.paint_quad(quad);
}

fn paint_text(
    window: &mut Window,
    cx: &mut App,
    origin: (f32, f32),
    text: &str,
    font_size: f32,
    color: gpui::Hsla,
) {
    if text.is_empty() || font_size < 2.0 {
        return;
    }
    let line = window.text_system().shape_line(
        SharedString::from(text.to_owned()),
        px(font_size),
        &[TextRun {
            len: text.len(),
            font: font(theme::FONT_SANS),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        }],
        None,
    );
    let _ = line.paint(
        point(px(origin.0), px(origin.1)),
        px(font_size * 1.25),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

fn paint_guide(
    window: &mut Window,
    cx: &mut App,
    origin: (f64, f64),
    fit: &CanvasFit,
    guide: &super::redline::RedlineGuide,
    color: gpui::Hsla,
) {
    let (x1, y1, x2, y2) = (guide.x1, guide.y1, guide.x2, guide.y2);
    let sx1 = (origin.0 + fit.offset_x + x1 * fit.scale) as f32;
    let sy1 = (origin.1 + fit.offset_y + y1 * fit.scale) as f32;
    let sx2 = (origin.0 + fit.offset_x + x2 * fit.scale) as f32;
    let sy2 = (origin.1 + fit.offset_y + y2 * fit.scale) as f32;
    let mut builder = PathBuilder::stroke(px(1.0));
    builder.move_to(point(px(sx1), px(sy1)));
    builder.line_to(point(px(sx2), px(sy2)));
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
    let mid_x = (sx1 + sx2) / 2.0 + 4.0;
    let mid_y = (sy1 + sy2) / 2.0 - 12.0;
    paint_text(window, cx, (mid_x, mid_y), &guide.label, 10.0, color);
}

fn pinned_badge(window: &mut Window, position: (f32, f32)) {
    let badge = GpuiBounds::new(
        point(px(position.0 - 6.0), px(position.1 - 6.0)),
        size(px(12.0), px(12.0)),
    );
    let mut quad = fill(badge, theme::ACCENT.hsla());
    quad.corner_radii = Corners::all(px(6.0));
    quad.border_widths = px(2.0).into();
    quad.border_color = theme::INK.hsla();
    window.paint_quad(quad);
}

fn paint_layer(
    window: &mut Window,
    cx: &mut App,
    row: &FlatLayerRow,
    fit: &CanvasFit,
    origin: (f64, f64),
) {
    let screen = fit.artboard_to_screen(row.bounds, origin);
    let radius = row.radius.map(|r| (r * fit.scale) as f32).unwrap_or(0.0);
    match row.kind {
        LayerKind::Artboard | LayerKind::Frame | LayerKind::Rect => {
            if let Some(hex) = row.resolved_fill.as_deref()
                && let Some(color) = parse_hex_color(hex)
            {
                paint_quad(window, screen, color, radius);
            }
            if matches!(row.kind, LayerKind::Artboard | LayerKind::Frame)
                && row.resolved_fill.is_none()
            {
                outline_quad(window, screen, theme::CARD_EDGE.alpha(0.5), 1.0);
            }
        }
        LayerKind::Text => {
            let text = row.text.as_deref().unwrap_or(row.label.as_str());
            let size = ((row.font_size.unwrap_or(12.0) * fit.scale) as f32).max(8.0);
            let color = row
                .resolved_fill
                .as_deref()
                .and_then(parse_hex_color)
                .unwrap_or_else(|| theme::INK.hsla());
            paint_text(
                window,
                cx,
                (f32::from(screen.origin.x), f32::from(screen.origin.y)),
                text,
                size,
                color,
            );
        }
        LayerKind::Image => {
            paint_quad(window, screen, theme::RAISED.alpha(0.85), radius);
            outline_quad(window, screen, theme::EDGE.alpha(0.8), 1.0);
            let asset = row.asset.as_deref().unwrap_or("image");
            paint_text(
                window,
                cx,
                (
                    f32::from(screen.origin.x) + 4.0,
                    f32::from(screen.origin.y) + 4.0,
                ),
                asset,
                10.0,
                theme::MUTED.hsla(),
            );
        }
    }
}

/// The layer spacing is measured against: hovered, else the parent, else the artboard.
pub(super) fn redline_target<'a>(
    rows: &'a [FlatLayerRow],
    selected: &FlatLayerRow,
    hovered_id: Option<&str>,
) -> Option<&'a FlatLayerRow> {
    if let Some(hovered) = hovered_id
        && hovered != selected.id
        && let Some(row) = rows.iter().find(|row| row.id == hovered)
    {
        return Some(row);
    }
    if let Some(parent) = selected.parent_id.as_deref()
        && let Some(row) = rows.iter().find(|row| row.id == parent)
    {
        return Some(row);
    }
    rows.iter()
        .find(|row| row.kind == LayerKind::Artboard && row.artboard_id == selected.artboard_id)
}

/// The dotted stage; `paint` draws in artboard space through the fit it receives.
fn render_stage(
    id: &'static str,
    artboard: Bounds,
    bump: f32,
    paint: impl FnOnce(&mut Window, &mut App, &CanvasFit, (f64, f64)) + 'static,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let (zoom, pan) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        (ui.canvas_zoom, ui.canvas_pan)
    };
    let drawing = canvas(
        move |bounds, _, cx| {
            let room = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            let fit = view_artboard(artboard, room, zoom, pan);
            let viewport = cx.default_global::<CanvasViewportState>();
            viewport.bounds = Some(bounds);
            viewport.fit = Some(fit);
            viewport.fitted_scale = Some(fitted_scale(artboard, room));
            fit
        },
        move |bounds, fit, window, cx| {
            dot_grid::paint_dot_grid(bounds, Camera::default(), window);
            let origin = (f64::from(bounds.origin.x), f64::from(bounds.origin.y));
            paint(window, cx, &fit, origin);
        },
    )
    .size_full();
    div()
        .id(id)
        .debug_selector(move || id.to_owned())
        .relative()
        .flex_1()
        .min_h_0()
        .w_full()
        .bg(theme::BG)
        .overflow_hidden()
        .on_scroll(cx.listener(move |_, event: &ScrollEvent, _, cx| {
            let delta = event.delta.pixel_delta(px(20.0));
            pan_by(artboard, f64::from(delta.x), f64::from(delta.y), cx);
        }))
        .child(drawing)
        .child(
            components::mono(
                theme::size::MONO_COUNTER + bump,
                theme::TERTIARY,
                format!("{:.0} × {:.0}", artboard.width, artboard.height),
            )
            .absolute()
            .left(px(10.0))
            .bottom(px(10.0))
            .px(px(6.0))
            .py(px(2.0))
            .rounded(px(theme::radius::CHIP))
            .bg(theme::NAV),
        )
}

fn pan_by(artboard: Bounds, dx: f64, dy: f64, cx: &mut Context<DesktopSession>) {
    let Some((bounds, fit)) = cx
        .try_global::<CanvasViewportState>()
        .and_then(|v| Some((v.bounds?, v.fit?)))
    else {
        return;
    };
    let room = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let ui = cx.default_global::<DesignInspectorUiState>();
    let from = clamp_pan(artboard, room, fit.scale, ui.canvas_pan);
    let next = clamp_pan(artboard, room, fit.scale, (from.0 + dx, from.1 + dy));
    if next != ui.canvas_pan {
        ui.canvas_pan = next;
        cx.notify();
    }
}

/// The scale after one zoom step; zooming out never enlarges, however small the fitted scale is.
fn stepped_zoom(from: f64, factor: f64, fitted: f64) -> f64 {
    let min = ZOOM_MIN.min(fitted * ZOOM_BELOW_FIT).min(from);
    (from * factor).clamp(min, ZOOM_MAX.max(from))
}

fn zoom_step(factor: f64, cx: &App) -> (f64, f64) {
    let viewport = cx.try_global::<CanvasViewportState>();
    let fitted = viewport.and_then(|v| v.fitted_scale).unwrap_or(1.0);
    let from = cx
        .try_global::<DesignInspectorUiState>()
        .and_then(|ui| ui.canvas_zoom)
        .unwrap_or(fitted);
    (from, stepped_zoom(from, factor, fitted))
}

fn zoom_by(factor: f64, cx: &mut Context<DesktopSession>) {
    let (from, to) = zoom_step(factor, cx);
    if from == to {
        return;
    }
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.canvas_zoom = Some(to);
    ui.canvas_pan = (ui.canvas_pan.0 * to / from, ui.canvas_pan.1 * to / from);
    cx.notify();
}

/// Zoom out, the current zoom (click to fit), zoom in.
pub(super) fn render_zoom_control(bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let zoom = cx.default_global::<DesignInspectorUiState>().canvas_zoom;
    let label = zoom.map_or_else(|| "Fit".to_owned(), |z| format!("{:.0}%", z * 100.0));
    let step = |id: &'static str, icon: &'static str, tip: &'static str, factor: f64| {
        components::icon_button(id, icon, false)
            .debug_selector(move || id.to_owned())
            .tooltip(components::text_tooltip(tip))
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| zoom_by(factor, cx)))
    };
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .child(step(
            "design-zoom-out",
            "minus",
            "Zoom out",
            1.0 / ZOOM_STEP,
        ))
        .child(
            components::ghost_button("design-zoom-fit", "")
                .min_w(px(48.0))
                .px(px(6.0))
                .child(components::mono(
                    theme::size::MONO_COUNTER + bump,
                    theme::MUTED,
                    label,
                ))
                .tooltip(components::text_tooltip("Fit to view"))
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<DesignInspectorUiState>();
                    ui.canvas_zoom = None;
                    ui.canvas_pan = (0.0, 0.0);
                    cx.notify();
                })),
        )
        .child(step("design-zoom-in", "plus", "Zoom in", ZOOM_STEP))
}

/// A rendered artboard image on the shared stage.
pub(super) fn render_image_canvas(
    id: &'static str,
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Stateful<Div> {
    let artboard = Bounds {
        x: 0.0,
        y: 0.0,
        width: f64::from(width),
        height: f64::from(height),
    };
    render_stage(
        id,
        artboard,
        bump,
        move |window, _, fit, origin| {
            let bounds = fit.artboard_to_screen(artboard, origin);
            if let Err(error) =
                window.paint_image(bounds, bounds, Corners::default(), image, 0, false)
            {
                tracing::warn!(%error, "design preview image could not be painted");
            }
        },
        cx,
    )
}

pub fn render_canvas(
    doc: &Arc<DesignDocument>,
    artifact: &ArtifactCacheKey,
    artboard_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let artboard = artboard_id
        .and_then(|id| doc.artboards.iter().find(|board| board.id == id))
        .or_else(|| doc.artboards.first());
    let Some(artboard) = artboard else {
        return components::empty_state(
            "drafting-compass",
            "Nothing to show",
            "This design has no artboards.",
        )
        .into_any_element();
    };

    let (selected_layer_id, hovered_layer_id, pin_mode, pending_pin) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        (
            ui.selected_layer_id.clone(),
            ui.hovered_layer_id.clone(),
            ui.pin_mode,
            ui.pending_pin
                .clone()
                .filter(|pin| pin.artifact == *artifact),
        )
    };
    let flat = cached_canvas_layers(doc, &artboard.id, cx);
    let find = |id: Option<&str>| id.and_then(|id| flat.rows.iter().find(|row| row.id == id));
    let selected = find(selected_layer_id.as_deref()).cloned();
    let hovered = find(hovered_layer_id.as_deref())
        .filter(|row| selected.as_ref().is_none_or(|s| s.id != row.id))
        .cloned();
    let redlines = selected.as_ref().and_then(|selected| {
        redline_target(&flat.rows, selected, hovered_layer_id.as_deref()).map(|target| {
            compute_redlines(
                (selected.id.as_str(), selected.bounds),
                (target.id.as_str(), target.bounds),
            )
        })
    });

    let paint_flat = Arc::clone(&flat);
    let stage = render_stage(
        "design-inspector-canvas",
        artboard.bounds,
        bump,
        move |window, cx, fit, origin| {
            for row in &paint_flat.rows {
                paint_layer(window, cx, row, fit, origin);
            }
            if let Some(selected) = &selected {
                let screen = fit.artboard_to_screen(selected.bounds, origin);
                outline_quad(window, screen, theme::PRIMARY.hsla(), 1.5);
            }
            if let Some(hovered) = &hovered {
                let screen = fit.artboard_to_screen(hovered.bounds, origin);
                outline_quad(window, screen, theme::ACCENT.alpha(0.85), 1.0);
            }
            for guide in redlines.iter().flat_map(|m| &m.guides) {
                paint_guide(window, cx, origin, fit, guide, theme::BRAND.hsla());
            }
            if let Some(pin) = &pending_pin {
                let sx = (origin.0 + fit.offset_x + pin.x * fit.scale) as f32;
                let sy = (origin.1 + fit.offset_y + pin.y * fit.scale) as f32;
                pinned_badge(window, (sx, sy));
            }
        },
        cx,
    );

    let (down_flat, move_flat) = (Arc::clone(&flat), flat);
    let artifact = artifact.clone();
    let (down_board, move_board) = (artboard.id.clone(), artboard.id.clone());
    stage
        .when(pin_mode, |el| el.cursor(CursorStyle::Crosshair))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, event: &MouseDownEvent, _, cx| {
                let at = event.position;
                handle_canvas_pointer(&down_flat.rows, &down_board, &artifact, at.x, at.y, cx);
            }),
        )
        .on_mouse_move(cx.listener(move |_, event: &MouseMoveEvent, _, cx| {
            let at = event.position;
            handle_canvas_hover(&move_flat.rows, &move_board, at.x, at.y, cx);
        }))
        .on_mouse_down_out(cx.listener(|_, _: &MouseDownEvent, _, cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            if ui.hovered_layer_id.take().is_some() {
                cx.notify();
            }
        }))
        .into_any_element()
}

fn canvas_point_to_artboard(cx: &App, screen_x: Pixels, screen_y: Pixels) -> Option<(f64, f64)> {
    let viewport = cx.try_global::<CanvasViewportState>()?;
    let bounds = viewport.bounds?;
    let fit = viewport.fit?;
    let origin = (f64::from(bounds.origin.x), f64::from(bounds.origin.y));
    let (ax, ay) = fit.screen_to_artboard(f64::from(screen_x), f64::from(screen_y), origin);
    Some((ax, ay))
}

fn handle_canvas_pointer(
    rows: &[FlatLayerRow],
    artboard_id: &str,
    artifact: &ArtifactCacheKey,
    screen_x: Pixels,
    screen_y: Pixels,
    cx: &mut Context<DesktopSession>,
) {
    let Some((ax, ay)) = canvas_point_to_artboard(cx, screen_x, screen_y) else {
        return;
    };
    let artboard_row = rows
        .iter()
        .find(|row| row.kind == LayerKind::Artboard && row.artboard_id == artboard_id);
    let hit = hit_test_layer(rows, artboard_id, ax, ay)
        .filter(|row| row.kind != LayerKind::Artboard)
        .or(artboard_row);
    let Some(row) = hit else {
        return;
    };
    let selected = (row.kind != LayerKind::Artboard).then(|| row.id.clone());
    let ui = cx.default_global::<DesignInspectorUiState>();
    select_layer(ui, row, selected, Some(artifact));
    cx.notify();
}

fn handle_canvas_hover(
    rows: &[FlatLayerRow],
    artboard_id: &str,
    screen_x: Pixels,
    screen_y: Pixels,
    cx: &mut Context<DesktopSession>,
) {
    let Some((ax, ay)) = canvas_point_to_artboard(cx, screen_x, screen_y) else {
        return;
    };
    let hit = hit_test_layer(rows, artboard_id, ax, ay)
        .filter(|row| row.kind != LayerKind::Artboard)
        .map(|row| row.id.clone());
    let ui = cx.default_global::<DesignInspectorUiState>();
    if ui.hovered_layer_id != hit {
        ui.hovered_layer_id = hit;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_artboard_is_deterministic_and_preserves_aspect_ratio() {
        let artboard = Bounds {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 200.0,
        };
        let fit = fit_artboard(artboard, 432.0, 272.0);
        assert!((fit.scale - 1.0).abs() < 1e-6);
        assert!((fit.offset_x - 16.0).abs() < 1e-6);
        assert!((fit.offset_y - 36.0).abs() < 1e-6);
        let again = fit_artboard(artboard, 432.0, 272.0);
        assert_eq!(fit, again);

        let fit_round = fit.artboard_to_screen(artboard, (0.0, 0.0));
        assert!((f32::from(fit_round.origin.x) - 16.0).abs() < 1e-3);
        assert!((f32::from(fit_round.origin.y) - 36.0).abs() < 1e-3);
        assert!((f32::from(fit_round.size.width) - 400.0).abs() < 1e-3);
        assert!((f32::from(fit_round.size.height) - 200.0).abs() < 1e-3);

        let (ax, ay) = fit.screen_to_artboard(116.0, 86.0, (0.0, 0.0));
        assert!((ax - 100.0).abs() < 1e-6);
        assert!((ay - 50.0).abs() < 1e-6);
    }

    #[test]
    fn fit_artboard_handles_negative_origin_and_tall_artboards() {
        let artboard = Bounds {
            x: -20.0,
            y: -10.0,
            width: 100.0,
            height: 400.0,
        };
        let fit = fit_artboard(artboard, 432.0, 272.0);
        assert!((fit.scale - 0.6).abs() < 1e-6);
        let screen = fit.artboard_to_screen(artboard, (0.0, 0.0));
        assert!((f32::from(screen.size.width) - 60.0).abs() < 1e-3);
        assert!((f32::from(screen.size.height) - 240.0).abs() < 1e-3);
        let center = Bounds {
            x: 30.0,
            y: 190.0,
            width: 0.0,
            height: 0.0,
        };
        let center_screen = fit.artboard_to_screen(center, (0.0, 0.0));
        let (rx, ry) = fit.screen_to_artboard(
            f64::from(center_screen.origin.x),
            f64::from(center_screen.origin.y),
            (0.0, 0.0),
        );
        assert!((rx - center.x).abs() < 1e-4);
        assert!((ry - center.y).abs() < 1e-4);
    }
    #[test]
    fn view_never_enlarges_to_fit_and_clamps_pan() {
        let artboard = Bounds {
            x: 0.0,
            y: 0.0,
            width: 400.0,
            height: 200.0,
        };
        let fitted = view_artboard(artboard, (1000.0, 800.0), None, (50.0, 50.0));
        assert_eq!(fitted.scale, 1.0);
        assert_eq!((fitted.offset_x, fitted.offset_y), (300.0, 300.0));

        let small = view_artboard(artboard, (232.0, 232.0), None, (0.0, 0.0));
        assert_eq!(small, fit_artboard(artboard, 232.0, 232.0));

        let zoomed = view_artboard(artboard, (432.0, 432.0), Some(2.0), (9_999.0, 9_999.0));
        assert_eq!(zoomed.offset_x, 16.0);
        assert_eq!(zoomed.offset_y, 16.0);
        let (ax, ay) = zoomed.screen_to_artboard(16.0, 16.0, (0.0, 0.0));
        assert_eq!((ax, ay), (0.0, 0.0));
    }

    #[test]
    fn zooming_out_never_enlarges_even_below_the_usual_minimum() {
        for fitted in [0.01, 0.05, 0.1, 0.5, 1.0] {
            let mut scale = fitted;
            for _ in 0..40 {
                let next = stepped_zoom(scale, 1.0 / ZOOM_STEP, fitted);
                assert!(next <= scale, "{scale} grew to {next} from fit {fitted}");
                scale = next;
            }
            assert!(scale < fitted, "fit {fitted} could not be zoomed out");
            assert!(stepped_zoom(scale, ZOOM_STEP, fitted) > scale);
        }
        assert_eq!(stepped_zoom(ZOOM_MAX, ZOOM_STEP, 1.0), ZOOM_MAX);
        assert_eq!(stepped_zoom(0.01, 1.0 / ZOOM_STEP, 1.0), 0.01);
    }
}
