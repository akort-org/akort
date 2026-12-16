// SPDX-License-Identifier: AGPL-3.0-only
//! Deterministic layout: absolute offsets plus a small row/column stack with gap and padding.

use serde::Serialize;

use super::model::{Artboard, Design, FigRef, Layer, Stack, Tokens};

/// An absolute rectangle in artboard-canvas coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LayerKind {
    Artboard,
    Frame,
    Rect,
    Text,
    Image,
}

/// One layer with its computed absolute bounds.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LayerNode {
    pub id: String,
    pub kind: LayerKind,
    pub bounds: Bounds,
    pub children: Vec<LayerNode>,
}

/// What the Design Inspector shows: the laid-out layer tree, the tokens and the optional `.fig` reference.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Inspection {
    pub name: Option<String>,
    pub artboards: Vec<LayerNode>,
    pub tokens: Tokens,
    pub fig: Option<FigRef>,
}

/// Lays out every artboard and extracts the layer tree and tokens.
pub fn inspect(doc: &Design) -> Inspection {
    Inspection {
        name: doc.name.clone(),
        artboards: doc.artboards.iter().map(layout_artboard).collect(),
        tokens: doc.tokens.clone(),
        fig: doc.fig.clone(),
    }
}

pub(super) fn layout_artboard(board: &Artboard) -> LayerNode {
    let bounds = Bounds {
        x: board.x,
        y: board.y,
        width: board.width,
        height: board.height,
    };
    LayerNode {
        id: board.id.clone(),
        kind: LayerKind::Artboard,
        bounds,
        children: layout_children(
            bounds,
            board.layout,
            board.gap,
            board.padding,
            &board.children,
        ),
    }
}

// Estimated glyph box: 0.6em wide per char, 1.2em line height, in integer-friendly steps.
fn text_size(text: &str, font_size: f64) -> (f64, f64) {
    (
        text.chars().count() as f64 * font_size * 6.0 / 10.0,
        font_size * 12.0 / 10.0,
    )
}

fn layout_children(
    parent: Bounds,
    stack: Option<Stack>,
    gap: f64,
    padding: f64,
    children: &[Layer],
) -> Vec<LayerNode> {
    let mut cursor = 0.0;
    let mut nodes = Vec::with_capacity(children.len());
    for layer in children {
        let (id, kind, offset, size) = match layer {
            Layer::Frame(f) => (&f.id, LayerKind::Frame, (f.x, f.y), (f.width, f.height)),
            Layer::Rect(r) => (&r.id, LayerKind::Rect, (r.x, r.y), (r.width, r.height)),
            Layer::Text(t) => (
                &t.id,
                LayerKind::Text,
                (t.x, t.y),
                text_size(&t.text, t.font_size),
            ),
            Layer::Image(i) => (&i.id, LayerKind::Image, (i.x, i.y), (i.width, i.height)),
        };
        let (x, y) = match stack {
            Some(Stack::Row) => (parent.x + padding + cursor, parent.y + padding),
            Some(Stack::Column) => (parent.x + padding, parent.y + padding + cursor),
            None => (
                parent.x + offset.0.unwrap_or(0.0),
                parent.y + offset.1.unwrap_or(0.0),
            ),
        };
        cursor += gap
            + if stack == Some(Stack::Row) {
                size.0
            } else {
                size.1
            };
        let bounds = Bounds {
            x,
            y,
            width: size.0,
            height: size.1,
        };
        let grandchildren = match layer {
            Layer::Frame(f) => layout_children(bounds, f.layout, f.gap, f.padding, &f.children),
            _ => Vec::new(),
        };
        nodes.push(LayerNode {
            id: id.clone(),
            kind,
            bounds,
            children: grandchildren,
        });
    }
    nodes
}
