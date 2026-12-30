//! Where a layer lies on its page: its box, its own turned rectangle and what cuts it off.

use std::sync::Arc;

use akort_design::ir::Transform2D;

type Point = [f64; 2];

/// A rectangle in page units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl PageRect {
    pub(super) fn from_corners(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        }
    }

    pub fn middle(self) -> Point {
        [self.x + self.width / 2.0, self.y + self.height / 2.0]
    }
}

/// What a layer fills of its own rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Form {
    Rectangle,
    Ellipse,
}

/// The own form of a layer, which its transform may turn, skew or flip on the page.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerShape {
    form: Form,
    size: Point,
    /// From the layer to the page, in the order of `inverse`.
    transform: [f64; 6],
    /// From the page to the layer: `[x, y] = [a * px + b * py + c, d * px + e * py + f]`.
    inverse: [f64; 6],
}

impl LayerShape {
    /// `None` for a form without an area.
    pub(super) fn new(form: Form, transform: Transform2D, width: f32, height: f32) -> Option<Self> {
        let t = transform;
        let [a, b, c, d, e, f] = [t.m00, t.m01, t.m02, t.m10, t.m11, t.m12].map(f64::from);
        let [width, height] = [width, height].map(f64::from);
        let area = a * e - b * d;
        let is_usable = area.is_finite() && area != 0.0 && width > 0.0 && height > 0.0;
        if !is_usable || !(c + f + width + height).is_finite() {
            return None;
        }
        Some(Self {
            form,
            size: [width, height],
            transform: [a, b, c, d, e, f],
            inverse: [
                e / area,
                -b / area,
                (b * f - e * c) / area,
                -d / area,
                a / area,
                (d * c - a * f) / area,
            ],
        })
    }

    /// The right and bottom edges belong to the neighbour.
    pub fn contains(&self, [px, py]: Point) -> bool {
        let [a, b, c, d, e, f] = self.inverse;
        let (x, y) = (a * px + b * py + c, d * px + e * py + f);
        let [width, height] = self.size;
        match self.form {
            Form::Rectangle => x >= 0.0 && y >= 0.0 && x < width && y < height,
            Form::Ellipse => (x / width - 0.5).hypot(y / height - 0.5) < 0.5,
        }
    }

    /// On the page and in order around the form; an ellipse holds its outline.
    fn outline(&self) -> Vec<Point> {
        const ELLIPSE_CORNERS: usize = 48;
        let parts = match self.form {
            Form::Rectangle => vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            Form::Ellipse => (0..ELLIPSE_CORNERS)
                .map(|corner| {
                    let angle = std::f64::consts::TAU * corner as f64 / ELLIPSE_CORNERS as f64;
                    [0.5 + angle.cos() / 2.0, 0.5 + angle.sin() / 2.0]
                })
                .collect(),
        };
        let [a, b, c, d, e, f] = self.transform;
        let on_page = |[x, y]: Point| {
            let (x, y) = (x * self.size[0], y * self.size[1]);
            [a * x + b * y + c, d * x + e * y + f]
        };
        parts.into_iter().map(on_page).collect()
    }

    #[cfg(test)]
    pub fn upright(place: PageRect) -> Option<Self> {
        let transform = Transform2D {
            m02: place.x as f32,
            m12: place.y as f32,
            ..Transform2D::identity()
        };
        Self::new(
            Form::Rectangle,
            transform,
            place.width as f32,
            place.height as f32,
        )
    }
}

/// One clipping ancestor or mask and those around it.
#[derive(Debug, PartialEq)]
pub struct Clip {
    /// `None` lets nothing through.
    pub(super) shape: Option<LayerShape>,
    pub(super) outer: Option<Arc<Self>>,
}

impl Clip {
    fn chain(first: Option<&Arc<Self>>) -> impl Iterator<Item = &Self> {
        std::iter::successors(first.map(Arc::as_ref), |clip| clip.outer.as_deref())
    }

    pub(super) fn let_through(clip: Option<&Arc<Self>>, point: Point) -> bool {
        Self::chain(clip).all(|clip| {
            let shape = clip.shape.as_ref();
            shape.is_some_and(|shape| shape.contains(point))
        })
    }
}

/// The middle of what the clips leave of `shape`; `None` if that is nothing.
pub(super) fn visible_middle(shape: &LayerShape, clip: Option<&Arc<Clip>>) -> Option<Point> {
    let is_visible = |point: &Point| shape.contains(*point) && Clip::let_through(clip, *point);
    let mut left = shape.outline();
    let whole = centroid(&left);
    for clip in Clip::chain(clip) {
        left = cut(left, &clip.shape.as_ref()?.outline());
    }
    // The outline of an ellipse is a little inside it, so a sliver at its edge has only its own middle.
    centroid(&left)
        .filter(is_visible)
        .or_else(|| whole.filter(is_visible))
}

/// Twice the signed area of a triangle.
fn turn(a: Point, b: Point, c: Point) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

/// The part of a convex polygon inside the convex `window`.
fn cut(mut polygon: Vec<Point>, window: &[Point]) -> Vec<Point> {
    let side = turn(window[0], window[1], window[2]).signum();
    for index in 0..window.len() {
        let (from, to) = (window[index], window[(index + 1) % window.len()]);
        let depth = |point| turn(from, to, point) * side;
        let mut kept = Vec::with_capacity(polygon.len() + 1);
        for (at, &point) in polygon.iter().enumerate() {
            let next = polygon[(at + 1) % polygon.len()];
            let (here, there) = (depth(point), depth(next));
            if here >= 0.0 {
                kept.push(point);
            }
            if (here >= 0.0) != (there >= 0.0) {
                let share = here / (here - there);
                kept.push([0, 1].map(|axis| point[axis] + (next[axis] - point[axis]) * share));
            }
        }
        polygon = kept;
    }
    polygon
}

fn centroid(polygon: &[Point]) -> Option<Point> {
    const NOTHING: f64 = 1e-6;
    let first = *polygon.first()?;
    let (mut total, mut sum) = (0.0, [0.0; 2]);
    for pair in polygon.windows(2) {
        let area = turn(first, pair[0], pair[1]);
        total += area;
        for axis in 0..2 {
            sum[axis] += area * (first[axis] + pair[0][axis] + pair[1][axis]) / 3.0;
        }
    }
    (total.abs() > NOTHING).then(|| sum.map(|part| part / total))
}
