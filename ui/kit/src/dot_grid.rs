//! The dot grid behind the Tree and the design canvas.

use gpui::{Bounds, Pixels, Window, fill, point, px, size};

use crate::perf::Camera;
use crate::theme;

pub const DOT_PITCH: f32 = 20.0;

#[doc(hidden)]
pub fn paint_dot_grid(bounds: Bounds<Pixels>, camera: Camera, window: &mut Window) {
    let step = (DOT_PITCH * camera.zoom).max(DOT_PITCH);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let ox = (-camera.pan.0 * camera.zoom).rem_euclid(step);
    let oy = (-camera.pan.1 * camera.zoom).rem_euclid(step);
    let dot_size = size(px(1.5), px(1.5));
    let mut y = oy;
    while y < h {
        let mut x = ox;
        while x < w {
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                    dot_size,
                ),
                theme::DOTS,
            ));
            x += step;
        }
        y += step;
    }
}
