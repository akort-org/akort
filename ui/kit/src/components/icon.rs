//! Bundled Lucide icons.

use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, ElementId, Hsla, IntoElement, SharedString, Styled, Svg,
    Transformation, px, radians, svg,
};

/// Returns the `AkortAssets` path for a bundled Lucide SVG icon name.
pub fn icon_path(name: &str) -> SharedString {
    format!("icons/{name}.svg").into()
}

/// Renders a crisp monochrome Lucide SVG icon tinted with `color`.
pub fn icon(name: &'static str, size_px: f32, color: impl Into<Hsla>) -> Svg {
    svg()
        .path(icon_path(name))
        .size(px(size_px))
        .text_color(color.into())
        .flex_none()
}

pub fn running_icon(
    id: impl Into<ElementId>,
    size_px: f32,
    color: impl Into<Hsla>,
) -> impl IntoElement {
    let color = color.into();
    icon("loader", size_px, color).with_animation(
        id,
        Animation::new(Duration::from_millis(800))
            .repeat_synced()
            .with_steps(12),
        |svg, delta| {
            svg.with_transformation(Transformation::rotate(radians(
                delta * std::f32::consts::TAU,
            )))
        },
    )
}
