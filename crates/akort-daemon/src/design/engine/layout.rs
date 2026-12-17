// SPDX-License-Identifier: AGPL-3.0-only
//! Deterministic layout. Absolute children are placed in f64 from the authored offsets; row/column stacks
//! run through taffy (f32) per container with gap and padding. Rounding is disabled and fixed-size children
//! never shrink, so every layer keeps its authored box.

use serde::Serialize;
use taffy::TaffyResult;
use taffy::prelude::{
    AlignItems, AvailableSpace, Display, FlexDirection, NodeId, Size, Style, TaffyTree, length,
};

use super::DesignError;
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

/// Validates the document and lays out every artboard, surfacing any failure as a typed error.
pub fn try_inspect(doc: &Design) -> Result<Inspection, DesignError> {
    super::validate::validate(doc)?;
    Ok(Inspection {
        name: doc.name.clone(),
        artboards: doc
            .artboards
            .iter()
            .map(try_layout_artboard)
            .collect::<Result<_, _>>()?,
        tokens: doc.tokens.clone(),
        fig: doc.fig.clone(),
    })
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
    try_layout_artboard(board).unwrap_or_else(|error| {
        tracing::error!(%error, artboard = %board.id, "design layout failed");
        LayerNode {
            id: board.id.clone(),
            kind: LayerKind::Artboard,
            bounds: artboard_bounds(board),
            children: Vec::new(),
        }
    })
}

/// Lays out one artboard, surfacing any taffy failure instead of degrading the tree.
pub(super) fn try_layout_artboard(board: &Artboard) -> Result<LayerNode, DesignError> {
    let bounds = artboard_bounds(board);
    let children = compute(board, bounds).map_err(|error| DesignError::Invalid {
        at: board.id.clone(),
        reason: format!("layout failed: {error}"),
    })?;
    Ok(LayerNode {
        id: board.id.clone(),
        kind: LayerKind::Artboard,
        bounds,
        children,
    })
}

fn artboard_bounds(board: &Artboard) -> Bounds {
    Bounds {
        x: board.x,
        y: board.y,
        width: board.width,
        height: board.height,
    }
}

// Estimated glyph box: 0.6em wide per char, 1.2em line height, in integer-friendly steps.
pub(super) fn text_size(text: &str, font_size: f64) -> (f64, f64) {
    (
        text.chars().count() as f64 * font_size * 6.0 / 10.0,
        font_size * 12.0 / 10.0,
    )
}

// Taffy computes in f32; the shortest decimal of that f32 recovers the authored f64 value.
fn widen(v: f32) -> f64 {
    if v == 0.0 {
        return 0.0;
    }
    if v.fract() == 0.0 {
        return f64::from(v);
    }
    v.to_string().parse().unwrap_or_else(|_| f64::from(v))
}

fn unsigned_zero(v: f64) -> f64 {
    if v == 0.0 { 0.0 } else { v }
}

struct Shape<'a> {
    id: &'a str,
    kind: LayerKind,
    offset: (Option<f64>, Option<f64>),
    size: (f64, f64),
    container: Option<Container<'a>>,
}

#[derive(Clone, Copy)]
struct Container<'a> {
    stack: Option<Stack>,
    gap: f64,
    padding: f64,
    children: &'a [Layer],
}

fn shape(layer: &Layer) -> Shape<'_> {
    match layer {
        Layer::Frame(f) => Shape {
            id: &f.id,
            kind: LayerKind::Frame,
            offset: (f.x, f.y),
            size: (f.width, f.height),
            container: Some(Container {
                stack: f.layout,
                gap: f.gap,
                padding: f.padding,
                children: &f.children,
            }),
        },
        Layer::Rect(r) => Shape {
            id: &r.id,
            kind: LayerKind::Rect,
            offset: (r.x, r.y),
            size: (r.width, r.height),
            container: None,
        },
        Layer::Text(t) => Shape {
            id: &t.id,
            kind: LayerKind::Text,
            offset: (t.x, t.y),
            size: text_size(&t.text, t.font_size),
            container: None,
        },
        Layer::Image(i) => Shape {
            id: &i.id,
            kind: LayerKind::Image,
            offset: (i.x, i.y),
            size: (i.width, i.height),
            container: None,
        },
    }
}

// One taffy root per stack with fixed leaves, so padding never grows the container's authored box.
fn flex_offsets(
    tree: &mut TaffyTree<()>,
    stack: Stack,
    container: Container<'_>,
    size: (f64, f64),
) -> TaffyResult<Vec<(f64, f64)>> {
    let leaves = container
        .children
        .iter()
        .map(|layer| {
            let (width, height) = shape(layer).size;
            tree.new_leaf(Style {
                flex_shrink: 0.0,
                size: Size {
                    width: length(width),
                    height: length(height),
                },
                ..Style::default()
            })
        })
        .collect::<TaffyResult<Vec<NodeId>>>()?;
    let root = tree.new_with_children(
        Style {
            display: Display::Flex,
            flex_direction: match stack {
                Stack::Row => FlexDirection::Row,
                Stack::Column => FlexDirection::Column,
            },
            align_items: AlignItems::FLEX_START,
            gap: Size {
                width: length(container.gap),
                height: length(container.gap),
            },
            padding: taffy::Rect::length(container.padding),
            size: Size {
                width: length(size.0),
                height: length(size.1),
            },
            ..Style::default()
        },
        &leaves,
    )?;
    tree.compute_layout(
        root,
        Size {
            width: AvailableSpace::Definite(size.0 as f32),
            height: AvailableSpace::Definite(size.1 as f32),
        },
    )?;
    Ok(leaves
        .iter()
        .map(|leaf| {
            let location = tree.unrounded_layout(*leaf).location;
            (widen(location.x), widen(location.y))
        })
        .collect())
}

// Absolute children keep full f64 precision: their position is the parent origin plus the authored offset.
fn place(
    tree: &mut TaffyTree<()>,
    container: Container<'_>,
    origin: (f64, f64),
    size: (f64, f64),
) -> TaffyResult<Vec<LayerNode>> {
    let offsets = match container.stack {
        Some(stack) => flex_offsets(tree, stack, container, size)?,
        None => container
            .children
            .iter()
            .map(|layer| {
                let (x, y) = shape(layer).offset;
                (x.unwrap_or(0.0), y.unwrap_or(0.0))
            })
            .collect(),
    };
    container
        .children
        .iter()
        .zip(offsets)
        .map(|(layer, offset)| {
            let shape = shape(layer);
            let bounds = Bounds {
                x: unsigned_zero(origin.0 + offset.0),
                y: unsigned_zero(origin.1 + offset.1),
                width: shape.size.0,
                height: shape.size.1,
            };
            let children = match shape.container {
                Some(c) => place(tree, c, (bounds.x, bounds.y), shape.size)?,
                None => Vec::new(),
            };
            Ok(LayerNode {
                id: shape.id.to_owned(),
                kind: shape.kind,
                bounds,
                children,
            })
        })
        .collect()
}

fn compute(board: &Artboard, bounds: Bounds) -> TaffyResult<Vec<LayerNode>> {
    let mut tree = TaffyTree::<()>::new();
    tree.disable_rounding();
    place(
        &mut tree,
        Container {
            stack: board.layout,
            gap: board.gap,
            padding: board.padding,
            children: &board.children,
        },
        (bounds.x, bounds.y),
        (bounds.width, bounds.height),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::design::engine::parse_design;

    fn board(value: Value) -> LayerNode {
        let doc = parse_design(&serde_json::to_vec(&value).expect("json")).expect("valid");
        layout_artboard(&doc.artboards[0])
    }

    fn doc(board: Value) -> Value {
        json!({"schema_version": 1, "artboards": [board]})
    }

    fn rect(id: &str, w: i32, h: i32) -> Value {
        json!({"type": "rect", "id": id, "width": w, "height": h})
    }

    fn b(x: f64, y: f64, width: f64, height: f64) -> Bounds {
        Bounds {
            x,
            y,
            width,
            height,
        }
    }

    fn find<'a>(node: &'a LayerNode, id: &str) -> &'a LayerNode {
        fn go<'a>(node: &'a LayerNode, id: &str) -> Option<&'a LayerNode> {
            if node.id == id {
                return Some(node);
            }
            node.children.iter().find_map(|c| go(c, id))
        }
        go(node, id).unwrap_or_else(|| panic!("{id} missing"))
    }

    #[test]
    fn fractional_offsets_survive_layout_exactly() {
        let node = board(doc(json!({"id": "b", "width": 10, "height": 10,
            "children": [{"type": "rect", "id": "r", "x": 0.1, "y": 2.7, "width": 1.3, "height": 1}]})));
        assert_eq!(node.children[0].bounds, b(0.1, 2.7, 1.3, 1.0));
    }

    #[test]
    fn row_nested_in_column() {
        let node = board(doc(
            json!({"id": "b", "width": 200, "height": 200, "layout": "column", "gap": 4, "padding": 3,
            "children": [
                rect("top", 50, 10),
                {"type": "frame", "id": "row", "width": 100, "height": 30, "layout": "row", "gap": 2, "padding": 1,
                 "children": [rect("a", 5, 5), rect("c", 7, 9)]}
            ]}),
        ));
        assert_eq!(find(&node, "top").bounds, b(3.0, 3.0, 50.0, 10.0));
        assert_eq!(find(&node, "row").bounds, b(3.0, 17.0, 100.0, 30.0));
        assert_eq!(find(&node, "a").bounds, b(4.0, 18.0, 5.0, 5.0));
        assert_eq!(find(&node, "c").bounds, b(11.0, 18.0, 7.0, 9.0));
    }

    #[test]
    fn column_nested_in_row() {
        let node = board(doc(
            json!({"id": "b", "width": 200, "height": 200, "layout": "row", "gap": 10,
            "children": [
                rect("left", 20, 40),
                {"type": "frame", "id": "col", "width": 50, "height": 100, "layout": "column", "gap": 3, "padding": 2,
                 "children": [rect("a", 5, 5), rect("c", 7, 9)]}
            ]}),
        ));
        assert_eq!(find(&node, "col").bounds, b(30.0, 0.0, 50.0, 100.0));
        assert_eq!(find(&node, "a").bounds, b(32.0, 2.0, 5.0, 5.0));
        assert_eq!(find(&node, "c").bounds, b(32.0, 10.0, 7.0, 9.0));
    }

    #[test]
    fn absolute_frame_inside_flex_and_flex_inside_absolute() {
        let node = board(doc(
            json!({"id": "b", "width": 200, "height": 200, "layout": "row", "padding": 5,
            "children": [
                {"type": "frame", "id": "abs", "width": 60, "height": 60,
                 "children": [
                    {"type": "rect", "id": "r", "x": 7, "y": 8, "width": 4, "height": 4},
                    {"type": "frame", "id": "stack", "x": 10, "y": 20, "width": 40, "height": 30, "layout": "column", "gap": 1,
                     "children": [rect("s1", 3, 3), rect("s2", 3, 3)]}
                 ]}
            ]}),
        ));
        assert_eq!(find(&node, "abs").bounds, b(5.0, 5.0, 60.0, 60.0));
        assert_eq!(find(&node, "r").bounds, b(12.0, 13.0, 4.0, 4.0));
        assert_eq!(find(&node, "stack").bounds, b(15.0, 25.0, 40.0, 30.0));
        assert_eq!(find(&node, "s1").bounds, b(15.0, 25.0, 3.0, 3.0));
        assert_eq!(find(&node, "s2").bounds, b(15.0, 29.0, 3.0, 3.0));
    }

    #[test]
    fn negative_artboard_origin_offsets_every_layer() {
        let node = board(doc(
            json!({"id": "b", "x": -100, "y": -50, "width": 80, "height": 80, "layout": "column",
            "children": [rect("a", 10, 10), rect("c", 10, 10)]}),
        ));
        assert_eq!(node.bounds, b(-100.0, -50.0, 80.0, 80.0));
        assert_eq!(find(&node, "a").bounds, b(-100.0, -50.0, 10.0, 10.0));
        assert_eq!(find(&node, "c").bounds, b(-100.0, -40.0, 10.0, 10.0));
        let abs = board(doc(
            json!({"id": "b", "x": -10, "y": -10, "width": 5, "height": 5,
            "children": [{"type": "rect", "id": "r", "x": -2, "y": 10, "width": 1, "height": 1}]}),
        ));
        assert_eq!(find(&abs, "r").bounds, b(-12.0, 0.0, 1.0, 1.0));
        assert!(find(&abs, "r").bounds.y.is_sign_positive());
    }

    #[test]
    fn overflowing_stack_children_keep_their_size() {
        let node = board(doc(
            json!({"id": "b", "width": 50, "height": 20, "layout": "row", "gap": 5, "padding": 2,
            "children": [rect("a", 40, 30), rect("c", 40, 30), rect("d", 40, 30)]}),
        ));
        assert_eq!(find(&node, "a").bounds, b(2.0, 2.0, 40.0, 30.0));
        assert_eq!(find(&node, "c").bounds, b(47.0, 2.0, 40.0, 30.0));
        assert_eq!(find(&node, "d").bounds, b(92.0, 2.0, 40.0, 30.0));
    }

    #[test]
    fn zero_size_children_still_take_gaps() {
        let node = board(doc(
            json!({"id": "b", "width": 50, "height": 50, "layout": "column", "gap": 4,
            "children": [rect("a", 0, 0), {"type": "text", "id": "t", "text": "", "font_size": 10}, rect("c", 0, 0)]}),
        ));
        assert_eq!(find(&node, "a").bounds, b(0.0, 0.0, 0.0, 0.0));
        assert_eq!(find(&node, "t").bounds, b(0.0, 4.0, 0.0, 12.0));
        assert_eq!(find(&node, "c").bounds, b(0.0, 20.0, 0.0, 0.0));
    }

    #[test]
    fn layout_is_deterministic_across_runs() {
        let value = doc(
            json!({"id": "b", "x": 3.5, "y": -7.25, "width": 300, "height": 300, "layout": "row", "gap": 1.5, "padding": 0.5,
            "children": [
                {"type": "text", "id": "t", "text": "héllo", "font_size": 13},
                {"type": "frame", "id": "f", "width": 33.3, "height": 20, "layout": "column", "gap": 0.7,
                 "children": [{"type": "rect", "id": "a", "width": 1.1, "height": 2.2}, {"type": "rect", "id": "c", "width": 3.3, "height": 4.4}]}
            ]}),
        );
        let first = board(value.clone());
        for _ in 0..8 {
            assert_eq!(board(value.clone()), first);
        }
        assert_eq!(find(&first, "t").bounds.width, 5.0 * 13.0 * 6.0 / 10.0);
    }

    #[test]
    fn padding_never_grows_a_frames_authored_box() {
        let node = board(doc(
            json!({"id": "b", "width": 100, "height": 100, "layout": "row", "gap": 5,
            "children": [
                {"type": "frame", "id": "f", "width": 2, "height": 2, "padding": 10, "layout": "row",
                 "children": [rect("inner", 1, 1)]},
                rect("next", 3, 3)
            ]}),
        ));
        assert_eq!(find(&node, "f").bounds, b(0.0, 0.0, 2.0, 2.0));
        assert_eq!(find(&node, "next").bounds, b(7.0, 0.0, 3.0, 3.0));
        assert_eq!(find(&node, "inner").bounds, b(10.0, 10.0, 1.0, 1.0));
    }

    #[test]
    fn absolute_offsets_keep_full_f64_precision() {
        let node = board(doc(
            json!({"id": "b", "x": -100_000.0, "y": -100_000.0, "width": 10, "height": 10,
            "children": [{"type": "rect", "id": "r", "x": 100_000.003, "y": 100_000.0, "width": 1, "height": 1}]}),
        ));
        let r = find(&node, "r").bounds;
        assert!((r.x - 0.003).abs() < 1e-9, "{}", r.x);
        assert_eq!(r.y, 0.0);
        assert!(r.y.is_sign_positive());
    }

    #[test]
    fn widen_fast_path_matches_the_decimal_path() {
        for v in [0.0_f32, -0.0, 1.0, -7.0, 4096.0, 0.1, 2.7, -1.3] {
            let slow: f64 = v.to_string().parse().expect("f32 decimal");
            assert_eq!(widen(v), if slow == 0.0 { 0.0 } else { slow }, "{v}");
        }
        assert!(widen(-0.0).is_sign_positive());
    }

    #[test]
    fn try_inspect_rejects_invalid_documents_with_typed_errors() {
        let valid = json!({"schema_version": 1, "artboards": [{"id": "b", "width": 10, "height": 10,
            "children": [{"type": "text", "id": "t", "text": "ok", "font_size": 10}]}]});
        let parsed = parse_design(&serde_json::to_vec(&valid).expect("json")).expect("valid");
        assert_eq!(try_inspect(&parsed).expect("valid"), inspect(&parsed));
        let mut bad_text = parsed.clone();
        let Layer::Text(t) = &mut bad_text.artboards[0].children[0] else {
            panic!("text layer");
        };
        t.text = "a\u{FFFE}".to_owned();
        assert!(matches!(
            try_inspect(&bad_text),
            Err(DesignError::Invalid { .. })
        ));
        let mut too_many = parsed;
        too_many.artboards[0].children = (0..=crate::design::engine::MAX_LAYERS)
            .map(|i| {
                Layer::Rect(crate::design::engine::Rect {
                    id: format!("r{i}"),
                    x: None,
                    y: None,
                    width: 1.0,
                    height: 1.0,
                    fill: None,
                    radius: None,
                })
            })
            .collect();
        assert_eq!(
            try_inspect(&too_many),
            Err(DesignError::Limit {
                what: "layers",
                limit: crate::design::engine::MAX_LAYERS
            })
        );
    }
}
