//! The colour that stands for a layer in its details.

use akort_design::ir::{
    BindingField, ColorRgba, NodeKind, NodeRecord, Paint, PaintKind, TextPaintSource,
    effective_binding, node_text_paint_source,
};

use super::LayerFill;

pub(super) fn layer_fill(node: &NodeRecord) -> Option<LayerFill> {
    if !matches!(node.kind, NodeKind::Text | NodeKind::TextPath) {
        return topmost_paint(node, &node.fills);
    }
    let token = |token: &str, color| LayerFill {
        label: token_label(token),
        color,
    };
    let plain = |color: ColorRgba| LayerFill {
        label: color.to_hex_string(),
        color: Some(color),
    };
    match node_text_paint_source(node) {
        TextPaintSource::Fills(paints) | TextPaintSource::FillStyle { paints, .. } => {
            topmost_paint(node, paints)
        }
        TextPaintSource::FillToken(name) | TextPaintSource::ColorToken(name) => {
            Some(token(name, None))
        }
        TextPaintSource::ColorWithToken { color, token: name } => Some(token(name, Some(color))),
        TextPaintSource::Color(color) => Some(plain(color)),
        TextPaintSource::DefaultBlack => Some(plain(ColorRgba::default())),
        TextPaintSource::StyleRef(name) => Some(LayerFill {
            label: name.to_owned(),
            color: None,
        }),
        TextPaintSource::NoFill => None,
    }
}

fn topmost_paint(node: &NodeRecord, paints: &[Paint]) -> Option<LayerFill> {
    let index = paints
        .iter()
        .rposition(|paint| paint.visible && paint.opacity > 0.0)?;
    let paint = &paints[index];
    let named = |label: &str| LayerFill {
        label: label.to_owned(),
        color: None,
    };
    Some(match &paint.kind {
        PaintKind::Solid { color, token_ref } => {
            let shown = ColorRgba {
                a: color.a * paint.opacity,
                ..*color
            };
            let bound = token_ref.as_deref().or_else(|| {
                effective_binding(&node.variable_bindings.fields, BindingField::Fill(index))
            });
            LayerFill {
                label: bound.map_or_else(|| shown.to_hex_string(), token_label),
                color: Some(shown),
            }
        }
        PaintKind::GradientLinear { .. } => named("Linear gradient"),
        PaintKind::GradientRadial { .. } => named("Radial gradient"),
        PaintKind::GradientAngular { .. } => named("Angular gradient"),
        PaintKind::GradientDiamond { .. } => named("Diamond gradient"),
        PaintKind::Image { .. } => named("Image"),
        PaintKind::Video { .. } => named("Video"),
        PaintKind::Pattern { .. } => named("Pattern"),
        PaintKind::Custom { kind, .. } => named(kind),
    })
}

fn token_label(name: &str) -> String {
    format!("${}", name.trim_start_matches('$'))
}
