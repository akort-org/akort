//! Lightbox and Before/After swipe-diff state plus GPUI renderers for chat media.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, CursorStyle, FocusHandle, Global, ImageSource,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    ObjectFit, ParentElement, Pixels, RenderImage, ScrollDelta, ScrollEvent,
    StatefulInteractiveElement, Styled, StyledImage as _, WindowId, div, img, px,
};

use akort_ui_kit::components;
use akort_ui_kit::shortcuts::DismissTopLayer;
use akort_ui_kit::theme;
use akort_ui_session::session::DesktopSession;

pub const LIGHTBOX_MIN_ZOOM: f32 = 0.25;
pub const LIGHTBOX_MAX_ZOOM: f32 = 8.0;
pub const LIGHTBOX_DEFAULT_ZOOM: f32 = 1.0;
const LIGHTBOX_ZOOM_STEP: f32 = 1.25;
const SWIPE_NUDGE_STEP: f32 = 0.05;
const DEFAULT_LIGHTBOX_STAGE_SIZE: (f32, f32) = (1024.0 - 48.0, 768.0 - 48.0 - 82.0);

#[derive(Clone)]
pub struct MediaPreviewItem {
    pub id: String,
    pub title: String,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    pub byte_size: usize,
    pub image: Option<Arc<RenderImage>>,
}

#[derive(Clone)]
pub struct LightboxState {
    pub item: MediaPreviewItem,
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
    pub dragging: bool,
    pub last_pointer: Option<(f32, f32)>,
    pub stage_size: Option<(f32, f32)>,
}

impl LightboxState {
    pub fn new(item: MediaPreviewItem) -> Self {
        Self {
            item,
            zoom: LIGHTBOX_DEFAULT_ZOOM,
            pan_x: 0.0,
            pan_y: 0.0,
            dragging: false,
            last_pointer: None,
            stage_size: None,
        }
    }

    pub fn stage_size_for_viewport(view_w: f32, view_h: f32) -> (f32, f32) {
        ((view_w - 48.0).max(1.0), (view_h - 48.0 - 82.0).max(1.0))
    }

    pub fn set_viewport_size(&mut self, view_w: f32, view_h: f32) {
        if !view_w.is_finite() || !view_h.is_finite() || view_w <= 0.0 || view_h <= 0.0 {
            return;
        }
        let stage = Self::stage_size_for_viewport(view_w, view_h);
        self.set_stage_size(stage.0, stage.1);
    }

    pub fn set_stage_size(&mut self, stage_w: f32, stage_h: f32) {
        if !stage_w.is_finite() || !stage_h.is_finite() || stage_w <= 0.0 || stage_h <= 0.0 {
            return;
        }
        self.stage_size = Some((stage_w, stage_h));
        self.pan_by(0.0, 0.0);
    }

    pub fn display_dimensions(&self, stage_w: f32, stage_h: f32) -> (f32, f32) {
        let img_w = self.item.width.max(1) as f32;
        let img_h = self.item.height.max(1) as f32;
        let zoom = Self::clamp_zoom(self.zoom);
        let fit = (stage_w / img_w).min(stage_h / img_h) * 0.92;
        ((img_w * fit * zoom).max(1.0), (img_h * fit * zoom).max(1.0))
    }

    pub fn clamp_zoom(z: f32) -> f32 {
        if z.is_nan() {
            return LIGHTBOX_DEFAULT_ZOOM;
        }
        z.clamp(LIGHTBOX_MIN_ZOOM, LIGHTBOX_MAX_ZOOM)
    }

    pub fn set_zoom(&mut self, z: f32) {
        self.zoom = Self::clamp_zoom(z);
        self.pan_by(0.0, 0.0);
    }

    pub fn zoom_in(&mut self) {
        self.set_zoom(self.zoom * LIGHTBOX_ZOOM_STEP);
    }

    pub fn zoom_out(&mut self) {
        self.set_zoom(self.zoom / LIGHTBOX_ZOOM_STEP);
    }

    pub fn zoom_by_wheel(&mut self, delta_y: f32) {
        if !delta_y.is_finite() || delta_y == 0.0 {
            return;
        }
        let factor = (delta_y * 0.0018).exp();
        if factor.is_finite() {
            self.set_zoom(self.zoom * factor);
        }
    }

    pub fn reset(&mut self) {
        self.zoom = LIGHTBOX_DEFAULT_ZOOM;
        self.pan_x = 0.0;
        self.pan_y = 0.0;
        self.dragging = false;
        self.last_pointer = None;
    }

    pub fn pan_bounds(&self) -> (f32, f32) {
        let (stage_w, stage_h) = self.stage_size.unwrap_or(DEFAULT_LIGHTBOX_STAGE_SIZE);
        let (display_w, display_h) = self.display_dimensions(stage_w, stage_h);
        let max_x = ((display_w - stage_w) * 0.5).max(0.0);
        let max_y = ((display_h - stage_h) * 0.5).max(0.0);
        (max_x, max_y)
    }

    pub fn pan_by(&mut self, dx: f32, dy: f32) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let (max_x, max_y) = self.pan_bounds();
        let next_x = self.pan_x + dx;
        let next_y = self.pan_y + dy;
        if next_x.is_finite() {
            self.pan_x = next_x.clamp(-max_x, max_x);
        }
        if next_y.is_finite() {
            self.pan_y = next_y.clamp(-max_y, max_y);
        }
    }

    pub fn begin_drag(&mut self, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        self.dragging = true;
        self.last_pointer = Some((x, y));
    }

    pub fn drag_to(&mut self, x: f32, y: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        if !self.dragging {
            return;
        }
        let Some((last_x, last_y)) = self.last_pointer else {
            self.last_pointer = Some((x, y));
            return;
        };
        self.pan_by(x - last_x, y - last_y);
        self.last_pointer = Some((x, y));
    }

    pub fn end_drag(&mut self) {
        self.dragging = false;
        self.last_pointer = None;
    }

    pub fn zoom_percent(&self) -> u32 {
        (Self::clamp_zoom(self.zoom) * 100.0).round() as u32
    }
}

#[derive(Clone)]
pub struct SwipeDiffState {
    pub before: MediaPreviewItem,
    pub after: MediaPreviewItem,
    pub split: f32,
    pub dragging: bool,
}

impl SwipeDiffState {
    pub fn new(before: MediaPreviewItem, after: MediaPreviewItem) -> Self {
        Self {
            before,
            after,
            split: 0.5,
            dragging: false,
        }
    }

    pub fn clamp_split(ratio: f32) -> f32 {
        if ratio.is_nan() {
            return 0.5;
        }
        ratio.clamp(0.0, 1.0)
    }

    pub fn set_split(&mut self, ratio: f32) {
        self.split = Self::clamp_split(ratio);
    }

    pub fn nudge(&mut self, delta: f32) {
        if !delta.is_finite() {
            return;
        }
        self.set_split(self.split + delta);
    }

    pub fn split_from_pointer(&mut self, local_x: f32, container_width: f32) {
        if !local_x.is_finite() || !container_width.is_finite() || container_width <= 0.0 {
            return;
        }
        self.set_split(local_x / container_width);
    }

    pub fn swap(&mut self) {
        std::mem::swap(&mut self.before, &mut self.after);
    }

    pub fn split_percent(&self) -> u32 {
        (Self::clamp_split(self.split) * 100.0).round() as u32
    }
}

#[derive(Default)]
pub struct WindowMediaOverlayState {
    pub lightbox: Option<LightboxState>,
    pub swipe_diff: Option<SwipeDiffState>,
    pub viewport_size: (f32, f32),
    pub stage_bounds: Option<Bounds<Pixels>>,
    focus_handle: Option<FocusHandle>,
    prior_focus: Option<FocusHandle>,
    pending_focus_restore: Option<FocusHandle>,
    needs_focus: bool,
}

#[derive(Default)]
pub struct ChatMediaOverlayState {
    pub by_window: HashMap<Option<WindowId>, WindowMediaOverlayState>,
}

impl Global for ChatMediaOverlayState {}

fn overlay_entry_mut(cx: &mut App, window_id: Option<WindowId>) -> &mut WindowMediaOverlayState {
    cx.default_global::<ChatMediaOverlayState>()
        .by_window
        .entry(window_id)
        .or_default()
}

fn save_prior_focus(
    entry: &mut WindowMediaOverlayState,
    current_focus: Option<FocusHandle>,
    overlay_handle: Option<&FocusHandle>,
) {
    if entry.prior_focus.is_none()
        && let Some(prev) = current_focus
        && overlay_handle != Some(&prev)
    {
        entry.prior_focus = Some(prev);
    }
}

pub fn open_lightbox(item: MediaPreviewItem, cx: &mut App) {
    open_lightbox_for_window(None, item, cx);
}

pub fn open_lightbox_for_window(window_id: Option<WindowId>, item: MediaPreviewItem, cx: &mut App) {
    let entry = overlay_entry_mut(cx, window_id);
    let mut lightbox = LightboxState::new(item);
    if entry.viewport_size.0 > 0.0 && entry.viewport_size.1 > 0.0 {
        lightbox.set_viewport_size(entry.viewport_size.0, entry.viewport_size.1);
    }
    entry.lightbox = Some(lightbox);
    entry.swipe_diff = None;
    entry.pending_focus_restore = None;
    entry.needs_focus = true;
}

pub fn open_lightbox_in_window(
    window_id: Option<WindowId>,
    item: MediaPreviewItem,
    window: &gpui::Window,
    cx: &mut App,
) {
    let current_focus = window.focused(cx);
    capture_viewport(window_id, window, cx);
    {
        let entry = overlay_entry_mut(cx, window_id);
        let overlay_handle = entry.focus_handle.clone();
        save_prior_focus(entry, current_focus, overlay_handle.as_ref());
    }
    open_lightbox_for_window(window_id, item, cx);
}

pub fn open_swipe_diff(before: MediaPreviewItem, after: MediaPreviewItem, cx: &mut App) {
    open_swipe_diff_for_window(None, before, after, cx);
}

pub fn open_swipe_diff_for_window(
    window_id: Option<WindowId>,
    before: MediaPreviewItem,
    after: MediaPreviewItem,
    cx: &mut App,
) {
    let entry = overlay_entry_mut(cx, window_id);
    entry.swipe_diff = Some(SwipeDiffState::new(before, after));
    entry.lightbox = None;
    entry.pending_focus_restore = None;
    entry.needs_focus = true;
}

pub fn open_swipe_diff_in_window(
    window_id: Option<WindowId>,
    before: MediaPreviewItem,
    after: MediaPreviewItem,
    window: &gpui::Window,
    cx: &mut App,
) {
    let current_focus = window.focused(cx);
    capture_viewport(window_id, window, cx);
    {
        let entry = overlay_entry_mut(cx, window_id);
        let overlay_handle = entry.focus_handle.clone();
        save_prior_focus(entry, current_focus, overlay_handle.as_ref());
    }
    open_swipe_diff_for_window(window_id, before, after, cx);
}

pub fn close_media_overlays(cx: &mut App) {
    close_media_overlays_for_window(None, cx);
}

pub fn close_media_overlays_for_window(window_id: Option<WindowId>, cx: &mut App) {
    let state = cx.default_global::<ChatMediaOverlayState>();
    if let Some(entry) = state.by_window.get_mut(&window_id) {
        entry.lightbox = None;
        entry.swipe_diff = None;
        entry.needs_focus = false;
        if let Some(prev) = entry.prior_focus.take() {
            entry.pending_focus_restore = Some(prev);
        }
    }
}

pub fn close_media_overlays_in_window(
    window_id: Option<WindowId>,
    window: &mut gpui::Window,
    cx: &mut App,
) {
    let (prior, overlay_handle) = {
        let state = cx.default_global::<ChatMediaOverlayState>();
        if let Some(entry) = state.by_window.get_mut(&window_id) {
            entry.lightbox = None;
            entry.swipe_diff = None;
            entry.needs_focus = false;
            entry.pending_focus_restore = None;
            (entry.prior_focus.take(), entry.focus_handle.clone())
        } else {
            (None, None)
        }
    };
    if let Some(prev) = prior {
        window.focus(&prev, cx);
    } else if overlay_handle.is_some_and(|handle| handle.is_focused(window)) {
        window.blur(cx);
    }
}

pub fn is_media_overlay_open(cx: &App) -> bool {
    is_media_overlay_open_for_window(None, cx)
}

pub fn is_media_overlay_open_for_window(window_id: Option<WindowId>, cx: &App) -> bool {
    cx.try_global::<ChatMediaOverlayState>()
        .and_then(|state| state.by_window.get(&window_id))
        .is_some_and(|entry| entry.lightbox.is_some() || entry.swipe_diff.is_some())
}

fn cache_viewport(window_id: Option<WindowId>, size: (f32, f32), cx: &mut App) -> bool {
    if !size.0.is_finite() || !size.1.is_finite() || size.0 <= 0.0 || size.1 <= 0.0 {
        return false;
    }
    let entry = overlay_entry_mut(cx, window_id);
    let unchanged = (entry.viewport_size.0 - size.0).abs() < 0.5
        && (entry.viewport_size.1 - size.1).abs() < 0.5;
    if let Some(lightbox) = entry.lightbox.as_mut()
        && (!unchanged || lightbox.stage_size.is_none())
    {
        lightbox.set_viewport_size(size.0, size.1);
    }
    if unchanged {
        return false;
    }
    entry.viewport_size = size;
    true
}

fn fallback_viewport(window_id: Option<WindowId>, cx: &App) -> (f32, f32) {
    if let Some((w, h)) = cx
        .try_global::<ChatMediaOverlayState>()
        .and_then(|state| state.by_window.get(&window_id))
        .map(|entry| entry.viewport_size)
        .filter(|(w, h)| w.is_finite() && h.is_finite() && *w > 0.0 && *h > 0.0)
    {
        return (w, h);
    }
    if let Some(display) = cx.primary_display() {
        let size = display.bounds().size;
        let w = f32::from(size.width);
        let h = f32::from(size.height);
        if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
            return (w.min(1440.0), h.min(900.0));
        }
    }
    (1024.0, 768.0)
}

fn format_byte_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn capture_viewport(window_id: Option<WindowId>, window: &gpui::Window, cx: &mut App) {
    let size = window.viewport_size();
    cache_viewport(
        window_id,
        (f32::from(size.width), f32::from(size.height)),
        cx,
    );
}

fn viewport_tracker(window_id: Option<WindowId>, focus_handle: FocusHandle) -> AnyElement {
    gpui::canvas(
        move |_bounds: Bounds<Pixels>, window, cx| {
            let size = window.viewport_size();
            let actual = (f32::from(size.width), f32::from(size.height));
            let changed = cache_viewport(window_id, actual, cx);
            let should_focus = cx
                .try_global::<ChatMediaOverlayState>()
                .and_then(|s| s.by_window.get(&window_id))
                .is_some_and(|entry| entry.needs_focus);
            if should_focus {
                let current_focus = window.focused(cx);
                let entry = overlay_entry_mut(cx, window_id);
                entry.needs_focus = false;
                save_prior_focus(entry, current_focus, Some(&focus_handle));
                if !focus_handle.is_focused(window) {
                    window.focus(&focus_handle, cx);
                }
            }
            if changed {
                // A notify during draw schedules no frame, so it waits until the draw is over.
                let view = window.current_view();
                cx.defer(move |cx| cx.notify(view));
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
    .into_any_element()
}

fn stage_bounds_probe(window_id: Option<WindowId>) -> AnyElement {
    gpui::canvas(
        move |bounds: Bounds<Pixels>, _window, cx| {
            overlay_entry_mut(cx, window_id).stage_bounds = Some(bounds);
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
    .into_any_element()
}

fn handle_overlay_key(
    window_id: Option<WindowId>,
    event: &KeyDownEvent,
    window: &mut gpui::Window,
    cx: &mut App,
) -> bool {
    let ks = &event.keystroke;
    if ks.key == "escape" {
        close_media_overlays_in_window(window_id, window, cx);
        return true;
    }
    let entry = overlay_entry_mut(cx, window_id);
    if let Some(lightbox) = entry.lightbox.as_mut() {
        match ks.key.as_str() {
            "+" | "=" => lightbox.zoom_in(),
            "-" => lightbox.zoom_out(),
            "0" => lightbox.reset(),
            _ => return false,
        }
        return true;
    }
    if let Some(swipe) = entry.swipe_diff.as_mut() {
        let step = if ks.modifiers.shift {
            0.01
        } else {
            SWIPE_NUDGE_STEP
        };
        match ks.key.as_str() {
            "left" => swipe.nudge(-step),
            "right" => swipe.nudge(step),
            _ => return false,
        }
        return true;
    }
    false
}

fn render_image_or_placeholder(
    item: &MediaPreviewItem,
    placeholder_label: &'static str,
    bump: f32,
) -> AnyElement {
    if let Some(image) = item.image.clone() {
        return div()
            .size_full()
            .child(
                img(ImageSource::from(image))
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element();
    }
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .child(components::icon("scan-eye", 28.0, theme::TERTIARY))
        .child(
            components::text(theme::size::CHROME + bump, theme::MUTED, placeholder_label)
                .text_center(),
        )
        .child(components::metadata(
            theme::size::TRAY_LABEL + bump,
            format!(
                "{} · {}×{} · {}",
                item.media_type,
                item.width,
                item.height,
                format_byte_size(item.byte_size)
            ),
        ))
        .into_any_element()
}

fn icon_button(
    id: &'static str,
    icon_name: &'static str,
    tooltip: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(28.0))
        .rounded(px(6.0))
        .bg(theme::PANEL)
        .border_1()
        .border_color(theme::CARD_EDGE)
        .cursor_pointer()
        .hover(|s| s.bg(theme::RAISED).border_color(theme::HOVER_EDGE))
        .tooltip(components::text_tooltip(tooltip))
        .child(components::icon(icon_name, 13.0, theme::BODY))
}

#[allow(clippy::too_many_arguments)]
fn render_lightbox(
    window_id: Option<WindowId>,
    state: &LightboxState,
    view_w: f32,
    view_h: f32,
    bump: f32,
    focus_handle: FocusHandle,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let item = state.item.clone();
    let (stage_w, stage_h) = LightboxState::stage_size_for_viewport(view_w, view_h);
    let (display_w, display_h) = state.display_dimensions(stage_w, stage_h);
    let left = (stage_w - display_w) * 0.5 + state.pan_x;
    let top = (stage_h - display_h) * 0.5 + state.pan_y;
    let dragging = state.dragging;
    let percent = state.zoom_percent();

    let stage = div()
        .id("chat-media-lightbox-stage")
        .relative()
        .flex_1()
        .w_full()
        .overflow_hidden()
        .cursor(if dragging {
            CursorStyle::ClosedHand
        } else {
            CursorStyle::OpenHand
        })
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                capture_viewport(window_id, window, cx);
                let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                    lightbox.begin_drag(x, y);
                }
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(move |_, event: &MouseMoveEvent, _, cx| {
            let active = cx
                .try_global::<ChatMediaOverlayState>()
                .and_then(|s| s.by_window.get(&window_id))
                .and_then(|w| w.lightbox.as_ref())
                .is_some_and(|l| l.dragging);
            if !active {
                return;
            }
            if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                if event.dragging() {
                    lightbox.drag_to(f32::from(event.position.x), f32::from(event.position.y));
                } else {
                    lightbox.end_drag();
                }
            }
            cx.notify();
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |_, _, _, cx| {
                if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                    lightbox.end_drag();
                }
                cx.notify();
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |_, _, _, cx| {
                if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                    lightbox.end_drag();
                }
                cx.notify();
            }),
        )
        .on_scroll(cx.listener(move |_, event: &ScrollEvent, window, cx| {
            capture_viewport(window_id, window, cx);
            let delta_y = match event.delta {
                ScrollDelta::Pixels(delta) => f32::from(delta.y),
                ScrollDelta::Lines(delta) => delta.y * 24.0,
            };
            if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                lightbox.zoom_by_wheel(delta_y);
            }
            cx.notify();
        }));

    let stage = if let Some(image) = item.image.clone() {
        stage.child(
            div()
                .absolute()
                .left(px(left))
                .top(px(top))
                .w(px(display_w))
                .h(px(display_h))
                .child(
                    img(ImageSource::from(image))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                ),
        )
    } else {
        stage.child(
            div()
                .absolute()
                .left(px(0.0))
                .top(px(0.0))
                .w(px(stage_w))
                .h(px(stage_h))
                .child(render_image_or_placeholder(
                    &item,
                    "Decoded preview unavailable",
                    bump,
                )),
        )
    };

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(48.0))
        .px(px(14.0))
        .gap(px(8.0))
        .border_b_1()
        .border_color(theme::LINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(components::icon("maximize-2", 14.0, theme::ACCENT))
                .child(
                    components::title(theme::size::CHROME + bump, item.title.clone())
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_none()
                .child(
                    components::mono(theme::size::TRAY_LABEL, theme::MUTED, format!("{percent}%"))
                        .min_w(px(42.0)),
                )
                .child(
                    icon_button("chat-media-lightbox-zoom-out", "minus", "Zoom out").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(lightbox) =
                                overlay_entry_mut(cx, window_id).lightbox.as_mut()
                            {
                                lightbox.zoom_out();
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    icon_button(
                        "chat-media-lightbox-reset",
                        "rotate-ccw",
                        "Reset zoom and pan",
                    )
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        if let Some(lightbox) = overlay_entry_mut(cx, window_id).lightbox.as_mut() {
                            lightbox.reset();
                        }
                        cx.notify();
                    })),
                )
                .child(
                    icon_button("chat-media-lightbox-zoom-in", "plus", "Zoom in").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(lightbox) =
                                overlay_entry_mut(cx, window_id).lightbox.as_mut()
                            {
                                lightbox.zoom_in();
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    icon_button("chat-media-lightbox-close", "x", "Close preview").on_click(
                        cx.listener(move |_, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            close_media_overlays_in_window(window_id, window, cx);
                            cx.notify();
                        }),
                    ),
                ),
        );

    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(34.0))
        .px(px(14.0))
        .gap(px(8.0))
        .border_t_1()
        .border_color(theme::LINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon("shield-check", 12.0, theme::ACCENT))
                .child(components::metadata(
                    theme::size::TRAY_LABEL + bump,
                    "Sanitized · default-deny preview",
                )),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(components::mono(
                    theme::size::TRAY_LABEL,
                    theme::MUTED,
                    format!("{}×{}", item.width, item.height),
                ))
                .child(components::mono(
                    theme::size::TRAY_LABEL,
                    theme::MUTED,
                    format!("{} · {}", item.media_type, format_byte_size(item.byte_size)),
                )),
        );

    let content = div()
        .id("chat-media-lightbox-content")
        .relative()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::LIP)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(viewport_tracker(window_id, focus_handle))
        .child(header)
        .child(stage)
        .child(footer);

    div()
        .id("chat-media-lightbox")
        .absolute()
        .inset_0()
        .occlude()
        .child(
            components::scrim("chat-media-lightbox-scrim", theme::SCRIM_ALPHA).on_click(
                cx.listener(move |_, _: &ClickEvent, window, cx| {
                    close_media_overlays_in_window(window_id, window, cx);
                    cx.notify();
                }),
            ),
        )
        .child(
            div()
                .absolute()
                .left(px(24.0))
                .top(px(24.0))
                .w(px((view_w - 48.0).max(200.0)))
                .h(px((view_h - 48.0).max(160.0)))
                .child(content),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_swipe_diff(
    window_id: Option<WindowId>,
    state: &SwipeDiffState,
    view_w: f32,
    view_h: f32,
    bump: f32,
    focus_handle: FocusHandle,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let before = state.before.clone();
    let after = state.after.clone();
    let split = SwipeDiffState::clamp_split(state.split);
    let percent = state.split_percent();
    let stage_w = (view_w - 48.0).max(1.0);
    let stage_h = ((view_h - 48.0) - 82.0).max(1.0);
    let clip_w = (stage_w * split).max(0.0);

    let after_layer = render_image_or_placeholder(&after, "After preview unavailable", bump);
    let before_layer = render_image_or_placeholder(&before, "Before preview unavailable", bump);

    let stage = div()
        .id("chat-media-swipe-stage")
        .relative()
        .flex_1()
        .w_full()
        .overflow_hidden()
        .cursor(CursorStyle::ResizeLeftRight)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |_, event: &MouseDownEvent, window, cx| {
                cx.stop_propagation();
                capture_viewport(window_id, window, cx);
                let (origin_x, width) = cx
                    .try_global::<ChatMediaOverlayState>()
                    .and_then(|state| state.by_window.get(&window_id))
                    .and_then(|entry| entry.stage_bounds)
                    .map_or((0.0, stage_w), |bounds| {
                        (f32::from(bounds.origin.x), f32::from(bounds.size.width))
                    });
                let local_x = f32::from(event.position.x) - origin_x;
                if let Some(swipe) = overlay_entry_mut(cx, window_id).swipe_diff.as_mut() {
                    swipe.dragging = true;
                    swipe.split_from_pointer(local_x, width);
                }
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(move |_, event: &MouseMoveEvent, _, cx| {
            let Some((dragging, origin_x, width, fallback_width)) = cx
                .try_global::<ChatMediaOverlayState>()
                .and_then(|state| state.by_window.get(&window_id))
                .and_then(|entry| {
                    entry.swipe_diff.as_ref().map(|swipe| {
                        let (origin_x, width) =
                            entry.stage_bounds.map_or((0.0, stage_w), |bounds| {
                                (f32::from(bounds.origin.x), f32::from(bounds.size.width))
                            });
                        (swipe.dragging, origin_x, width, stage_w)
                    })
                })
            else {
                return;
            };
            if !dragging {
                return;
            }
            let _ = fallback_width;
            if let Some(swipe) = overlay_entry_mut(cx, window_id).swipe_diff.as_mut() {
                if event.dragging() {
                    swipe.split_from_pointer(f32::from(event.position.x) - origin_x, width);
                } else {
                    swipe.dragging = false;
                }
            }
            cx.notify();
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(move |_, _, _, cx| {
                if let Some(swipe) = overlay_entry_mut(cx, window_id).swipe_diff.as_mut() {
                    swipe.dragging = false;
                }
                cx.notify();
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            cx.listener(move |_, _, _, cx| {
                if let Some(swipe) = overlay_entry_mut(cx, window_id).swipe_diff.as_mut() {
                    swipe.dragging = false;
                }
                cx.notify();
            }),
        )
        .child(stage_bounds_probe(window_id))
        .child(
            div()
                .absolute()
                .left(px(0.0))
                .top(px(0.0))
                .w(px(stage_w))
                .h(px(stage_h))
                .child(after_layer),
        )
        .child(
            div()
                .absolute()
                .left(px(0.0))
                .top(px(0.0))
                .w(px(clip_w))
                .h(px(stage_h))
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .left(px(0.0))
                        .top(px(0.0))
                        .w(px(stage_w))
                        .h(px(stage_h))
                        .child(before_layer),
                ),
        )
        .child(
            div()
                .absolute()
                .left(px(12.0))
                .top(px(10.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .bg(theme::PANEL.alpha(0.85))
                .child(components::metadata(
                    theme::size::TRAY_LABEL + bump,
                    "Before",
                )),
        )
        .child(
            div()
                .absolute()
                .right(px(12.0))
                .top(px(10.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(5.0))
                .bg(theme::PANEL.alpha(0.85))
                .child(components::metadata(
                    theme::size::TRAY_LABEL + bump,
                    "After",
                )),
        )
        .child(
            div()
                .absolute()
                .left(px((clip_w - 1.0).max(0.0)))
                .top(px(0.0))
                .w(px(2.0))
                .h(px(stage_h))
                .bg(theme::ACCENT),
        )
        .child(
            div()
                .absolute()
                .left(px((clip_w - 14.0).max(0.0)))
                .top(px((stage_h * 0.5 - 14.0).max(0.0)))
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.0))
                .rounded(px(14.0))
                .bg(theme::PALETTE)
                .border_1()
                .border_color(theme::ACCENT)
                .child(components::icon("arrow-left-right", 13.0, theme::ACCENT)),
        );

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(48.0))
        .px(px(14.0))
        .gap(px(8.0))
        .border_b_1()
        .border_color(theme::LINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .child(components::icon("sliders-horizontal", 14.0, theme::ACCENT))
                .child(
                    components::title(theme::size::CHROME + bump, "Before / After".to_owned())
                        .min_w_0()
                        .truncate(),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_none()
                .child(
                    components::mono(theme::size::TRAY_LABEL, theme::MUTED, format!("{percent}%"))
                        .min_w(px(42.0)),
                )
                .child(
                    icon_button("chat-media-swipe-nudge-left", "minus", "Nudge left").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(swipe) =
                                overlay_entry_mut(cx, window_id).swipe_diff.as_mut()
                            {
                                swipe.nudge(-SWIPE_NUDGE_STEP);
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    icon_button("chat-media-swipe-reset", "rotate-ccw", "Reset to 50%").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(swipe) =
                                overlay_entry_mut(cx, window_id).swipe_diff.as_mut()
                            {
                                swipe.set_split(0.5);
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    icon_button("chat-media-swipe-nudge-right", "plus", "Nudge right").on_click(
                        cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(swipe) =
                                overlay_entry_mut(cx, window_id).swipe_diff.as_mut()
                            {
                                swipe.nudge(SWIPE_NUDGE_STEP);
                            }
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    components::secondary_button("chat-media-swipe-swap", "Swap")
                        .h(px(28.0))
                        .px(px(9.0))
                        .text_size(theme::type_px(theme::size::CHROME_SMALL, bump))
                        .child(components::icon("arrow-left-right", 12.0, theme::BODY))
                        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                            if let Some(swipe) =
                                overlay_entry_mut(cx, window_id).swipe_diff.as_mut()
                            {
                                swipe.swap();
                            }
                            cx.notify();
                        })),
                )
                .child(
                    icon_button("chat-media-swipe-close", "x", "Close diff").on_click(cx.listener(
                        move |_, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            close_media_overlays_in_window(window_id, window, cx);
                            cx.notify();
                        },
                    )),
                ),
        );

    let footer = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .w_full()
        .h(px(34.0))
        .px(px(14.0))
        .gap(px(8.0))
        .border_t_1()
        .border_color(theme::LINE)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(components::icon("shield-check", 12.0, theme::ACCENT))
                .child(components::metadata(
                    theme::size::TRAY_LABEL + bump,
                    "Drag divider or use ± to compare sanitized previews",
                )),
        )
        .child(components::mono(
            theme::size::TRAY_LABEL,
            theme::MUTED,
            format!(
                "{} vs {} · {}×{}",
                before.media_type, after.media_type, after.width, after.height
            ),
        ));

    let content = div()
        .id("chat-media-swipe-content")
        .relative()
        .size_full()
        .flex()
        .flex_col()
        .bg(theme::NAV)
        .border_1()
        .border_color(theme::LIP)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(viewport_tracker(window_id, focus_handle))
        .child(header)
        .child(stage)
        .child(footer);

    div()
        .id("chat-media-swipe-diff")
        .absolute()
        .inset_0()
        .occlude()
        .child(
            components::scrim("chat-media-swipe-scrim", theme::SCRIM_ALPHA).on_click(cx.listener(
                move |_, _: &ClickEvent, window, cx| {
                    close_media_overlays_in_window(window_id, window, cx);
                    cx.notify();
                },
            )),
        )
        .child(
            div()
                .absolute()
                .left(px(24.0))
                .top(px(24.0))
                .w(px((view_w - 48.0).max(200.0)))
                .h(px((view_h - 48.0).max(160.0)))
                .child(content),
        )
        .into_any_element()
}

pub fn render_active_media_overlay(
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    render_active_media_overlay_for_window(None, bump, cx)
}

pub fn render_active_media_overlay_for_window(
    window_id: Option<WindowId>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let (lightbox, swipe_diff, focus_handle) = {
        let (lightbox, swipe_diff, existing_handle, has_pending_restore) = {
            let state = cx.try_global::<ChatMediaOverlayState>()?;
            let entry = state.by_window.get(&window_id)?;
            (
                entry.lightbox.clone(),
                entry.swipe_diff.clone(),
                entry.focus_handle.clone(),
                entry.pending_focus_restore.is_some(),
            )
        };
        if lightbox.is_none() && swipe_diff.is_none() {
            if has_pending_restore {
                return Some(
                    gpui::canvas(
                        move |_bounds: Bounds<Pixels>, window, cx| {
                            if let Some(prev) = overlay_entry_mut(cx, window_id)
                                .pending_focus_restore
                                .take()
                            {
                                window.focus(&prev, cx);
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .size(px(0.0))
                    .into_any_element(),
                );
            }
            return None;
        }
        let handle = existing_handle.unwrap_or_else(|| {
            let created = cx.focus_handle();
            if let Some(entry) = cx
                .default_global::<ChatMediaOverlayState>()
                .by_window
                .get_mut(&window_id)
            {
                entry.focus_handle = Some(created.clone());
            }
            created
        });
        (lightbox, swipe_diff, handle)
    };
    let (view_w, view_h) = fallback_viewport(window_id, cx);
    let (content, key_context) = if let Some(lightbox) = lightbox.as_ref() {
        (
            render_lightbox(
                window_id,
                lightbox,
                view_w,
                view_h,
                bump,
                focus_handle.clone(),
                cx,
            ),
            "ChatMediaLightbox",
        )
    } else {
        let swipe_diff = swipe_diff.as_ref()?;
        (
            render_swipe_diff(
                window_id,
                swipe_diff,
                view_w,
                view_h,
                bump,
                focus_handle.clone(),
                cx,
            ),
            "ChatMediaSwipeDiff",
        )
    };
    Some(
        gpui::deferred(
            gpui::anchored()
                .position(gpui::point(px(0.0), px(0.0)))
                .child(
                    div()
                        .relative()
                        .w(px(view_w))
                        .h(px(view_h))
                        .key_context(key_context)
                        .track_focus(&focus_handle)
                        .on_action(cx.listener(move |_, _: &DismissTopLayer, window, cx| {
                            close_media_overlays_in_window(window_id, window, cx);
                            cx.notify();
                        }))
                        .on_key_down(cx.listener(move |_, event: &KeyDownEvent, window, cx| {
                            if handle_overlay_key(window_id, event, window, cx) {
                                cx.stop_propagation();
                                cx.notify();
                            }
                        }))
                        .child(content),
                ),
        )
        .with_priority(10)
        .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext, size};

    fn item(id: &str, width: u32, height: u32) -> MediaPreviewItem {
        MediaPreviewItem {
            id: id.to_owned(),
            title: format!("{id}.png"),
            media_type: "image/png".to_owned(),
            width,
            height,
            byte_size: 1234,
            image: None,
        }
    }

    #[test]
    fn lightbox_zoom_pan_and_drag_are_bounded_and_nan_safe() {
        let mut lightbox = LightboxState::new(item("a", 400, 300));
        assert_eq!(lightbox.zoom_percent(), 100);
        assert_eq!(LightboxState::clamp_zoom(f32::NAN), LIGHTBOX_DEFAULT_ZOOM);
        assert_eq!(LightboxState::clamp_zoom(-5.0), LIGHTBOX_MIN_ZOOM);
        assert_eq!(LightboxState::clamp_zoom(100.0), LIGHTBOX_MAX_ZOOM);

        lightbox.zoom_in();
        assert!(lightbox.zoom > 1.0);
        lightbox.zoom_out();
        lightbox.zoom_out();
        assert!(lightbox.zoom < 1.0);
        lightbox.set_zoom(100.0);
        assert_eq!(lightbox.zoom, LIGHTBOX_MAX_ZOOM);
        assert_eq!(lightbox.zoom_percent(), 800);
        lightbox.set_zoom(f32::NAN);
        assert_eq!(lightbox.zoom, LIGHTBOX_DEFAULT_ZOOM);

        lightbox.zoom_by_wheel(120.0);
        let zoomed = lightbox.zoom;
        assert!(zoomed > 1.0);
        lightbox.zoom_by_wheel(f32::NAN);
        assert_eq!(lightbox.zoom, zoomed);
        lightbox.zoom_by_wheel(0.0);
        assert_eq!(lightbox.zoom, zoomed);

        lightbox.pan_by(10_000.0, -10_000.0);
        assert!(lightbox.pan_x.is_finite() && lightbox.pan_y.is_finite());
        let (max_x, max_y) = lightbox.pan_bounds();
        assert!(lightbox.pan_x.abs() <= max_x && lightbox.pan_y.abs() <= max_y);

        lightbox.reset();
        assert_eq!(
            (lightbox.zoom, lightbox.pan_x, lightbox.pan_y),
            (1.0, 0.0, 0.0)
        );
        assert_eq!(lightbox.pan_bounds(), (0.0, 0.0));

        lightbox.set_zoom(2.0);
        lightbox.begin_drag(100.0, 100.0);
        lightbox.drag_to(110.0, 90.0);
        assert_eq!((lightbox.pan_x, lightbox.pan_y), (10.0, -10.0));
        lightbox.drag_to(f32::NAN, 0.0);
        assert_eq!(lightbox.pan_x, 10.0);
        lightbox.end_drag();
        assert!(!lightbox.dragging);
        lightbox.drag_to(500.0, 500.0);
        assert_eq!(lightbox.pan_x, 10.0);
    }

    #[test]
    fn swipe_diff_split_clamps_nudges_swaps_and_pointer_maps() {
        let mut swipe = SwipeDiffState::new(item("before", 10, 10), item("after", 10, 10));
        assert_eq!(swipe.split, 0.5);
        assert_eq!(SwipeDiffState::clamp_split(f32::NAN), 0.5);
        swipe.set_split(2.0);
        assert_eq!(swipe.split, 1.0);
        swipe.set_split(-1.0);
        assert_eq!(swipe.split, 0.0);
        swipe.set_split(0.5);
        swipe.nudge(0.1);
        assert!((swipe.split - 0.6).abs() < 1e-5);
        swipe.nudge(f32::NAN);
        assert!((swipe.split - 0.6).abs() < 1e-5);
        swipe.split_from_pointer(250.0, 1000.0);
        assert!((swipe.split - 0.25).abs() < 1e-5);
        swipe.split_from_pointer(250.0, 0.0);
        assert!((swipe.split - 0.25).abs() < 1e-5);
        assert_eq!(swipe.split_percent(), 25);

        swipe.swap();
        assert_eq!(swipe.before.id, "after");
        assert_eq!(swipe.after.id, "before");
    }

    struct OverlayHost {
        session: gpui::Entity<akort_ui_session::session::DesktopSession>,
    }

    impl gpui::Render for OverlayHost {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            cx: &mut Context<Self>,
        ) -> impl IntoElement {
            let overlay = self
                .session
                .update(cx, |_, cx| render_active_media_overlay(0.0, cx));
            div().relative().size_full().bg(theme::BG).children(overlay)
        }
    }

    fn open_host(cx: &mut TestAppContext) -> (gpui::Entity<OverlayHost>, gpui::VisualTestContext) {
        use akort_client::shadow::atlas::ENV_LOCAL;
        use akort_client::{AkortStore, BackendMode, DeviceScope, connect};

        use akort_ui_session::session::bootstrap_store;

        let rt = Arc::new(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime"),
        );
        let (store, shadow, mission_id) = rt.block_on(async {
            let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
            let scope = DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            };
            let store = AkortStore::new(connected.client.clone(), scope);
            let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
            (store, connected.shadow, mission_id)
        });
        let session = cx.new(|cx| {
            akort_ui_session::session::DesktopSession::new(
                rt, store, shadow, "shadow", mission_id, false, cx,
            )
        });
        let (host, vcx) = cx.add_window_view(|_, _| OverlayHost { session });
        let vcx = vcx.clone();
        vcx.simulate_resize(size(px(1440.0), px(900.0)));
        vcx.run_until_parked();
        (host, vcx)
    }

    #[gpui::test]
    fn overlay_helpers_render_and_close(cx: &mut TestAppContext) {
        let (_host, mut vcx) = open_host(cx);
        assert!(!vcx.update(|_, cx| is_media_overlay_open(cx)));

        vcx.update(|_, cx| open_lightbox(item("shot", 800, 600), cx));
        assert!(vcx.update(|_, cx| is_media_overlay_open(cx)));
        vcx.run_until_parked();
        let state = vcx.update(|_, cx| {
            let lightbox = cx
                .try_global::<ChatMediaOverlayState>()
                .and_then(|s| s.by_window.get(&None))
                .and_then(|w| w.lightbox.clone())
                .expect("lightbox open");
            (lightbox.zoom, lightbox.item.id.clone())
        });
        assert_eq!(state, (1.0, "shot".to_owned()));

        vcx.update(|_, cx| open_swipe_diff(item("a", 100, 100), item("b", 100, 100), cx));
        vcx.run_until_parked();

        vcx.update(|_, cx| close_media_overlays(cx));
        assert!(!vcx.update(|_, cx| is_media_overlay_open(cx)));
        vcx.run_until_parked();
    }
}
