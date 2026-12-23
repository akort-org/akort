//! Pure redline and hit-test math for the design inspector.

use super::model::{Bounds, FlatLayerRow};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuideAxis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuideKind {
    Gap,
    Inset,
    Offset,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RedlineGuide {
    pub axis: GuideAxis,
    pub x1: f64,
    pub y1: f64,
    pub x2: f64,
    pub y2: f64,
    pub distance: f64,
    pub label: String,
    pub kind: GuideKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RedlineMeasurement {
    pub from_id: String,
    pub to_id: String,
    pub horizontal_gap: Option<f64>,
    pub vertical_gap: Option<f64>,
    pub top_inset: Option<f64>,
    pub right_inset: Option<f64>,
    pub bottom_inset: Option<f64>,
    pub left_inset: Option<f64>,
    pub guides: Vec<RedlineGuide>,
}

pub fn format_px(v: f64) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    format!("{v}px")
}

fn nearest_midpoint(a: [f64; 2], b: [f64; 2]) -> f64 {
    let mut best = (f64::INFINITY, 0.0);
    for av in a {
        for bv in b {
            let distance = (av - bv).abs();
            if distance < best.0 {
                best = (distance, (av + bv) / 2.0);
            }
        }
    }
    best.1
}

fn perpendicular_y(a: Bounds, b: Bounds) -> f64 {
    let lo = a.y.max(b.y);
    let hi = a.bottom().min(b.bottom());
    if lo <= hi {
        (lo + hi) / 2.0
    } else {
        nearest_midpoint([a.y, a.bottom()], [b.y, b.bottom()])
    }
}

fn perpendicular_x(a: Bounds, b: Bounds) -> f64 {
    let lo = a.x.max(b.x);
    let hi = a.right().min(b.right());
    if lo <= hi {
        (lo + hi) / 2.0
    } else {
        nearest_midpoint([a.x, a.right()], [b.x, b.right()])
    }
}

fn inset_guide(axis: GuideAxis, x1: f64, y1: f64, x2: f64, y2: f64, distance: f64) -> RedlineGuide {
    RedlineGuide {
        axis,
        x1,
        y1,
        x2,
        y2,
        distance,
        label: format_px(distance),
        kind: GuideKind::Inset,
    }
}

fn gap_guide(axis: GuideAxis, x1: f64, y1: f64, x2: f64, y2: f64, distance: f64) -> RedlineGuide {
    RedlineGuide {
        axis,
        x1,
        y1,
        x2,
        y2,
        distance,
        label: format_px(distance),
        kind: GuideKind::Gap,
    }
}

pub fn compute_redlines(selected: (&str, Bounds), target: (&str, Bounds)) -> RedlineMeasurement {
    let (from_id, selected_bounds) = selected;
    let (to_id, target_bounds) = target;
    let mut measurement = RedlineMeasurement {
        from_id: from_id.to_owned(),
        to_id: to_id.to_owned(),
        horizontal_gap: None,
        vertical_gap: None,
        top_inset: None,
        right_inset: None,
        bottom_inset: None,
        left_inset: None,
        guides: Vec::new(),
    };
    if target_bounds.contains_bounds(selected_bounds)
        || selected_bounds.contains_bounds(target_bounds)
    {
        let (outer, inner) = if target_bounds.contains_bounds(selected_bounds) {
            (target_bounds, selected_bounds)
        } else {
            (selected_bounds, target_bounds)
        };
        let top = inner.y - outer.y;
        let right = outer.right() - inner.right();
        let bottom = outer.bottom() - inner.bottom();
        let left = inner.x - outer.x;
        measurement.top_inset = Some(top);
        measurement.right_inset = Some(right);
        measurement.bottom_inset = Some(bottom);
        measurement.left_inset = Some(left);
        let mid_x = inner.center_x();
        let mid_y = inner.center_y();
        if top != 0.0 {
            measurement.guides.push(inset_guide(
                GuideAxis::Vertical,
                mid_x,
                outer.y,
                mid_x,
                inner.y,
                top,
            ));
        }
        if right != 0.0 {
            measurement.guides.push(inset_guide(
                GuideAxis::Horizontal,
                inner.right(),
                mid_y,
                outer.right(),
                mid_y,
                right,
            ));
        }
        if bottom != 0.0 {
            measurement.guides.push(inset_guide(
                GuideAxis::Vertical,
                mid_x,
                inner.bottom(),
                mid_x,
                outer.bottom(),
                bottom,
            ));
        }
        if left != 0.0 {
            measurement.guides.push(inset_guide(
                GuideAxis::Horizontal,
                outer.x,
                mid_y,
                inner.x,
                mid_y,
                left,
            ));
        }
        return measurement;
    }

    if selected_bounds.right() <= target_bounds.x {
        let gap = target_bounds.x - selected_bounds.right();
        measurement.horizontal_gap = Some(gap);
        let y = perpendicular_y(selected_bounds, target_bounds);
        measurement.guides.push(gap_guide(
            GuideAxis::Horizontal,
            selected_bounds.right(),
            y,
            target_bounds.x,
            y,
            gap,
        ));
    } else if target_bounds.right() <= selected_bounds.x {
        let gap = selected_bounds.x - target_bounds.right();
        measurement.horizontal_gap = Some(gap);
        let y = perpendicular_y(selected_bounds, target_bounds);
        measurement.guides.push(gap_guide(
            GuideAxis::Horizontal,
            target_bounds.right(),
            y,
            selected_bounds.x,
            y,
            gap,
        ));
    }

    if selected_bounds.bottom() <= target_bounds.y {
        let gap = target_bounds.y - selected_bounds.bottom();
        measurement.vertical_gap = Some(gap);
        let x = perpendicular_x(selected_bounds, target_bounds);
        measurement.guides.push(gap_guide(
            GuideAxis::Vertical,
            x,
            selected_bounds.bottom(),
            x,
            target_bounds.y,
            gap,
        ));
    } else if target_bounds.bottom() <= selected_bounds.y {
        let gap = selected_bounds.y - target_bounds.bottom();
        measurement.vertical_gap = Some(gap);
        let x = perpendicular_x(selected_bounds, target_bounds);
        measurement.guides.push(gap_guide(
            GuideAxis::Vertical,
            x,
            target_bounds.bottom(),
            x,
            selected_bounds.y,
            gap,
        ));
    }
    measurement
}

pub fn hit_test_layer<'a>(
    rows: &'a [FlatLayerRow],
    artboard_id: &str,
    x: f64,
    y: f64,
) -> Option<&'a FlatLayerRow> {
    rows.iter()
        .rev()
        .find(|row| row.artboard_id == artboard_id && row.bounds.contains(x, y))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::views::design_inspector::model::{
        LayerKind, flatten_layer_tree, parse_design_document,
    };

    fn b(x: f64, y: f64, width: f64, height: f64) -> Bounds {
        Bounds {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn format_px_normalizes_negative_zero_and_fractions() {
        assert_eq!(format_px(12.0), "12px");
        assert_eq!(format_px(12.5), "12.5px");
        assert_eq!(format_px(-0.0), "0px");
        assert_eq!(format_px(0.0), "0px");
        assert_eq!(format_px(-3.25), "-3.25px");
    }

    #[test]
    fn containment_emits_four_insets_and_nonzero_guides() {
        let outer = ("outer", b(0.0, 0.0, 100.0, 80.0));
        let inner = ("inner", b(10.0, 8.0, 60.0, 50.0));
        let m = compute_redlines(inner, outer);
        assert_eq!(m.from_id, "inner");
        assert_eq!(m.to_id, "outer");
        assert_eq!(m.top_inset, Some(8.0));
        assert_eq!(m.right_inset, Some(30.0));
        assert_eq!(m.bottom_inset, Some(22.0));
        assert_eq!(m.left_inset, Some(10.0));
        assert_eq!(m.horizontal_gap, None);
        assert_eq!(m.vertical_gap, None);
        assert_eq!(m.guides.len(), 4);
        assert!(m.guides.iter().all(|g| g.kind == GuideKind::Inset));
        let top = &m.guides[0];
        assert_eq!(top.axis, GuideAxis::Vertical);
        assert_eq!((top.x1, top.y1, top.x2, top.y2), (40.0, 0.0, 40.0, 8.0));
        assert_eq!(top.label, "8px");
        assert_eq!(top.distance, 8.0);
        let right = &m.guides[1];
        assert_eq!(right.axis, GuideAxis::Horizontal);
        assert_eq!(
            (right.x1, right.y1, right.x2, right.y2),
            (70.0, 33.0, 100.0, 33.0)
        );
        assert_eq!(right.label, "30px");

        let same = compute_redlines(outer, outer);
        assert_eq!(same.guides.len(), 0);
        assert_eq!(same.top_inset, Some(0.0));
        assert_eq!(same.left_inset, Some(0.0));

        let edge = compute_redlines(
            ("child", b(0.0, 0.0, 100.0, 40.0)),
            ("parent", b(0.0, 0.0, 100.0, 80.0)),
        );
        assert_eq!(edge.top_inset, Some(0.0));
        assert_eq!(edge.left_inset, Some(0.0));
        assert_eq!(edge.bottom_inset, Some(40.0));
        assert_eq!(edge.guides.len(), 1);
        assert_eq!(edge.guides[0].label, "40px");
    }

    #[test]
    fn separated_boxes_emit_exact_gaps_and_edge_guides() {
        let left = ("a", b(0.0, 10.0, 20.0, 30.0));
        let right = ("b", b(50.0, 20.0, 10.0, 10.0));
        let m = compute_redlines(left, right);
        assert_eq!(m.horizontal_gap, Some(30.0));
        assert_eq!(m.vertical_gap, None);
        assert_eq!(m.guides.len(), 1);
        let g = &m.guides[0];
        assert_eq!(g.kind, GuideKind::Gap);
        assert_eq!(g.axis, GuideAxis::Horizontal);
        assert_eq!((g.x1, g.y1, g.x2, g.y2), (20.0, 25.0, 50.0, 25.0));
        assert_eq!(g.label, "30px");

        let reversed = compute_redlines(right, left);
        assert_eq!(reversed.horizontal_gap, Some(30.0));
        let g = &reversed.guides[0];
        assert_eq!((g.x1, g.x2), (20.0, 50.0));

        let above = ("top", b(0.0, 0.0, 40.0, 20.0));
        let below = ("bottom", b(10.0, 28.0, 20.0, 10.0));
        let v = compute_redlines(above, below);
        assert_eq!(v.vertical_gap, Some(8.0));
        assert_eq!(v.horizontal_gap, None);
        assert_eq!(v.guides.len(), 1);
        let g = &v.guides[0];
        assert_eq!(g.axis, GuideAxis::Vertical);
        assert_eq!((g.x1, g.y1, g.x2, g.y2), (20.0, 20.0, 20.0, 28.0));
        assert_eq!(g.label, "8px");
    }

    #[test]
    fn diagonal_boxes_emit_both_gaps_with_nearest_edge_midpoints() {
        let a = ("a", b(0.0, 0.0, 10.0, 10.0));
        let b_ = ("b", b(20.0, 30.0, 10.0, 10.0));
        let m = compute_redlines(a, b_);
        assert_eq!(m.horizontal_gap, Some(10.0));
        assert_eq!(m.vertical_gap, Some(20.0));
        assert_eq!(m.guides.len(), 2);
        let horizontal = m
            .guides
            .iter()
            .find(|g| g.axis == GuideAxis::Horizontal)
            .expect("horizontal guide");
        assert_eq!((horizontal.x1, horizontal.x2), (10.0, 20.0));
        assert_eq!(horizontal.y1, 20.0);
        let vertical = m
            .guides
            .iter()
            .find(|g| g.axis == GuideAxis::Vertical)
            .expect("vertical guide");
        assert_eq!((vertical.y1, vertical.y2), (10.0, 30.0));
        assert_eq!(vertical.x1, 15.0);
    }

    #[test]
    fn overlapping_non_contained_boxes_have_no_gaps() {
        let a = ("a", b(0.0, 0.0, 50.0, 50.0));
        let b_ = ("b", b(30.0, 30.0, 50.0, 50.0));
        let m = compute_redlines(a, b_);
        assert_eq!(m.horizontal_gap, None);
        assert_eq!(m.vertical_gap, None);
        assert!(m.guides.is_empty());
        assert_eq!(m.top_inset, None);
    }

    #[test]
    fn hit_test_returns_topmost_layer_in_requested_artboard() {
        let doc = parse_design_document(
            &serde_json::to_vec(&serde_json::json!({
                "schema_version": 1,
                "artboards": [
                    {"id": "b1", "width": 100, "height": 100, "children": [
                        {"type": "rect", "id": "back", "x": 10, "y": 10, "width": 50, "height": 50},
                        {"type": "rect", "id": "front", "x": 20, "y": 20, "width": 20, "height": 20}
                    ]},
                    {"id": "b2", "x": 200, "width": 100, "height": 100, "children": [
                        {"type": "rect", "id": "other", "x": 0, "y": 0, "width": 10, "height": 10}
                    ]}
                ]
            }))
            .expect("valid"),
        )
        .expect("parsed");
        let flat = flatten_layer_tree(&doc, None, &BTreeSet::new(), 100);
        let hit = hit_test_layer(&flat.rows, "b1", 25.0, 25.0).expect("hit");
        assert_eq!(hit.id, "front");
        assert_eq!(hit.kind, LayerKind::Rect);
        let back = hit_test_layer(&flat.rows, "b1", 15.0, 15.0).expect("back hit");
        assert_eq!(back.id, "back");
        assert_eq!(
            hit_test_layer(&flat.rows, "b1", 5.0, 5.0).map(|r| r.id.as_str()),
            Some("b1")
        );
        assert_eq!(
            hit_test_layer(&flat.rows, "b2", 205.0, 5.0).map(|r| r.id.as_str()),
            Some("other")
        );
        assert_eq!(
            hit_test_layer(&flat.rows, "b2", 250.0, 5.0).map(|r| r.id.as_str()),
            Some("b2")
        );
        assert!(hit_test_layer(&flat.rows, "b1", 250.0, 5.0).is_none());
    }
}
