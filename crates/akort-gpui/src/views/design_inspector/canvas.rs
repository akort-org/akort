//! Bounded, deterministic native artboard preview with hover bounds, redlines and pin badges.

use std::sync::Arc;

use gpui::{
    AnyElement, App, BorderStyle, Bounds as GpuiBounds, Context, Corners, CursorStyle,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement,
    PathBuilder, Pixels, SharedString, Styled, TextAlign, TextRun, Window, canvas, div, fill, font,
    outline, point, prelude::FluentBuilder as _, px, size,
};

use super::model::{Bounds, DesignDocument, FlatLayerRow, LayerKind, parse_hex_color};
use super::redline::{compute_redlines, hit_test_layer};
use super::state::{DesignInspectorUiState, cached_canvas_layers, pending_pin_for_row};
use crate::components;
use crate::session::DesktopSession;
use crate::theme;

const PREVIEW_MAX_W: f32 = 720.0;
const PREVIEW_MAX_H: f32 = 480.0;
const PREVIEW_PAD: f32 = 16.0;

#[derive(Default)]
struct CanvasViewportState {
    bounds: Option<GpuiBounds<Pixels>>,
    fit: Option<CanvasFit>,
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

fn pinned_badge(window: &mut Window, cx: &mut App, position: (f32, f32), label: &str) {
    let badge = GpuiBounds::new(
        point(px(position.0 - 5.0), px(position.1 - 5.0)),
        size(px(10.0), px(10.0)),
    );
    paint_quad(window, badge, theme::ACCENT.hsla(), 5.0);
    outline_quad(window, badge, theme::INK.hsla(), 1.0);
    paint_text(
        window,
        cx,
        (position.0 + 8.0, position.1 - 12.0),
        label,
        10.0,
        theme::INK.hsla(),
    );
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
                &format!("[asset] {asset}"),
                10.0,
                theme::MUTED.hsla(),
            );
        }
    }
}

fn redline_target<'a>(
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

fn doc_title(doc: &DesignDocument, artboard_label: &str) -> String {
    match doc.name.as_deref() {
        Some(name) if !name.is_empty() => format!("{name} · {artboard_label}"),
        _ => artboard_label.to_owned(),
    }
}

pub fn render_canvas(
    _session: &DesktopSession,
    doc: &Arc<DesignDocument>,
    artboard_id: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let artboard = artboard_id
        .and_then(|id| doc.artboards.iter().find(|board| board.id == id))
        .or_else(|| doc.artboards.first());
    let Some(artboard) = artboard else {
        return div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .child(components::metadata(
                theme::size::CHROME_SMALL + bump,
                "Design document has no artboards.",
            ))
            .into_any_element();
    };

    let (selected_layer_id, hovered_layer_id, pin_mode, pending_pin) = {
        let ui = cx.default_global::<DesignInspectorUiState>();
        (
            ui.selected_layer_id.clone(),
            ui.hovered_layer_id.clone(),
            ui.pin_mode,
            ui.pending_pin.clone(),
        )
    };

    let flat = cached_canvas_layers(doc, &artboard.id, cx);
    let rows = flat.rows.as_slice();
    let selected_row = selected_layer_id
        .as_deref()
        .and_then(|id| rows.iter().find(|row| row.id == id));
    let hovered_row = hovered_layer_id
        .as_deref()
        .and_then(|id| rows.iter().find(|row| row.id == id));
    let redline_measurement = selected_row.and_then(|selected| {
        redline_target(rows, selected, hovered_layer_id.as_deref()).map(|target| {
            compute_redlines(
                (selected.id.as_str(), selected.bounds),
                (target.id.as_str(), target.bounds),
            )
        })
    });

    let artboard_bounds = artboard.bounds;
    let preview_w = artboard_bounds.width.clamp(64.0, PREVIEW_MAX_W as f64) as f32;
    let preview_h = artboard_bounds.height.clamp(64.0, PREVIEW_MAX_H as f64) as f32;
    let fit = fit_artboard(artboard_bounds, preview_w, preview_h);

    let paint_flat = Arc::clone(&flat);
    let paint_selected = selected_row.cloned();
    let paint_hovered = hovered_row.cloned();
    let paint_redlines = redline_measurement.clone();
    let paint_pin = pending_pin.clone();
    let prepaint_fit = fit;
    let paint_fit = fit;

    let preview = canvas(
        move |bounds, _, cx| {
            let viewport = cx.default_global::<CanvasViewportState>();
            viewport.bounds = Some(bounds);
            viewport.fit = Some(prepaint_fit);
            (bounds.origin, paint_fit)
        },
        move |bounds, (origin, fit), window, cx| {
            let origin = (f64::from(origin.x), f64::from(origin.y));
            paint_quad(window, bounds, theme::BG.hsla(), 0.0);
            for row in &paint_flat.rows {
                paint_layer(window, cx, row, &fit, origin);
            }
            if let Some(selected) = &paint_selected {
                let screen = fit.artboard_to_screen(selected.bounds, origin);
                outline_quad(window, screen, theme::PRIMARY.hsla(), 1.5);
            }
            if let Some(hovered) = &paint_hovered
                && paint_selected.as_ref().map(|s| s.id.as_str()) != Some(hovered.id.as_str())
            {
                let screen = fit.artboard_to_screen(hovered.bounds, origin);
                outline_quad(window, screen, theme::ACCENT.alpha(0.85), 1.0);
            }
            if let Some(measurement) = &paint_redlines {
                let guide_color = theme::BRAND.hsla();
                for guide in &measurement.guides {
                    paint_guide(window, cx, origin, &fit, guide, guide_color);
                }
            }
            if let Some(pin) = &paint_pin {
                let sx = (origin.0 + fit.offset_x + pin.x * fit.scale) as f32;
                let sy = (origin.1 + fit.offset_y + pin.y * fit.scale) as f32;
                pinned_badge(window, cx, (sx, sy), &format!("pin ({}, {})", pin.x, pin.y));
            }
        },
    )
    .w(px(preview_w))
    .h(px(preview_h));

    let hit_artboard_id = artboard.id.clone();
    let interactive = div()
        .id("design-inspector-canvas")
        .debug_selector(|| "design-inspector-canvas".to_owned())
        .relative()
        .flex()
        .items_center()
        .justify_center()
        .w_full()
        .h(px(preview_h))
        .bg(theme::TILE)
        .rounded(px(8.0))
        .border_1()
        .border_color(theme::CARD_EDGE)
        .overflow_hidden()
        .when(pin_mode, |el| el.cursor(CursorStyle::Crosshair))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener({
                let flat = Arc::clone(&flat);
                let artboard_id = hit_artboard_id.clone();
                move |_, event: &MouseDownEvent, _, cx| {
                    handle_canvas_pointer(
                        &flat.rows,
                        &artboard_id,
                        event.position.x,
                        event.position.y,
                        cx,
                    );
                }
            }),
        )
        .on_mouse_move(cx.listener({
            let flat = Arc::clone(&flat);
            let artboard_id = hit_artboard_id.clone();
            move |_, event: &MouseMoveEvent, _, cx| {
                handle_canvas_hover(
                    &flat.rows,
                    &artboard_id,
                    event.position.x,
                    event.position.y,
                    cx,
                );
            }
        }))
        .on_mouse_down_out(cx.listener(|_, _: &MouseDownEvent, _, cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            if ui.hovered_layer_id.take().is_some() {
                cx.notify();
            }
        }))
        .child(preview);

    let mut header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon("drafting-compass", 12.0, theme::MUTED))
                .child(components::mono(
                    theme::size::CHROME_SMALL + bump,
                    theme::INK,
                    doc_title(doc, &artboard.label),
                )),
        )
        .child(components::mono(
            theme::size::MONO_COUNTER + bump,
            theme::TERTIARY,
            format!(
                "{:.0}×{:.0} · fit {:.0}%",
                artboard_bounds.width,
                artboard_bounds.height,
                fit.scale * 100.0
            ),
        ));

    if pin_mode {
        header = header.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(components::icon("pin", 12.0, theme::ACCENT))
                .child(components::text(
                    theme::size::TRAY_LABEL + bump,
                    theme::ACCENT,
                    "Pin mode · click a layer",
                )),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .child(header)
        .child(interactive)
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
    let ui = cx.default_global::<DesignInspectorUiState>();
    let pin_mode = ui.pin_mode;
    if row.kind == LayerKind::Artboard {
        ui.selected_layer_id = None;
    } else {
        ui.selected_layer_id = Some(row.id.clone());
    }
    if pin_mode {
        ui.pending_pin = Some(pending_pin_for_row(row));
    }
    ui.last_status = None;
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
}
