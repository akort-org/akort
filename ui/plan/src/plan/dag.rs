//! Layered DAG layout and edge routing.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use super::{
    PLAN_CARD_H, PLAN_CARD_W, PLAN_COL_GAP, PLAN_FIT_PADDING, PLAN_MAX_ROW_SPREAD, PLAN_ROW_GAP,
};
use crate::v1;
use akort_ui_kit::layout::Rect;
use akort_ui_kit::perf::edge_curve;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct PlacedPlanNode {
    pub(super) id: String,
    pub(super) layer: usize,
    pub(super) rect: Rect,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct RoutedPlanEdge {
    pub(super) prerequisite_id: String,
    pub(super) dependent_id: String,
    pub(super) segments: Vec<[(f32, f32); 4]>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct PlanDagLayout {
    pub(super) nodes: Vec<PlacedPlanNode>,
    pub(super) edges: Vec<RoutedPlanEdge>,
    pub(super) world: Rect,
}

impl PlanDagLayout {
    /// Widens row spacing, up to a cap, so a wide shallow plan uses the height a fit would leave empty.
    pub(super) fn spread_rows(&mut self, vp_w: f32, vp_h: f32) {
        let rows_h = self.world.h - PLAN_CARD_H;
        let avail_w = vp_w - 2.0 * PLAN_FIT_PADDING;
        let avail_h = vp_h - 2.0 * PLAN_FIT_PADDING;
        if rows_h <= 0.0 || avail_w <= 0.0 || avail_h <= 0.0 {
            return;
        }
        let zoom = (avail_w / self.world.w).min(1.0);
        let spread = ((avail_h / zoom - PLAN_CARD_H) / rows_h).clamp(1.0, PLAN_MAX_ROW_SPREAD);
        let mid = self.world.y + self.world.h * 0.5;
        let place = |y: f32| mid + (y - mid) * spread;
        for node in &mut self.nodes {
            node.rect.y = place(node.rect.y + node.rect.h * 0.5) - node.rect.h * 0.5;
        }
        for point in self
            .edges
            .iter_mut()
            .flat_map(|edge| edge.segments.iter_mut().flatten())
        {
            point.1 = place(point.1);
        }
        let height = rows_h * spread + PLAN_CARD_H;
        self.world = Rect::new(self.world.x, mid - height * 0.5, self.world.w, height);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DagSlot {
    Real(String),
    Dummy { from: String, to: String },
}

impl DagSlot {
    fn sort_key(&self) -> (&str, &str, u8) {
        match self {
            Self::Real(id) => (id.as_str(), "", 0),
            Self::Dummy { from, to } => (from.as_str(), to.as_str(), 1),
        }
    }
}

pub(super) fn layout_plan_dag_from_snapshot(
    plan_nodes: &BTreeMap<String, v1::PlanNode>,
    plan_edges: &BTreeMap<String, v1::Edge>,
) -> PlanDagLayout {
    if plan_nodes.is_empty() {
        return PlanDagLayout::default();
    }

    let mut outgoing: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut incoming: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut in_degree: HashMap<&str, usize> = plan_nodes.keys().map(|k| (k.as_str(), 0)).collect();
    let mut unique_edges: Vec<(&str, &str)> = Vec::new();
    let mut seen_edges: HashSet<(&str, &str)> = HashSet::new();

    for edge in plan_edges.values() {
        let from = edge.prerequisite_id.as_str();
        let to = edge.dependent_id.as_str();
        if from == to
            || !plan_nodes.contains_key(from)
            || !plan_nodes.contains_key(to)
            || !seen_edges.insert((from, to))
        {
            continue;
        }
        outgoing.entry(from).or_default().push(to);
        incoming.entry(to).or_default().push(from);
        *in_degree.entry(to).or_insert(0) += 1;
        unique_edges.push((from, to));
    }
    unique_edges.sort_unstable();
    for list in outgoing.values_mut() {
        list.sort_unstable();
    }
    for list in incoming.values_mut() {
        list.sort_unstable();
    }

    // Longest-path topological layering (cycle-safe via Kahn's algorithm with deterministic fallback).
    let mut layer_of: HashMap<&str, usize> = HashMap::with_capacity(plan_nodes.len());
    let mut ready: Vec<&str> = in_degree
        .iter()
        .filter(|&(_, &deg)| deg == 0)
        .map(|(&id, _)| id)
        .collect();
    ready.sort_unstable();
    let mut queue: VecDeque<&str> = ready.into_iter().collect();
    for &id in &queue {
        layer_of.insert(id, 0);
    }

    let mut visited_order: Vec<&str> = Vec::with_capacity(plan_nodes.len());
    while let Some(u) = queue.pop_front() {
        visited_order.push(u);
        let u_layer = layer_of[u];
        if let Some(nexts) = outgoing.get(u) {
            for &v in nexts {
                let entry = layer_of.entry(v).or_insert(0);
                *entry = (*entry).max(u_layer + 1);
                if let Some(deg) = in_degree.get_mut(v) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.push_back(v);
                    }
                }
            }
        }
    }
    if visited_order.len() < plan_nodes.len() {
        let fallback_layer = layer_of.values().copied().max().map_or(0, |m| m + 1);
        for id in plan_nodes.keys() {
            layer_of.entry(id.as_str()).or_insert(fallback_layer);
        }
    }

    let num_layers = layer_of.values().copied().max().map_or(0, |m| m + 1);
    let mut columns: Vec<Vec<DagSlot>> = vec![Vec::new(); num_layers];
    for id in plan_nodes.keys() {
        let col = layer_of[id.as_str()];
        columns[col].push(DagSlot::Real(id.clone()));
    }
    for &(from, to) in &unique_edges {
        let c0 = layer_of[from];
        let c1 = layer_of[to];
        if c1 > c0 + 1 {
            for column in columns.iter_mut().take(c1).skip(c0 + 1) {
                column.push(DagSlot::Dummy {
                    from: from.to_owned(),
                    to: to.to_owned(),
                });
            }
        }
    }

    // Order layer 0 with higher fan-out first so primary seams anchor the top-left cleanly.
    if let Some(first) = columns.first_mut() {
        first.sort_by(|a, b| {
            let fan = |s: &DagSlot| match s {
                DagSlot::Real(id) => outgoing.get(id.as_str()).map_or(0, Vec::len),
                DagSlot::Dummy { .. } => 0,
            };
            fan(b)
                .cmp(&fan(a))
                .then_with(|| a.sort_key().cmp(&b.sort_key()))
        });
    }

    let slot_pos_map = |col: &[DagSlot]| -> HashMap<(String, Option<String>), usize> {
        col.iter()
            .enumerate()
            .map(|(i, s)| match s {
                DagSlot::Real(id) => ((id.clone(), None), i),
                DagSlot::Dummy { from, to } => ((from.clone(), Some(to.clone())), i),
            })
            .collect()
    };

    let barycenter_forward = |columns: &mut [Vec<DagSlot>]| {
        for c in 1..columns.len() {
            let prev_pos = slot_pos_map(&columns[c - 1]);
            columns[c].sort_by(|a, b| {
                let score = |slot: &DagSlot| -> f32 {
                    match slot {
                        DagSlot::Real(id) => {
                            let mut sum = 0.0f32;
                            let mut cnt = 0usize;
                            if let Some(preds) = incoming.get(id.as_str()) {
                                for &p in preds {
                                    let idx = prev_pos.get(&(p.to_owned(), None)).or_else(|| {
                                        prev_pos.get(&(p.to_owned(), Some(id.clone())))
                                    });
                                    if let Some(&r) = idx {
                                        sum += r as f32;
                                        cnt += 1;
                                    }
                                }
                            }
                            if cnt == 0 {
                                f32::INFINITY
                            } else {
                                sum / cnt as f32
                            }
                        }
                        DagSlot::Dummy { from, to } => prev_pos
                            .get(&(from.clone(), None))
                            .or_else(|| prev_pos.get(&(from.clone(), Some(to.clone()))))
                            .map_or(f32::INFINITY, |&r| r as f32),
                    }
                };
                score(a)
                    .total_cmp(&score(b))
                    .then_with(|| a.sort_key().cmp(&b.sort_key()))
            });
        }
    };

    let barycenter_backward = |columns: &mut [Vec<DagSlot>]| {
        for c in (0..columns.len().saturating_sub(1)).rev() {
            let next_pos = slot_pos_map(&columns[c + 1]);
            columns[c].sort_by(|a, b| {
                let score = |slot: &DagSlot| -> f32 {
                    match slot {
                        DagSlot::Real(id) => {
                            let mut sum = 0.0f32;
                            let mut cnt = 0usize;
                            if let Some(succs) = outgoing.get(id.as_str()) {
                                for &s in succs {
                                    let idx = next_pos.get(&(s.to_owned(), None)).or_else(|| {
                                        next_pos.get(&(id.clone(), Some(s.to_owned())))
                                    });
                                    if let Some(&r) = idx {
                                        sum += r as f32;
                                        cnt += 1;
                                    }
                                }
                            }
                            if cnt == 0 {
                                f32::INFINITY
                            } else {
                                sum / cnt as f32
                            }
                        }
                        DagSlot::Dummy { from, to } => next_pos
                            .get(&(to.clone(), None))
                            .or_else(|| next_pos.get(&(from.clone(), Some(to.clone()))))
                            .map_or(f32::INFINITY, |&r| r as f32),
                    }
                };
                score(a)
                    .total_cmp(&score(b))
                    .then_with(|| a.sort_key().cmp(&b.sort_key()))
            });
        }
    };

    barycenter_forward(&mut columns);
    barycenter_backward(&mut columns);
    barycenter_forward(&mut columns);

    let max_rows = columns.iter().map(Vec::len).max().unwrap_or(0);
    let total_h = if max_rows == 0 {
        0.0
    } else {
        max_rows as f32 * PLAN_CARD_H + (max_rows - 1) as f32 * PLAN_ROW_GAP
    };
    let col_pitch = PLAN_CARD_W + PLAN_COL_GAP;
    let row_pitch = PLAN_CARD_H + PLAN_ROW_GAP;

    let mut nodes: Vec<PlacedPlanNode> = Vec::with_capacity(plan_nodes.len());
    let mut node_rects: HashMap<&str, Rect> = HashMap::with_capacity(plan_nodes.len());
    let mut dummy_rects: HashMap<(&str, &str, usize), Rect> = HashMap::new();

    for (col, slots) in columns.iter().enumerate() {
        let count = slots.len();
        let col_h = if count == 0 {
            0.0
        } else {
            count as f32 * PLAN_CARD_H + (count - 1) as f32 * PLAN_ROW_GAP
        };
        let col_top = ((total_h - col_h) * 0.5).max(0.0).round();
        let x = col as f32 * col_pitch;
        for (row, slot) in slots.iter().enumerate() {
            let y = (col_top + row as f32 * row_pitch).round();
            let rect = Rect::new(x, y, PLAN_CARD_W, PLAN_CARD_H);
            match slot {
                DagSlot::Real(id) => {
                    if let Some((key, _)) = plan_nodes.get_key_value(id) {
                        node_rects.insert(key.as_str(), rect);
                    }
                    nodes.push(PlacedPlanNode {
                        id: id.clone(),
                        layer: col,
                        rect,
                    });
                }
                DagSlot::Dummy { from, to } => {
                    if let (Some((fk, _)), Some((tk, _))) =
                        (plan_nodes.get_key_value(from), plan_nodes.get_key_value(to))
                    {
                        dummy_rects.insert((fk.as_str(), tk.as_str(), col), rect);
                    }
                }
            }
        }
    }

    let mut edges: Vec<RoutedPlanEdge> = Vec::with_capacity(unique_edges.len());
    for &(from, to) in &unique_edges {
        let Some(&from_rect) = node_rects.get(from) else {
            continue;
        };
        let Some(&to_rect) = node_rects.get(to) else {
            continue;
        };
        let c0 = layer_of[from];
        let c1 = layer_of[to];
        let start = (from_rect.right(), from_rect.y + from_rect.h * 0.5);
        let end = (to_rect.x, to_rect.y + to_rect.h * 0.5);

        let segments = if c1 > c0 + 1 {
            // Route skip-layer edges through their reserved dummy channel so curves never cross behind cards.
            let mut segs = Vec::with_capacity(c1 - c0 + 1);
            let mut prev = start;
            for col in (c0 + 1)..c1 {
                if let Some(&slot_rect) = dummy_rects.get(&(from, to, col)) {
                    let mid_y = slot_rect.y + slot_rect.h * 0.5;
                    let left_pt = (slot_rect.x, mid_y);
                    let right_pt = (slot_rect.right(), mid_y);
                    segs.push(edge_curve(prev, left_pt));
                    segs.push([left_pt, left_pt, right_pt, right_pt]);
                    prev = right_pt;
                }
            }
            segs.push(edge_curve(prev, end));
            segs
        } else {
            vec![edge_curve(start, end)]
        };

        edges.push(RoutedPlanEdge {
            prerequisite_id: from.to_owned(),
            dependent_id: to.to_owned(),
            segments,
        });
    }

    let world = nodes.iter().fold(None::<Rect>, |acc, n| {
        Some(match acc {
            None => n.rect,
            Some(r) => {
                let x = r.x.min(n.rect.x);
                let y = r.y.min(n.rect.y);
                Rect::new(
                    x,
                    y,
                    r.right().max(n.rect.right()) - x,
                    r.bottom().max(n.rect.bottom()) - y,
                )
            }
        })
    });

    PlanDagLayout {
        nodes,
        edges,
        world: world.unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests;
