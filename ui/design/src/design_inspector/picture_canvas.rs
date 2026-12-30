//! Where a design picture lies on the stage, what is under the pointer and which sharpness to draw.

use akort_design_host::ArtboardPicture;

use super::loader::{DesignLoadError, PictureStep};
use super::scene::{LayerRow, PageRect};

#[cfg(test)]
mod tests;

mod state;
mod view;

pub use state::{PictureCanvasState, clear_design, retry_picture, show_design};
pub use view::{
    CanvasEvent, CanvasHandler, CanvasProps, render_picture_canvas, render_zoom_control,
};

const PREVIEW_PAD: f64 = 16.0;
const ZOOM_MIN: f64 = 0.1;
const ZOOM_MAX: f64 = 4.0;
pub(super) const ZOOM_STEP: f64 = 1.25;
const ZOOM_BELOW_FIT: f64 = 0.25;

/// How the pixels of a picture relate to its page: `pixel = (page_point - origin) * scale`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PictureMap {
    size: [f64; 2],
    scale: f64,
    /// `None` turns outlines, hit tests and pins off.
    origin: Option<[f64; 2]>,
}

impl PictureMap {
    pub fn of(picture: &ArtboardPicture) -> Result<Self, DesignLoadError> {
        let scale = f64::from(picture.scale);
        if !scale.is_finite() || scale <= 0.0 || picture.size.contains(&0) {
            return Err(DesignLoadError::Picture(format!(
                "the picture has size {:?} at scale {scale}",
                picture.size
            )));
        }
        Ok(Self {
            size: picture.size.map(f64::from),
            scale,
            origin: picture.origin.map(|origin| origin.map(f64::from)),
        })
    }

    pub fn scale(&self) -> f64 {
        self.scale
    }

    pub fn has_origin(&self) -> bool {
        self.origin.is_some()
    }

    /// The size of the picture in page units.
    pub fn page_size(&self) -> [f64; 2] {
        self.size.map(|side| side / self.scale)
    }

    pub fn page_to_pixel(&self, point: [f64; 2]) -> Option<[f64; 2]> {
        let origin = self.origin?;
        Some([0, 1].map(|axis| (point[axis] - origin[axis]) * self.scale))
    }

    pub fn pixel_to_page(&self, pixel: [f64; 2]) -> Option<[f64; 2]> {
        let origin = self.origin?;
        Some([0, 1].map(|axis| pixel[axis] / self.scale + origin[axis]))
    }

    fn holds_pixel(&self, pixel: [f64; 2]) -> bool {
        (0..2).all(|axis| pixel[axis] >= 0.0 && pixel[axis] < self.size[axis])
    }
}

/// Where the picture lies on a stage; `offset` is its upper left corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StageView {
    /// Stage units for one page unit.
    pub zoom: f64,
    pub offset: [f64; 2],
}

/// The zoom that shows everything, but never enlarges.
pub fn fitted_zoom(page_size: [f64; 2], room: [f64; 2]) -> f64 {
    let ratio = |axis: usize| (room[axis] - PREVIEW_PAD * 2.0).max(1.0) / page_size[axis].max(1.0);
    ratio(0).min(ratio(1)).clamp(0.0001, 1.0)
}

/// Keeps some of the picture in reach; one that is smaller than the stage does not pan.
pub fn clamp_pan(page_size: [f64; 2], room: [f64; 2], zoom: f64, pan: [f64; 2]) -> [f64; 2] {
    [0, 1].map(|axis| {
        let spare = page_size[axis] * zoom + PREVIEW_PAD * 2.0 - room[axis];
        let limit = (spare / 2.0).max(0.0);
        pan[axis].clamp(-limit, limit)
    })
}

/// The zoom after one step; zooming out never enlarges, however small the fitted zoom is.
pub fn stepped_zoom(from: f64, factor: f64, fitted: f64) -> f64 {
    let min = ZOOM_MIN.min(fitted * ZOOM_BELOW_FIT).min(from);
    (from * factor).clamp(min, ZOOM_MAX.max(from))
}

impl StageView {
    /// `zoom` of `None` fits the picture to the stage.
    pub fn new(page_size: [f64; 2], room: [f64; 2], zoom: Option<f64>, pan: [f64; 2]) -> Self {
        let zoom = zoom.unwrap_or_else(|| fitted_zoom(page_size, room));
        let pan = clamp_pan(page_size, room, zoom, pan);
        Self {
            zoom,
            offset: [0, 1].map(|axis| (room[axis] - page_size[axis] * zoom) / 2.0 + pan[axis]),
        }
    }

    pub fn page_to_stage(&self, map: &PictureMap, point: [f64; 2]) -> Option<[f64; 2]> {
        let pixel = map.page_to_pixel(point)?;
        Some([0, 1].map(|axis| self.offset[axis] + pixel[axis] * self.zoom / map.scale))
    }

    pub fn stage_to_page(&self, map: &PictureMap, point: [f64; 2]) -> Option<[f64; 2]> {
        map.pixel_to_page(self.stage_to_pixel(map, point))
    }

    pub fn stage_to_pixel(&self, map: &PictureMap, point: [f64; 2]) -> [f64; 2] {
        [0, 1].map(|axis| (point[axis] - self.offset[axis]) * map.scale / self.zoom)
    }

    /// Upper left corner and size on the stage.
    pub fn rect_to_stage(&self, map: &PictureMap, rect: PageRect) -> Option<[[f64; 2]; 2]> {
        let corner = self.page_to_stage(map, [rect.x, rect.y])?;
        Some([corner, [rect.width * self.zoom, rect.height * self.zoom]])
    }

    /// The page point under the pointer, only where the picture is.
    pub fn pointer_to_page(&self, map: &PictureMap, point: [f64; 2]) -> Option<[f64; 2]> {
        let pixel = self.stage_to_pixel(map, point);
        map.holds_pixel(pixel).then(|| map.pixel_to_page(pixel))?
    }
}

/// The topmost, deepest layer at a page point; `layers` are in paint order with parents first.
pub fn hit_test(layers: &[LayerRow], point: [f64; 2]) -> Option<&LayerRow> {
    layers
        .iter()
        .rfind(|layer| layer.reach.is_some_and(|reach| reach.contains(point)))
}

/// What one picture may measure in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureLimits {
    pub edge: u32,
    pub pixels: u64,
}

impl PictureLimits {
    pub fn of_engine() -> Self {
        let limits = akort_design_host::engine_config().limits;
        Self {
            edge: limits.max_render_edge,
            pixels: limits.max_render_pixels,
        }
    }

    fn allow(self, page_size: [f64; 2], step: PictureStep) -> bool {
        let [width, height] = page_size.map(|side| (side * f64::from(step.scale())).ceil());
        let edge = f64::from(self.edge);
        width <= edge && height <= edge && width * height <= self.pixels as f64
    }
}

/// The step worth drawing for `density` screen pixels per page unit, if it beats the one shown.
pub fn sharper_step(
    shown: PictureStep,
    density: f64,
    page_size: [f64; 2],
    limits: PictureLimits,
    is_refused: impl Fn(PictureStep) -> bool,
) -> Option<PictureStep> {
    const SLACK: f64 = 0.01;
    let wanted = PictureStep::ALL
        .into_iter()
        .find(|step| f64::from(step.scale()) + SLACK >= density)
        .unwrap_or(PictureStep::X4);
    PictureStep::ALL
        .into_iter()
        .rev()
        .filter(|step| *step > shown && *step <= wanted)
        .find(|step| limits.allow(page_size, *step) && !is_refused(*step))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureKey {
    /// Counts the designs shown, so that a late picture of an earlier one is not mistaken.
    pub design: u64,
    pub artboard: String,
    pub step: PictureStep,
}

/// One picture is drawn at a time; of those asked for meanwhile only the latest counts.
#[derive(Debug, Default)]
pub struct PictureQueue {
    running: Option<PictureKey>,
    next: Option<PictureKey>,
}

impl PictureQueue {
    /// The request to start now, if any.
    pub fn ask(&mut self, key: PictureKey) -> Option<PictureKey> {
        match &self.running {
            None => {
                self.running = Some(key.clone());
                Some(key)
            }
            Some(running) => {
                self.next = (*running != key).then_some(key);
                None
            }
        }
    }

    /// Ends the running request and hands out the latest waiting one, to be asked for again.
    pub fn finish(&mut self) -> Option<PictureKey> {
        self.running = None;
        self.next.take()
    }

    pub fn forget_waiting(&mut self) {
        self.next = None;
    }

    /// Whether `key` is what the queue will end with.
    pub fn ends_with(&self, key: &PictureKey) -> bool {
        self.next.as_ref().or(self.running.as_ref()) == Some(key)
    }

    pub fn is_busy(&self) -> bool {
        self.running.is_some()
    }
}
