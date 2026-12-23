//! `05 · Pin Block`, painted natively from the 64-unit grid in `brand/mark-accent.svg`.

use gpui::{
    Bounds, FontWeight, IntoElement, ParentElement, Path, PathBuilder, Pixels, Point, Styled,
    Window, canvas, div, point, px,
};

use crate::theme::{self, Token};

/// The mark's coordinate grid: body `8..56`, bore `20..44`, pin `28..36`, corner radius 24.
pub const GRID: f32 = 64.0;
pub const CORNER_RADIUS: f32 = 24.0;
pub const PIN: (f32, f32) = (28.0, 36.0);

/// One straight-or-arc segment of a mark outline, in grid units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Seg {
    Move(f32, f32),
    Line(f32, f32),
    /// Sweep-positive 24u arc to the point.
    Arc(f32, f32),
}

/// Upper half: `M32 8H56V32H44V20H20V24H9.373A24 24 0 0 1 32 8Z`.
pub const HALF_UPPER: [Seg; 8] = [
    Seg::Move(32.0, 8.0),
    Seg::Line(56.0, 8.0),
    Seg::Line(56.0, 32.0),
    Seg::Line(44.0, 32.0),
    Seg::Line(44.0, 20.0),
    Seg::Line(20.0, 20.0),
    Seg::Line(20.0, 24.0),
    Seg::Line(9.373, 24.0),
];

/// Lower half, the upper rotated 180°: `M32 56H8V32H20V44H44V40H54.627A24 24 0 0 1 32 56Z`.
pub const HALF_LOWER: [Seg; 8] = [
    Seg::Move(32.0, 56.0),
    Seg::Line(8.0, 56.0),
    Seg::Line(8.0, 32.0),
    Seg::Line(20.0, 32.0),
    Seg::Line(20.0, 44.0),
    Seg::Line(44.0, 44.0),
    Seg::Line(44.0, 40.0),
    Seg::Line(54.627, 40.0),
];

/// The two ink halves are never recolored; brass belongs exclusively to the square pin.
pub const HALF_COLOR: Token = theme::INK;
pub const PIN_COLOR: Token = theme::BRAND;

fn build_half(segments: &[Seg], origin: Point<Pixels>, scale: f32) -> Option<Path> {
    let at = |x: f32, y: f32| point(origin.x + px(x * scale), origin.y + px(y * scale));
    let mut builder = PathBuilder::fill();
    let mut start = None;
    for seg in segments {
        match *seg {
            Seg::Move(x, y) => {
                builder.move_to(at(x, y));
                start = Some((x, y));
            }
            Seg::Line(x, y) => builder.line_to(at(x, y)),
            Seg::Arc(x, y) => arc(&mut builder, at(x, y), scale),
        }
    }
    let (sx, sy) = start?;
    arc(&mut builder, at(sx, sy), scale);
    builder.close();
    builder.build().ok()
}

fn arc(builder: &mut PathBuilder, to: Point<Pixels>, scale: f32) {
    let r = px(CORNER_RADIUS * scale);
    builder.arc_to(point(r, r), px(0.0), false, true, to);
}

fn build_pin(origin: Point<Pixels>, scale: f32) -> Option<Path> {
    let (a, b) = PIN;
    let at = |x: f32, y: f32| point(origin.x + px(x * scale), origin.y + px(y * scale));
    let mut builder = PathBuilder::fill();
    builder.add_polygon(&[at(a, a), at(b, a), at(b, b), at(a, b)], true);
    builder.build().ok()
}

/// Paints the mark filling `bounds` (square, 64u grid).
pub fn paint_mark(bounds: Bounds<Pixels>, window: &mut Window) {
    let side = f32::from(bounds.size.width.min(bounds.size.height));
    let scale = side / GRID;
    let origin = bounds.origin;
    for half in [&HALF_UPPER[..], &HALF_LOWER[..]] {
        if let Some(path) = build_half(half, origin, scale) {
            window.paint_path(path, HALF_COLOR);
        }
    }
    if let Some(pin) = build_pin(origin, scale) {
        window.paint_path(pin, PIN_COLOR);
    }
}

/// The Pin Block mark as a `side`×`side` canvas element.
pub fn pin_block_mark(side: f32) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        |bounds, (), window, _| paint_mark(bounds, window),
    )
    .size(px(side))
}

/// Mark + "Akort" wordmark at the lockup's 260×64 proportions, scaled so the lockup is `height` tall.
pub fn pin_block_lockup(height: f32) -> impl IntoElement {
    let unit = height / GRID;
    div()
        .flex()
        .flex_row()
        .items_center()
        .h(px(height))
        .child(pin_block_mark(GRID * 0.75 * unit))
        .child(
            div()
                .ml(px(7.0 * unit))
                .font_family(theme::FONT_SANS)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(37.0 * unit))
                .text_color(theme::INK)
                .child("Akort"),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_are_180_degree_rotations() {
        for (upper, lower) in HALF_UPPER.iter().zip(HALF_LOWER.iter()) {
            let (Seg::Move(ux, uy) | Seg::Line(ux, uy) | Seg::Arc(ux, uy)) = *upper;
            let (Seg::Move(lx, ly) | Seg::Line(lx, ly) | Seg::Arc(lx, ly)) = *lower;
            assert!((ux + lx - GRID).abs() < 1e-3 && (uy + ly - GRID).abs() < 1e-3);
        }
    }

    #[test]
    fn brass_is_only_the_pin() {
        assert_eq!(HALF_COLOR, theme::INK);
        assert_eq!(PIN_COLOR.hex(), 0xE5A93B);
        assert_eq!(PIN.1 - PIN.0, 8.0);
    }
}
