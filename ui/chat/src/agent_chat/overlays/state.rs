//! Zoom, pan and split of an open preview.

use std::sync::Arc;

use gpui::RenderImage;

pub const LIGHTBOX_MIN_ZOOM: f32 = 0.25;
pub const LIGHTBOX_MAX_ZOOM: f32 = 8.0;
pub const LIGHTBOX_DEFAULT_ZOOM: f32 = 1.0;
const LIGHTBOX_ZOOM_STEP: f32 = 1.25;
pub(super) const SWIPE_NUDGE_STEP: f32 = 0.05;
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
