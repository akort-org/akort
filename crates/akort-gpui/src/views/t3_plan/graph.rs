use crate::layout::Rect;
use crate::local_history::{HistoryPlan, HistoryPlanDecision, HistoryPlanFinding, HistoryPlanNode};
use crate::perf::edge_curve;
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PlanNodeStatus {
    Failed,
    Blocked,
    Running,
    Ready,
    Pending,
    Done,
}
impl PlanNodeStatus {
    pub const ALL: [Self; 6] = [
        Self::Failed,
        Self::Blocked,
        Self::Running,
        Self::Ready,
        Self::Pending,
        Self::Done,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Failed => "Failed",
            Self::Blocked => "Blocked",
            Self::Running => "Running",
            Self::Ready => "Ready",
            Self::Pending => "Pending",
            Self::Done => "Done",
        }
    }
    pub fn parse_raw(raw: &str) -> Self {
        match raw.to_ascii_lowercase().as_str() {
            "failed" => Self::Failed,
            "blocked" => Self::Blocked,
            "running" => Self::Running,
            "ready" => Self::Ready,
            "done" => Self::Done,
            _ => Self::Pending,
        }
    }
    pub fn priority(self) -> u8 {
        debug_assert_eq!(Self::ALL[self as usize], self);
        self as u8
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PlanNodeKind {
    Seam,
    Lane,
    Build,
    Review,
    Decision,
    Hotfix,
    Milestone,
    Step,
}
impl PlanNodeKind {
    pub const ALL: [Self; 8] = [
        Self::Seam,
        Self::Lane,
        Self::Build,
        Self::Review,
        Self::Decision,
        Self::Hotfix,
        Self::Milestone,
        Self::Step,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Seam => "Seam",
            Self::Lane => "Lane",
            Self::Build => "Build",
            Self::Review => "Review",
            Self::Decision => "Decision",
            Self::Hotfix => "Hotfix",
            Self::Milestone => "Milestone",
            Self::Step => "Step",
        }
    }
    pub fn parse(raw: &str) -> Self {
        match raw.to_ascii_lowercase().as_str() {
            "seam" => Self::Seam,
            "lane" => Self::Lane,
            "build" => Self::Build,
            "review" => Self::Review,
            "decision" => Self::Decision,
            "hotfix" => Self::Hotfix,
            "milestone" => Self::Milestone,
            _ => Self::Step,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanEdgeKind {
    Satisfied,
    Live,
    Blocked,
    Failed,
    Waiting,
    Transitive,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanFrontCounts {
    pub total: usize,
    pub running: usize,
    pub ready: usize,
    pub blocked: usize,
    pub pending: usize,
    pub done: usize,
    pub failed: usize,
    pub review_pending: usize,
    pub open_findings: usize,
    pub p0_findings: usize,
    pub pending_decisions: usize,
}
impl PlanFrontCounts {
    pub fn count_for(&self, s: PlanNodeStatus) -> usize {
        match s {
            PlanNodeStatus::Failed => self.failed,
            PlanNodeStatus::Blocked => self.blocked,
            PlanNodeStatus::Running => self.running,
            PlanNodeStatus::Ready => self.ready,
            PlanNodeStatus::Pending => self.pending,
            PlanNodeStatus::Done => self.done,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanFilter {
    pub hide_done: bool,
    pub status: Option<PlanNodeStatus>,
    pub kind: Option<PlanNodeKind>,
    pub query: String,
}
impl Default for PlanFilter {
    fn default() -> Self {
        Self {
            hide_done: true,
            status: None,
            kind: None,
            query: String::new(),
        }
    }
}
impl PlanFilter {
    pub fn is_non_default(&self) -> bool {
        self != &Self::default()
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisiblePlanEdge {
    pub prerequisite_id: String,
    pub dependent_id: String,
    pub transitive: bool,
    pub kind: PlanEdgeKind,
}
#[derive(Debug, Clone)]
pub struct FilteredPlan<'a> {
    pub plan: &'a HistoryPlan,
    pub effective_statuses: HashMap<String, PlanNodeStatus>,
    pub counts: PlanFrontCounts,
    pub present_kinds: Vec<PlanNodeKind>,
    pub visible_nodes: Vec<&'a HistoryPlanNode>,
    pub visible_ids: HashSet<String>,
    pub visible_edges: Vec<VisiblePlanEdge>,
    pub hidden_prereq_counts: HashMap<String, usize>,
    pub hidden_dep_counts: HashMap<String, usize>,
    pub prereqs_by_node: HashMap<String, Vec<String>>,
    pub deps_by_node: HashMap<String, Vec<String>>,
    pub findings_by_node: HashMap<String, Vec<&'a HistoryPlanFinding>>,
    pub decisions_by_node: HashMap<String, Vec<&'a HistoryPlanDecision>>,
}
impl<'a> FilteredPlan<'a> {
    pub fn node_by_id(&self, id: &str) -> Option<&'a HistoryPlanNode> {
        self.plan.nodes.iter().find(|n| n.id == id)
    }
}
fn edge_kind(a: PlanNodeStatus, b: PlanNodeStatus) -> PlanEdgeKind {
    match (a, b) {
        (PlanNodeStatus::Failed, _) | (_, PlanNodeStatus::Failed) => PlanEdgeKind::Failed,
        (PlanNodeStatus::Blocked, _) | (_, PlanNodeStatus::Blocked) => PlanEdgeKind::Blocked,
        (PlanNodeStatus::Done, _) => PlanEdgeKind::Satisfied,
        (PlanNodeStatus::Running, _) | (_, PlanNodeStatus::Running) => PlanEdgeKind::Live,
        _ => PlanEdgeKind::Waiting,
    }
}
pub fn build_filtered_plan<'a>(plan: &'a HistoryPlan, filter: &PlanFilter) -> FilteredPlan<'a> {
    let nodes: HashMap<&str, &HistoryPlanNode> =
        plan.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut prereqs: HashMap<String, Vec<String>> = HashMap::new();
    let mut deps: HashMap<String, Vec<String>> = HashMap::new();
    for e in &plan.edges {
        if nodes.contains_key(e.prerequisite_id.as_str())
            && nodes.contains_key(e.dependent_id.as_str())
        {
            prereqs
                .entry(e.dependent_id.clone())
                .or_default()
                .push(e.prerequisite_id.clone());
            deps.entry(e.prerequisite_id.clone())
                .or_default()
                .push(e.dependent_id.clone());
        }
    }
    for v in prereqs.values_mut().chain(deps.values_mut()) {
        v.sort();
        v.dedup();
    }
    let mut statuses = HashMap::new();
    let mut counts = PlanFrontCounts::default();
    let mut kinds = BTreeSet::new();
    for n in &plan.nodes {
        let mut s = PlanNodeStatus::parse_raw(&n.status);
        if n.status.eq_ignore_ascii_case("pending")
            && !n.review_pending
            && prereqs
                .get(&n.id)
                .into_iter()
                .flatten()
                .all(|p| nodes[p.as_str()].status.eq_ignore_ascii_case("done"))
        {
            s = PlanNodeStatus::Ready;
        }
        statuses.insert(n.id.clone(), s);
        kinds.insert(PlanNodeKind::parse(&n.kind));
        counts.total += 1;
        counts.review_pending += usize::from(n.review_pending);
        match s {
            PlanNodeStatus::Failed => counts.failed += 1,
            PlanNodeStatus::Blocked => counts.blocked += 1,
            PlanNodeStatus::Running => counts.running += 1,
            PlanNodeStatus::Ready => counts.ready += 1,
            PlanNodeStatus::Pending => counts.pending += 1,
            PlanNodeStatus::Done => counts.done += 1,
        }
    }
    let mut findings: HashMap<String, Vec<&HistoryPlanFinding>> = HashMap::new();
    for f in &plan.findings {
        if f.status.eq_ignore_ascii_case("open") || f.status.eq_ignore_ascii_case("assigned") {
            counts.open_findings += 1;
            counts.p0_findings += usize::from(f.severity.eq_ignore_ascii_case("p0"));
        }
        if let Some(id) = &f.node_id {
            findings.entry(id.clone()).or_default().push(f);
        }
    }
    let mut decisions: HashMap<String, Vec<&HistoryPlanDecision>> = HashMap::new();
    for d in &plan.decisions {
        counts.pending_decisions += usize::from(d.status.eq_ignore_ascii_case("pending"));
        decisions.entry(d.node_id.clone()).or_default().push(d);
    }
    let q = filter.query.trim().to_lowercase();
    let visible_nodes: Vec<_> = plan
        .nodes
        .iter()
        .filter(|n| {
            let s = statuses[&n.id];
            (!filter.hide_done || s != PlanNodeStatus::Done)
                && filter.status.is_none_or(|v| v == s)
                && filter
                    .kind
                    .is_none_or(|v| v == PlanNodeKind::parse(&n.kind))
                && (q.is_empty()
                    || n.id.to_lowercase().contains(&q)
                    || n.title.to_lowercase().contains(&q)
                    || n.spec
                        .as_deref()
                        .is_some_and(|v| v.to_lowercase().contains(&q))
                    || n.owned_files.iter().any(|v| v.to_lowercase().contains(&q)))
        })
        .collect();
    let visible_ids: HashSet<String> = visible_nodes.iter().map(|n| n.id.clone()).collect();
    let mut direct = BTreeSet::new();
    let mut hp = HashMap::new();
    let mut hd = HashMap::new();
    for n in &visible_nodes {
        let p = prereqs
            .get(&n.id)
            .into_iter()
            .flatten()
            .filter(|id| !visible_ids.contains(*id))
            .count();
        let d = deps
            .get(&n.id)
            .into_iter()
            .flatten()
            .filter(|id| !visible_ids.contains(*id))
            .count();
        if p > 0 {
            hp.insert(n.id.clone(), p);
        }
        if d > 0 {
            hd.insert(n.id.clone(), d);
        }
        for to in deps
            .get(&n.id)
            .into_iter()
            .flatten()
            .filter(|id| visible_ids.contains(*id))
        {
            direct.insert((n.id.clone(), to.clone()));
        }
    }
    let mut bridged = BTreeSet::new();
    for n in &visible_nodes {
        let mut seen = HashSet::new();
        let mut stack: Vec<String> = deps
            .get(&n.id)
            .into_iter()
            .flatten()
            .filter(|v| !visible_ids.contains(*v))
            .cloned()
            .collect();
        while let Some(id) = stack.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            for next in deps.get(&id).into_iter().flatten() {
                if visible_ids.contains(next) {
                    if next != &n.id && !direct.contains(&(n.id.clone(), next.clone())) {
                        bridged.insert((n.id.clone(), next.clone()));
                    }
                } else {
                    stack.push(next.clone());
                }
            }
        }
    }
    let mut visible_edges = Vec::new();
    for (a, b) in direct {
        visible_edges.push(VisiblePlanEdge {
            kind: edge_kind(statuses[&a], statuses[&b]),
            prerequisite_id: a,
            dependent_id: b,
            transitive: false,
        });
    }
    for (a, b) in bridged {
        visible_edges.push(VisiblePlanEdge {
            kind: PlanEdgeKind::Transitive,
            prerequisite_id: a,
            dependent_id: b,
            transitive: true,
        });
    }
    FilteredPlan {
        plan,
        effective_statuses: statuses,
        counts,
        present_kinds: PlanNodeKind::ALL
            .into_iter()
            .filter(|kind| kinds.contains(kind))
            .collect(),
        visible_nodes,
        visible_ids,
        visible_edges,
        hidden_prereq_counts: hp,
        hidden_dep_counts: hd,
        prereqs_by_node: prereqs,
        deps_by_node: deps,
        findings_by_node: findings,
        decisions_by_node: decisions,
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DependencyHighlight {
    pub selected: Option<String>,
    pub ancestors: HashSet<String>,
    pub descendants: HashSet<String>,
}
impl DependencyHighlight {
    pub fn is_active(&self) -> bool {
        self.selected.is_some()
    }
    pub fn is_node_related(&self, id: &str) -> bool {
        self.selected.as_deref() == Some(id)
            || self.ancestors.contains(id)
            || self.descendants.contains(id)
    }
    pub fn is_edge_related(&self, a: &str, b: &str) -> bool {
        (self.ancestors.contains(a)
            && (self.ancestors.contains(b) || self.selected.as_deref() == Some(b)))
            || (self.descendants.contains(b)
                && (self.descendants.contains(a) || self.selected.as_deref() == Some(a)))
    }
}
pub fn compute_highlight(
    filtered: &FilteredPlan<'_>,
    selected_node_id: Option<&str>,
) -> DependencyHighlight {
    let Some(id) = selected_node_id.filter(|id| filtered.visible_ids.contains(*id)) else {
        return DependencyHighlight::default();
    };
    let walk = |back: bool| {
        let mut found = HashSet::new();
        let mut stack = vec![id.to_owned()];
        while let Some(n) = stack.pop() {
            for e in &filtered.visible_edges {
                let (a, b) = if back {
                    (&e.dependent_id, &e.prerequisite_id)
                } else {
                    (&e.prerequisite_id, &e.dependent_id)
                };
                if a == &n && b != id && found.insert(b.clone()) {
                    stack.push(b.clone());
                }
            }
        }
        found
    };
    DependencyHighlight {
        selected: Some(id.to_owned()),
        ancestors: walk(true),
        descendants: walk(false),
    }
}
#[derive(Debug, Clone, PartialEq)]
pub struct PlacedDagNode {
    pub id: String,
    pub layer: usize,
    pub rect: Rect,
    pub standalone: bool,
}
#[derive(Debug, Clone, PartialEq)]
pub struct RoutedDagEdge {
    pub prerequisite_id: String,
    pub dependent_id: String,
    pub transitive: bool,
    pub kind: PlanEdgeKind,
    pub segments: Vec<[(f32, f32); 4]>,
    pub arrow_tip: (f32, f32),
}
#[derive(Debug, Clone, Default, PartialEq)]
pub struct T3PlanDagLayout {
    pub nodes: Vec<PlacedDagNode>,
    pub edges: Vec<RoutedDagEdge>,
    pub world: Rect,
    pub standalone_band_y: Option<f32>,
    pub standalone_count: usize,
}
fn layers(filtered: &FilteredPlan<'_>) -> HashMap<String, usize> {
    let mut degree: HashMap<String, usize> = filtered
        .visible_nodes
        .iter()
        .map(|n| (n.id.clone(), 0))
        .collect();
    let mut outgoing: HashMap<String, Vec<String>> = HashMap::new();
    for e in &filtered.visible_edges {
        *degree.get_mut(&e.dependent_id).unwrap() += 1;
        outgoing
            .entry(e.prerequisite_id.clone())
            .or_default()
            .push(e.dependent_id.clone());
    }
    let mut ready: BTreeSet<String> = degree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(id, _)| id.clone())
        .collect();
    let mut result = HashMap::new();
    while let Some(id) = ready.pop_first() {
        let l = *result.entry(id.clone()).or_insert(0);
        for next in outgoing.get(&id).into_iter().flatten() {
            let d = degree.get_mut(next).unwrap();
            *d -= 1;
            if *d == 0 {
                ready.insert(next.clone());
            }
            let entry = result.entry(next.clone()).or_insert(0);
            *entry = (*entry).max(l + 1);
        }
    }
    let mut remaining: Vec<_> = degree
        .iter()
        .filter(|(_, d)| **d > 0)
        .map(|(id, _)| id.clone())
        .collect();
    remaining.sort();
    let first = result.values().copied().max().unwrap_or(0) + 1;
    for (next, id) in (first..).zip(remaining) {
        result.insert(id, next);
    }
    result
}
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Slot {
    Node(String),
    Dummy(String, String),
}
pub fn layout_history_plan_dag(filtered: &FilteredPlan<'_>) -> T3PlanDagLayout {
    const W: f32 = 236.0;
    const H: f32 = 90.0;
    const X: f32 = 312.0;
    const Y: f32 = 138.0;
    const STANDALONE_BAND_GAP: f32 = 256.0;
    if filtered.visible_nodes.is_empty() {
        return T3PlanDagLayout::default();
    }
    let layer = layers(filtered);
    let mut incoming: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut outgoing: HashMap<&str, Vec<&str>> = HashMap::new();
    let nodes: HashMap<&str, &HistoryPlanNode> = filtered
        .visible_nodes
        .iter()
        .map(|n| (n.id.as_str(), *n))
        .collect();
    let mut incident = HashSet::new();
    for e in &filtered.visible_edges {
        incoming
            .entry(&e.dependent_id)
            .or_default()
            .push(&e.prerequisite_id);
        outgoing
            .entry(&e.prerequisite_id)
            .or_default()
            .push(&e.dependent_id);
        incident.insert(e.prerequisite_id.clone());
        incident.insert(e.dependent_id.clone());
    }
    let connected: Vec<_> = filtered
        .visible_nodes
        .iter()
        .copied()
        .filter(|n| incident.contains(&n.id))
        .collect();
    let mut standalone: Vec<_> = filtered
        .visible_nodes
        .iter()
        .copied()
        .filter(|n| !incident.contains(&n.id))
        .collect();
    standalone.sort_by_key(|n| {
        (
            filtered.effective_statuses[&n.id].priority(),
            n.sort_key,
            n.id.clone(),
        )
    });
    let ncols = connected
        .iter()
        .map(|n| layer[&n.id] + 1)
        .max()
        .unwrap_or(0);
    let mut cols = vec![Vec::<Slot>::new(); ncols];
    for n in &connected {
        cols[layer[&n.id]].push(Slot::Node(n.id.clone()));
    }
    for e in &filtered.visible_edges {
        let a = layer[&e.prerequisite_id];
        let b = layer[&e.dependent_id];
        if b > a + 1 {
            for col in cols.iter_mut().take(b).skip(a + 1) {
                col.push(Slot::Dummy(
                    e.prerequisite_id.clone(),
                    e.dependent_id.clone(),
                ));
            }
        }
    }
    for col in &mut cols {
        col.sort();
    }
    if let Some(first) = cols.first_mut() {
        first.sort_by(|a, b| {
            let key = |s: &Slot| match s {
                Slot::Node(id) => (
                    filtered.effective_statuses[id].priority(),
                    Reverse(outgoing.get(id.as_str()).map_or(0, Vec::len)),
                    nodes[id.as_str()].sort_key,
                ),
                Slot::Dummy(_, _) => (u8::MAX, Reverse(0), 0),
            };
            key(a).cmp(&key(b)).then_with(|| a.cmp(b))
        });
    }
    for forward in [true, false, true] {
        let order: Vec<usize> = if forward {
            (1..ncols).collect()
        } else {
            (0..ncols.saturating_sub(1)).rev().collect()
        };
        for col in order {
            let adjacent = if forward { col - 1 } else { col + 1 };
            let positions: HashMap<(&str, Option<&str>), usize> = cols[adjacent]
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    (
                        match s {
                            Slot::Node(id) => (id.as_str(), None),
                            Slot::Dummy(a, b) => (a.as_str(), Some(b.as_str())),
                        },
                        i,
                    )
                })
                .collect();
            let score = |slot: &Slot| {
                let mut sum = 0.0;
                let mut count = 0usize;
                let mut add = |from: &str, to: &str| {
                    let a = layer[from];
                    let b = layer[to];
                    if b <= a || adjacent < a || adjacent > b {
                        return;
                    }
                    let key = if adjacent == a {
                        (from, None)
                    } else if adjacent == b {
                        (to, None)
                    } else {
                        (from, Some(to))
                    };
                    if let Some(i) = positions.get(&key) {
                        sum += *i as f32;
                        count += 1;
                    }
                };
                match slot {
                    Slot::Node(id) if forward => {
                        for &from in incoming.get(id.as_str()).into_iter().flatten() {
                            add(from, id);
                        }
                    }
                    Slot::Node(id) => {
                        for &to in outgoing.get(id.as_str()).into_iter().flatten() {
                            add(id, to);
                        }
                    }
                    Slot::Dummy(from, to) => add(from, to),
                }
                if count == 0 {
                    f32::INFINITY
                } else {
                    sum / count as f32
                }
            };
            let mut ranked: Vec<_> = cols[col].iter().map(score).enumerate().collect();
            ranked.sort_by(|(a, sa), (b, sb)| {
                sa.total_cmp(sb)
                    .then_with(|| cols[col][*a].cmp(&cols[col][*b]))
            });
            let mut old: Vec<_> = std::mem::take(&mut cols[col])
                .into_iter()
                .map(Some)
                .collect();
            cols[col] = ranked
                .into_iter()
                .map(|(i, _)| old[i].take().unwrap())
                .collect();
        }
    }
    let mut out = T3PlanDagLayout::default();
    let mut rects = HashMap::new();
    let mut dummies = HashMap::new();
    for (c, col) in cols.iter().enumerate() {
        for (row, slot) in col.iter().enumerate() {
            let rect = Rect::new(c as f32 * X, row as f32 * Y, W, H);
            match slot {
                Slot::Node(id) => {
                    rects.insert(id.clone(), rect);
                    out.nodes.push(PlacedDagNode {
                        id: id.clone(),
                        layer: c,
                        rect,
                        standalone: false,
                    });
                }
                Slot::Dummy(a, b) => {
                    dummies.insert((a.clone(), b.clone(), c), rect);
                }
            }
        }
    }
    for e in &filtered.visible_edges {
        let a = rects[&e.prerequisite_id];
        let b = rects[&e.dependent_id];
        let start = (a.right(), a.y + H / 2.0);
        let end = (b.x, b.y + H / 2.0);
        let mut segments = Vec::new();
        let mut prev = start;
        let from = layer[&e.prerequisite_id];
        let to = layer[&e.dependent_id];
        if to > from + 1 {
            for c in from + 1..to {
                if let Some(r) =
                    dummies.get(&(e.prerequisite_id.clone(), e.dependent_id.clone(), c))
                {
                    let l = (r.x, r.y + H / 2.0);
                    let right = (r.right(), l.1);
                    segments.push(edge_curve(prev, l));
                    segments.push([l, l, right, right]);
                    prev = right;
                }
            }
        }
        segments.push(edge_curve(prev, end));
        out.edges.push(RoutedDagEdge {
            prerequisite_id: e.prerequisite_id.clone(),
            dependent_id: e.dependent_id.clone(),
            transitive: e.transitive,
            kind: e.kind,
            segments,
            arrow_tip: end,
        });
    }
    out.standalone_count = standalone.len();
    if !standalone.is_empty() {
        let bottom = out
            .nodes
            .iter()
            .map(|n| n.rect.bottom())
            .fold(0.0, f32::max);
        let band = if connected.is_empty() {
            0.0
        } else {
            bottom + STANDALONE_BAND_GAP - 32.0
        };
        out.standalone_band_y = Some(band);
        let top = band + 32.0;
        let grid = ncols.clamp(4, 6);
        for (i, n) in standalone.into_iter().enumerate() {
            out.nodes.push(PlacedDagNode {
                id: n.id.clone(),
                layer: i % grid,
                rect: Rect::new((i % grid) as f32 * X, top + (i / grid) as f32 * Y, W, H),
                standalone: true,
            });
        }
    }
    let width = out.nodes.iter().map(|n| n.rect.right()).fold(0.0, f32::max);
    let height = out
        .nodes
        .iter()
        .map(|n| n.rect.bottom())
        .fold(0.0, f32::max);
    out.world = Rect::new(0.0, 0.0, width, height);
    out
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanTreeRow {
    pub node_id: String,
    pub depth: usize,
    pub guides: Vec<bool>,
    pub is_last_sibling: bool,
    pub has_children: bool,
    pub collapsed: bool,
    pub hidden_descendants: usize,
    pub also_deps: Vec<String>,
    pub hidden_prereq_count: usize,
    pub status: PlanNodeStatus,
}
pub fn build_plan_tree_rows(
    filtered: &FilteredPlan<'_>,
    collapsed_nodes: &HashSet<String>,
) -> Vec<PlanTreeRow> {
    let layer = layers(filtered);
    let mut sorted = filtered.visible_nodes.clone();
    sorted.sort_by_key(|n| {
        (
            layer[&n.id],
            filtered.effective_statuses[&n.id].priority(),
            n.sort_key,
            n.id.clone(),
        )
    });
    let mut parents: HashMap<String, String> = HashMap::new();
    let mut also: HashMap<String, Vec<String>> = HashMap::new();
    for n in &sorted {
        let mut incoming: Vec<_> = filtered
            .visible_edges
            .iter()
            .filter(|e| e.dependent_id == n.id && e.prerequisite_id != n.id)
            .map(|e| e.prerequisite_id.clone())
            .collect();
        incoming.sort_by_key(|id| {
            let p = filtered.node_by_id(id).unwrap();
            (Reverse(layer[id]), p.sort_key, id.clone())
        });
        incoming.dedup();
        let mut primary = None;
        for p in &incoming {
            let mut current = Some(p.as_str());
            let mut seen = HashSet::new();
            let mut cycle = false;
            while let Some(id) = current {
                if id == n.id || !seen.insert(id.to_owned()) {
                    cycle = true;
                    break;
                }
                current = parents.get(id).map(String::as_str);
            }
            if !cycle {
                primary = Some(p.clone());
                break;
            }
        }
        if let Some(p) = primary {
            parents.insert(n.id.clone(), p.clone());
            incoming.retain(|v| v != &p);
        }
        also.insert(n.id.clone(), incoming);
    }
    let key = |id: &String| {
        let n = filtered.node_by_id(id).unwrap();
        (
            filtered.effective_statuses[id].priority(),
            n.sort_key,
            id.clone(),
        )
    };
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    let mut roots = Vec::new();
    for n in &sorted {
        if let Some(p) = parents.get(&n.id) {
            children.entry(p.clone()).or_default().push(n.id.clone());
        } else {
            roots.push(n.id.clone());
        }
    }
    roots.sort_by_key(&key);
    for list in children.values_mut() {
        list.sort_by_key(&key);
    }
    let mut rows = Vec::new();
    let mut stack: Vec<(String, usize, Vec<bool>, bool)> = roots
        .iter()
        .enumerate()
        .rev()
        .map(|(i, id)| (id.clone(), 0, Vec::new(), i + 1 == roots.len()))
        .collect();
    while let Some((id, depth, guides, last)) = stack.pop() {
        let kids = children.get(&id).cloned().unwrap_or_default();
        let collapsed = collapsed_nodes.contains(&id) && !kids.is_empty();
        let mut hidden = 0;
        if collapsed {
            let mut todo = kids.clone();
            while let Some(child) = todo.pop() {
                hidden += 1;
                todo.extend(children.get(&child).into_iter().flatten().cloned());
            }
        }
        rows.push(PlanTreeRow {
            node_id: id.clone(),
            depth,
            guides: guides.clone(),
            is_last_sibling: last,
            has_children: !kids.is_empty(),
            collapsed,
            hidden_descendants: hidden,
            also_deps: also.remove(&id).unwrap_or_default(),
            hidden_prereq_count: *filtered.hidden_prereq_counts.get(&id).unwrap_or(&0),
            status: filtered.effective_statuses[&id],
        });
        if !collapsed {
            let mut next_guides = guides;
            next_guides.push(!last);
            for (i, child) in kids.iter().enumerate().rev() {
                stack.push((
                    child.clone(),
                    depth + 1,
                    next_guides.clone(),
                    i + 1 == kids.len(),
                ));
            }
        }
    }
    rows
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_history::HistoryPlanEdge;
    #[test]
    fn large_dag_layout_is_deterministic() {
        let nodes: Vec<_> = (0..500)
            .map(|i| node(&format!("node-{i:03}"), "running"))
            .collect();
        let mut edges = Vec::new();
        for i in 3..500 {
            for delta in 1..=3 {
                edges.push(HistoryPlanEdge {
                    prerequisite_id: format!("node-{:03}", i - delta),
                    dependent_id: format!("node-{i:03}"),
                });
            }
        }
        for i in 4..13 {
            edges.push(HistoryPlanEdge {
                prerequisite_id: format!("node-{:03}", i - 4),
                dependent_id: format!("node-{i:03}"),
            });
        }
        assert_eq!(edges.len(), 1500);
        let mut p = plan(nodes, &[]);
        p.edges = edges;
        let filtered = build_filtered_plan(&p, &PlanFilter::default());
        let first = layout_history_plan_dag(&filtered);
        assert_eq!(first.nodes.len(), 500);
        assert_eq!(first.edges.len(), 1500);
        assert_eq!(first, layout_history_plan_dag(&filtered));
    }
    fn node(id: &str, status: &str) -> HistoryPlanNode {
        HistoryPlanNode {
            id: id.into(),
            title: id.into(),
            kind: "step".into(),
            status: status.into(),
            review_pending: false,
            sort_key: 0,
            revision: 0,
            thread_id: None,
            done_via: None,
            head_sha: None,
            owned_files: vec![],
            produces: vec![],
            consumes: vec![],
            spec: None,
            notes: None,
        }
    }
    fn plan(nodes: Vec<HistoryPlanNode>, edges: &[(&str, &str)]) -> HistoryPlan {
        HistoryPlan {
            id: "plan".into(),
            title: "Plan".into(),
            state: "open".into(),
            revision: 0,
            review_state: "none".into(),
            compacted_count: 0,
            truncated_nodes: false,
            nodes,
            edges: edges
                .iter()
                .map(|(a, b)| HistoryPlanEdge {
                    prerequisite_id: (*a).into(),
                    dependent_id: (*b).into(),
                })
                .collect(),
            findings: vec![],
            decisions: vec![],
        }
    }
    #[test]
    fn ready_before_filter_and_hidden_bridge() {
        let p = plan(
            vec![
                node("a", "running"),
                node("b", "done"),
                node("c", "pending"),
            ],
            &[("a", "b"), ("b", "c")],
        );
        let f = build_filtered_plan(&p, &PlanFilter::default());
        assert_eq!(f.effective_statuses["c"], PlanNodeStatus::Ready);
        assert_eq!(f.visible_edges.len(), 1);
        assert!(f.visible_edges[0].transitive);
        assert_eq!(f.hidden_prereq_counts["c"], 1);
    }
    #[test]
    fn cycles_terminate_and_tree_has_every_node() {
        let p = plan(
            vec![
                node("a", "pending"),
                node("b", "pending"),
                node("c", "pending"),
            ],
            &[("a", "b"), ("b", "c"), ("c", "a")],
        );
        let f = build_filtered_plan(&p, &PlanFilter::default());
        assert_eq!(layout_history_plan_dag(&f).nodes.len(), 3);
        assert_eq!(build_plan_tree_rows(&f, &HashSet::new()).len(), 3);
        let h = compute_highlight(&f, Some("a"));
        assert!(h.ancestors.contains("b") && h.descendants.contains("c"));
    }
    #[test]
    fn tree_collapse_and_also_deps() {
        let p = plan(
            vec![
                node("a", "running"),
                node("b", "running"),
                node("c", "running"),
                node("d", "running"),
            ],
            &[("a", "b"), ("a", "c"), ("b", "d"), ("c", "d")],
        );
        let f = build_filtered_plan(&p, &PlanFilter::default());
        let rows = build_plan_tree_rows(&f, &HashSet::new());
        assert_eq!(
            rows.iter()
                .find(|r| r.node_id == "d")
                .unwrap()
                .also_deps
                .len(),
            1
        );
        let collapsed = build_plan_tree_rows(&f, &HashSet::from(["a".into()]));
        assert_eq!(collapsed.len(), 1);
        assert_eq!(collapsed[0].hidden_descendants, 3);
        let h = compute_highlight(&f, Some("b"));
        assert!(h.ancestors.contains("a") && h.descendants.contains("d"));
    }
    #[test]
    fn standalone_grid_and_skip_layer_routing() {
        let mut ns = vec![
            node("a", "running"),
            node("b", "running"),
            node("c", "running"),
        ];
        ns.extend((0..20).map(|i| node(&format!("solo{i}"), "pending")));
        let p = plan(ns, &[("a", "b"), ("b", "c"), ("a", "c")]);
        let f = build_filtered_plan(&p, &PlanFilter::default());
        let d = layout_history_plan_dag(&f);
        assert_eq!(d.standalone_count, 20);
        let band = d.standalone_band_y.unwrap();
        let connected_bottom = d
            .nodes
            .iter()
            .filter(|n| !n.standalone)
            .map(|n| n.rect.bottom())
            .fold(0.0, f32::max);
        let standalone_top = d
            .nodes
            .iter()
            .filter(|n| n.standalone)
            .map(|n| n.rect.y)
            .fold(f32::INFINITY, f32::min);
        assert!((standalone_top - connected_bottom) * 0.1 >= 22.0);
        assert!(
            d.nodes
                .iter()
                .filter(|n| !n.standalone)
                .all(|n| n.rect.bottom() < band)
        );
        assert!(
            d.nodes
                .iter()
                .filter(|n| n.standalone)
                .map(|n| n.layer)
                .max()
                .unwrap()
                >= 3
        );
        let mid = d.nodes.iter().find(|n| n.id == "b").unwrap().rect;
        let edge = d
            .edges
            .iter()
            .find(|e| e.prerequisite_id == "a" && e.dependent_id == "c")
            .unwrap();
        assert!(edge.segments.len() > 1);
        for segment in &edge.segments {
            for i in 0..=100 {
                let t = i as f32 / 100.0;
                let u = 1.0 - t;
                let x = u * u * u * segment[0].0
                    + 3.0 * u * u * t * segment[1].0
                    + 3.0 * u * t * t * segment[2].0
                    + t * t * t * segment[3].0;
                let y = u * u * u * segment[0].1
                    + 3.0 * u * u * t * segment[1].1
                    + 3.0 * u * t * t * segment[2].1
                    + t * t * t * segment[3].1;
                assert!(!mid.contains(x, y));
            }
        }
    }
}
