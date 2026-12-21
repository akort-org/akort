//! Advisory DAG-shape validation for `plan_manage(action="validate")`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use akort_proto::v1;
use akort_proto::v1::PlanNodeKind;
use serde_json::{Value, json};

use crate::authz;
use crate::error::{Rejection, invalid, issue};
use crate::state::DaemonState;

pub const MAX_LANE_FILES: usize = 8;
pub const MAX_LANE_TOP_LEVEL_MODULES: usize = 2;
pub const MAX_WIREUP_LANE_FILES: usize = 4;
pub const MIN_WIREUP_FANIN_LANES: usize = 2;
pub const HUB_FILE_NAMES: &[&str] = &["lib.rs", "daemon.rs", "server.rs", "Cargo.toml", "shell.rs"];
pub const MAX_VALIDATE_NODES: usize = 250;
pub const MAX_VALIDATE_DEPS_PER_NODE: usize = 64;
/// Tight incident-edge visit cap before dedup/live-endpoint filtering (a 250-node, 64-dep DAG visits
/// each internal edge at most twice — once per endpoint — so 250 * 64 * 2 bounds compacted boundary edges too).
pub const MAX_VALIDATE_INCIDENT_EDGE_VISITS: usize =
    MAX_VALIDATE_NODES * MAX_VALIDATE_DEPS_PER_NODE * 2;
pub const MAX_VALIDATE_PATH_BYTES: usize = 120;
pub const MAX_VALIDATE_DIAGNOSTICS: usize = 200;
/// Strictly below `mcp::tools::SPILL_THRESHOLD_BYTES` (32 KiB) so read-only validation never spills to the ledger.
pub const MAX_VALIDATE_RESPONSE_BYTES: usize = 31 * 1024;
pub const MAX_VALIDATE_OWNERSHIP_ENTRIES: usize = 4_000;
pub const MAX_VALIDATE_OWNERSHIP_BYTES: usize = 480_000;
pub const MAX_VALIDATE_NODE_ID_BYTES: usize = MAX_VALIDATE_NODES * MAX_VALIDATE_PATH_BYTES;
pub const MAX_VALIDATE_CONTRACT_BYTES: usize = 256 * 1024;

const REQUIRED_PREFIX: &str = "contract:";
const VERSION_SEPARATOR: &str = "@>=";
const RESPONSE_ENVELOPE_RESERVE_BYTES: usize = 512;

pub(crate) fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn suffix_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }
    let mut start = input.len() - max_bytes;
    while start < input.len() && !input.is_char_boundary(start) {
        start += 1;
    }
    &input[start..]
}

fn top_level_module(raw: &str) -> String {
    let bounded = truncate_utf8(raw, MAX_VALIDATE_PATH_BYTES);
    let segments: Vec<&str> = bounded.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        [] => ".".to_owned(),
        [_] => ".".to_owned(),
        [container, pkg, ..]
            if matches!(*container, "crates" | "apps" | "packages" | "services")
                && !pkg.is_empty()
                && (segments.len() >= 3 || bounded.ends_with('/')) =>
        {
            format!("{container}/{pkg}")
        }
        ["src", rest, ..] => {
            if !rest.is_empty() && (segments.len() >= 3 || bounded.ends_with('/')) {
                format!("src/{rest}")
            } else {
                "src".to_owned()
            }
        }
        [dir, ..] => (*dir).to_owned(),
    }
}

fn is_broad_directory_grant(raw: &str) -> bool {
    if !raw.ends_with('/') {
        return false;
    }
    let bounded = truncate_utf8(raw, MAX_VALIDATE_PATH_BYTES);
    let segments: Vec<&str> = bounded.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        [] | [_] => true,
        [container, _] if matches!(*container, "crates" | "apps" | "packages" | "services") => true,
        _ => false,
    }
}

fn bounded_basename(raw: &str) -> &str {
    let suffix = suffix_utf8(raw, MAX_VALIDATE_PATH_BYTES);
    suffix
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
}

fn valid_contract_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(VERSION_SEPARATOR)
        && !name.contains('@')
        && !name.chars().any(char::is_whitespace)
}

fn parse_contract_requirement(required_output: &str) -> Option<(&str, u64)> {
    let rest = required_output.strip_prefix(REQUIRED_PREFIX)?;
    let (name, minimum) = match rest.split_once(VERSION_SEPARATOR) {
        Some((name, version)) => (name, version.parse::<u64>().ok()?),
        None => (rest, 1),
    };
    valid_contract_name(name).then_some((name, minimum))
}

struct Diagnostics {
    items: Vec<Value>,
    total: usize,
    bytes: usize,
    max_bytes: usize,
    saturated: bool,
}

impl Diagnostics {
    fn new(max_bytes: usize) -> Self {
        Self {
            items: Vec::new(),
            total: 0,
            bytes: 0,
            max_bytes,
            saturated: false,
        }
    }

    fn record(&mut self, build: impl FnOnce() -> Value) {
        self.total += 1;
        if self.saturated {
            return;
        }
        if self.items.len() >= MAX_VALIDATE_DIAGNOSTICS {
            self.saturated = true;
            return;
        }
        let diagnostic = build();
        let entry_bytes = serde_json::to_string(&diagnostic)
            .map_or(usize::MAX, |serialized| serialized.len().saturating_add(1));
        if self.bytes.saturating_add(entry_bytes) > self.max_bytes {
            self.saturated = true;
            return;
        }
        self.bytes = self.bytes.saturating_add(entry_bytes);
        self.items.push(diagnostic);
    }
}

fn warning(code: &str, detail: impl Into<String>, fields: Value) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("code".into(), Value::String(code.to_owned()));
    object.insert("severity".into(), Value::String("warning".to_owned()));
    object.insert("detail".into(), Value::String(detail.into()));
    if let Value::Object(fields) = fields {
        object.extend(fields);
    }
    Value::Object(object)
}

pub(crate) const BITSET_WORDS: usize = 4;

fn set_bit(bits: &mut [u64; BITSET_WORDS], index: usize) {
    bits[index / 64] |= 1u64 << (index % 64);
}

pub(crate) fn has_bit(bits: &[u64; BITSET_WORDS], index: usize) -> bool {
    (bits[index / 64] & (1u64 << (index % 64))) != 0
}

fn is_serialized_fanin_wireup_lane(
    position: usize,
    kinds: &[Option<PlanNodeKind>],
    file_count: usize,
    edges: &[(usize, usize, &str)],
    reachability: &[[u64; BITSET_WORDS]],
) -> bool {
    if kinds[position] != Some(PlanNodeKind::Lane) || file_count > MAX_WIREUP_LANE_FILES {
        return false;
    }
    let lane_feeders: BTreeSet<usize> = edges
        .iter()
        .filter(|&&(from, to, _)| to == position && kinds[from] == Some(PlanNodeKind::Lane))
        .map(|&(from, _, _)| from)
        .collect();
    if lane_feeders.len() < MIN_WIREUP_FANIN_LANES {
        return false;
    }
    (0..kinds.len()).all(|other| {
        other == position
            || !matches!(kinds[other], Some(PlanNodeKind::Seam | PlanNodeKind::Lane))
            || has_bit(&reachability[other], position)
            || has_bit(&reachability[position], other)
    })
}

fn for_each_bit(bits: &[u64; BITSET_WORDS], mut f: impl FnMut(usize) -> bool) {
    for (word_idx, &word) in bits.iter().enumerate() {
        let mut remaining = word;
        while remaining != 0 {
            let tz = remaining.trailing_zeros() as usize;
            if !f(word_idx * 64 + tz) {
                return;
            }
            remaining &= remaining - 1;
        }
    }
}

pub(crate) fn compute_reachability(
    adjacency: &[Vec<usize>],
    topo_order: &[usize],
) -> Vec<[u64; BITSET_WORDS]> {
    let n = adjacency.len();
    debug_assert!(n <= BITSET_WORDS * 64);
    let mut reach = vec![[0u64; BITSET_WORDS]; n];
    for &u in topo_order.iter().rev() {
        for &v in &adjacency[u] {
            set_bit(&mut reach[u], v);
            let child = reach[v];
            for (dst, src) in reach[u].iter_mut().zip(child.iter()) {
                *dst |= *src;
            }
        }
    }
    reach
}

/// Exact Dilworth maximum antichain of the DAG from its transitive reachability bitset matrix.
fn exact_dilworth_max_ready_antichain(reach: &[[u64; BITSET_WORDS]]) -> usize {
    let n = reach.len();
    if n == 0 {
        return 0;
    }

    let mut pair_u = vec![None; n];
    let mut pair_v = vec![None; n];
    let mut dist = vec![0u32; n];
    let mut queue = VecDeque::with_capacity(n);
    let mut matching = 0usize;

    loop {
        queue.clear();
        let mut found_free_v = false;
        for u in 0..n {
            if pair_u[u].is_none() {
                dist[u] = 0;
                queue.push_back(u);
            } else {
                dist[u] = u32::MAX;
            }
        }
        while let Some(u) = queue.pop_front() {
            let next_dist = dist[u].saturating_add(1);
            for_each_bit(&reach[u], |v| {
                match pair_v[v] {
                    None => {
                        found_free_v = true;
                    }
                    Some(matched_u) if dist[matched_u] == u32::MAX => {
                        dist[matched_u] = next_dist;
                        queue.push_back(matched_u);
                    }
                    Some(_) => {}
                }
                true
            });
        }
        if !found_free_v {
            break;
        }
        for u in 0..n {
            if pair_u[u].is_none()
                && hopcroft_karp_dfs(u, reach, &mut pair_u, &mut pair_v, &mut dist)
            {
                matching += 1;
            }
        }
    }
    n - matching
}

fn hopcroft_karp_dfs(
    u: usize,
    reach: &[[u64; BITSET_WORDS]],
    pair_u: &mut [Option<usize>],
    pair_v: &mut [Option<usize>],
    dist: &mut [u32],
) -> bool {
    let target_dist = dist[u].saturating_add(1);
    let mut augmented = false;
    for_each_bit(&reach[u], |v| {
        let can_use = match pair_v[v] {
            None => true,
            Some(next_u) => {
                dist[next_u] == target_dist
                    && hopcroft_karp_dfs(next_u, reach, pair_u, pair_v, dist)
            }
        };
        if can_use {
            pair_u[u] = Some(v);
            pair_v[v] = Some(u);
            augmented = true;
            return false;
        }
        true
    });
    if !augmented {
        dist[u] = u32::MAX;
    }
    augmented
}

/// Exact row counts touched during one mission-scoped `validate_plan_visible_with_stats` call.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ValidateStats {
    pub nodes_visited: usize,
    pub edges_visited: usize,
    pub locks_visited: usize,
}

/// Validates the plan DAG shape for `mission_id` without a viewer filter (direct/owner callers).
pub fn validate_plan(state: &DaemonState, mission_id: &str) -> Result<Value, Rejection> {
    let mut stats = ValidateStats::default();
    validate_plan_inner(state, None, mission_id, &mut stats)
}

/// Single-pass visibility check plus advisory DAG-shape validation for `plan_manage(action="validate")`.
///
/// Uses `state.rs`'s lock-free, eagerly maintained secondary indexes (`NodeMetaTable`,
/// `IndexedEdgeTable`, `IndexedFileLockTable`) plus O(log C) contract point lookups so only the
/// requested mission's nodes, incident edges, and file locks are touched under `state.read()`.
pub fn validate_plan_visible(
    state: &DaemonState,
    viewer: &authz::Viewer<'_>,
    mission_id: &str,
) -> Result<Value, Rejection> {
    let mut stats = ValidateStats::default();
    validate_plan_inner(state, Some(viewer), mission_id, &mut stats)
}

/// Same as [`validate_plan_visible`], also recording the exact row-visit counts into `stats` even on `Err`.
pub fn validate_plan_visible_instrumented(
    state: &DaemonState,
    viewer: &authz::Viewer<'_>,
    mission_id: &str,
    stats: &mut ValidateStats,
) -> Result<Value, Rejection> {
    validate_plan_inner(state, Some(viewer), mission_id, stats)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ShapeMetrics {
    pub node_count: usize,
    pub edge_count: usize,
    pub critical_path: usize,
    pub widest_level: usize,
    pub max_ready_antichain: usize,
    pub ownership_entries: usize,
    pub ownership_bytes: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct ShapeEvaluation {
    pub metrics: ShapeMetrics,
    pub diagnostics: Vec<Value>,
    pub diagnostics_total: usize,
    pub reachability: Vec<[u64; BITSET_WORDS]>,
    pub topo_order: Vec<usize>,
}

#[derive(Debug, Clone)]
pub(crate) enum ShapeError {
    BoundsExceeded(Rejection),
    Cycle {
        node_ids: Vec<String>,
        metrics: ShapeMetrics,
    },
}

pub(crate) struct DagShapeInput<'a> {
    pub mission_id: &'a str,
    pub node_ids: &'a [&'a str],
    pub kinds: &'a [Option<PlanNodeKind>],
    pub edges: &'a [(usize, usize, &'a str)],
    pub paths_by_node: &'a [Vec<&'a str>],
    pub ownership_entries: usize,
    pub ownership_bytes: usize,
    pub check_nodes_from: usize,
    pub check_edges_from: usize,
}

pub(crate) fn evaluate_dag_shape<'a>(
    input: &DagShapeInput<'a>,
    contract_lookup: impl Fn(&str) -> Option<(&'a str, u64)>,
) -> Result<ShapeEvaluation, ShapeError> {
    let node_count = input.node_ids.len();
    if node_count > MAX_VALIDATE_NODES
        || input.kinds.len() != node_count
        || input.paths_by_node.len() != node_count
    {
        return Err(ShapeError::BoundsExceeded(invalid()));
    }
    let mut node_id_bytes = 0usize;
    for &id in input.node_ids {
        node_id_bytes = node_id_bytes.saturating_add(id.len());
        if node_id_bytes > MAX_VALIDATE_NODE_ID_BYTES {
            return Err(ShapeError::BoundsExceeded(invalid()));
        }
    }
    if input.ownership_entries > MAX_VALIDATE_OWNERSHIP_ENTRIES
        || input.ownership_bytes > MAX_VALIDATE_OWNERSHIP_BYTES
    {
        return Err(ShapeError::BoundsExceeded(invalid()));
    }
    let mut full_in_degree = vec![0usize; node_count];
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); node_count];
    let mut contract_bytes = 0usize;
    for &(from, to, required_output) in input.edges {
        if from >= node_count || to >= node_count {
            return Err(ShapeError::BoundsExceeded(invalid()));
        }
        contract_bytes = contract_bytes.saturating_add(required_output.len());
        if contract_bytes > MAX_VALIDATE_CONTRACT_BYTES {
            return Err(ShapeError::BoundsExceeded(invalid()));
        }
        full_in_degree[to] += 1;
        if full_in_degree[to] > MAX_VALIDATE_DEPS_PER_NODE {
            return Err(ShapeError::BoundsExceeded(invalid()));
        }
        adjacency[from].push(to);
    }

    let mut indegree = full_in_degree;
    let mut queue: VecDeque<usize> = (0..node_count)
        .filter(|&node| indegree[node] == 0)
        .collect();
    let mut depth = vec![1usize; node_count];
    let mut topo_order = Vec::with_capacity(node_count);
    while let Some(node) = queue.pop_front() {
        topo_order.push(node);
        for &dependent in &adjacency[node] {
            depth[dependent] = depth[dependent].max(depth[node] + 1);
            indegree[dependent] -= 1;
            if indegree[dependent] == 0 {
                queue.push_back(dependent);
            }
        }
    }
    if topo_order.len() != node_count {
        let cycle_nodes = (0..node_count)
            .filter(|&node| indegree[node] > 0)
            .map(|node| input.node_ids[node].to_owned())
            .collect();
        return Err(ShapeError::Cycle {
            node_ids: cycle_nodes,
            metrics: ShapeMetrics {
                node_count,
                edge_count: input.edges.len(),
                critical_path: 0,
                widest_level: 0,
                max_ready_antichain: 0,
                ownership_entries: input.ownership_entries,
                ownership_bytes: input.ownership_bytes,
            },
        });
    }
    let critical_path = depth.iter().copied().max().unwrap_or(0);
    let mut level_counts = vec![0usize; critical_path + 1];
    for &level in &depth {
        level_counts[level] += 1;
    }
    let widest_level = level_counts.iter().copied().max().unwrap_or(0);
    let reachability = compute_reachability(&adjacency, &topo_order);
    let max_ready = exact_dilworth_max_ready_antichain(&reachability);

    let bounded_mission_id = truncate_utf8(input.mission_id, MAX_VALIDATE_PATH_BYTES);
    let diag_budget = MAX_VALIDATE_RESPONSE_BYTES
        .saturating_sub(RESPONSE_ENVELOPE_RESERVE_BYTES)
        .saturating_sub(bounded_mission_id.len());
    let mut diagnostics = Diagnostics::new(diag_budget);

    for position in input.check_nodes_from..node_count {
        let id = input.node_ids[position];
        let kind = input.kinds[position];
        let paths = &input.paths_by_node[position];
        if kind == Some(PlanNodeKind::Lane) {
            if paths.len() > MAX_LANE_FILES {
                let count = paths.len();
                diagnostics.record(|| {
                    warning(
                        "lane_too_many_files",
                        format!("lane owns {count} files (limit {MAX_LANE_FILES})"),
                        json!({ "node_id": id }),
                    )
                });
            }
            let modules: BTreeSet<String> = paths.iter().map(|p| top_level_module(p)).collect();
            if modules.len() > MAX_LANE_TOP_LEVEL_MODULES {
                let module_count = modules.len();
                diagnostics.record(|| {
                    warning(
                        "lane_too_many_modules",
                        format!(
                            "lane spans {module_count} top-level modules (limit {MAX_LANE_TOP_LEVEL_MODULES})"
                        ),
                        json!({ "node_id": id }),
                    )
                });
            }
        }
        let mut hub_allowed = (kind == Some(PlanNodeKind::Seam)).then_some(true);
        for &path in paths {
            if path.len() > MAX_VALIDATE_PATH_BYTES {
                diagnostics.record(|| {
                    let bounded = truncate_utf8(path, MAX_VALIDATE_PATH_BYTES);
                    warning(
                        "path_exceeds_bound",
                        format!(
                            "path is {} bytes (limit {MAX_VALIDATE_PATH_BYTES})",
                            path.len()
                        ),
                        json!({ "node_id": id, "path": bounded }),
                    )
                });
            }
            if kind == Some(PlanNodeKind::Lane) && is_broad_directory_grant(path) {
                diagnostics.record(|| {
                    let bounded = truncate_utf8(path, MAX_VALIDATE_PATH_BYTES);
                    warning(
                        "broad_directory_grant",
                        format!("lane holds broad directory grant {bounded}"),
                        json!({ "node_id": id, "path": bounded }),
                    )
                });
            }
            if kind != Some(PlanNodeKind::Seam) {
                let basename = bounded_basename(path);
                if HUB_FILE_NAMES.contains(&basename) {
                    let allowed = *hub_allowed.get_or_insert_with(|| {
                        is_serialized_fanin_wireup_lane(
                            position,
                            input.kinds,
                            paths.len(),
                            input.edges,
                            &reachability,
                        )
                    });
                    if !allowed {
                        diagnostics.record(|| {
                            let bounded = truncate_utf8(path, MAX_VALIDATE_PATH_BYTES);
                            warning(
                                "hub_file_outside_seam",
                                format!("hub file {basename} is owned outside a seam"),
                                json!({ "node_id": id, "path": bounded }),
                            )
                        });
                    }
                }
            }
        }
    }

    for &(from, to, required_output) in &input.edges[input.check_edges_from..] {
        let prerequisite_kind = input.kinds[from];
        let dependent_kind = input.kinds[to];
        let is_build_or_review = matches!(
            prerequisite_kind,
            Some(PlanNodeKind::Review | PlanNodeKind::Build)
        ) || matches!(
            dependent_kind,
            Some(PlanNodeKind::Review | PlanNodeKind::Build)
        );
        if is_build_or_review
            && (required_output.is_empty() || !required_output.starts_with(REQUIRED_PREFIX))
        {
            continue;
        }
        if required_output.len() > MAX_VALIDATE_PATH_BYTES {
            diagnostics.record(|| {
                warning(
                    "contract_requirement_exceeds_bound",
                    format!(
                        "required_output is {} bytes (limit {MAX_VALIDATE_PATH_BYTES})",
                        required_output.len()
                    ),
                    json!({
                        "prerequisite_id": input.node_ids[from],
                        "dependent_id": input.node_ids[to],
                    }),
                )
            });
        }
        enum EdgeFailure<'b> {
            MalformedContract,
            MissingContract,
            Unpublished(&'b str),
            WrongPublisher,
            VersionTooLow(u64, u64),
        }
        let failure = match parse_contract_requirement(required_output) {
            None if required_output.starts_with(REQUIRED_PREFIX) => {
                Some(EdgeFailure::MalformedContract)
            }
            None => Some(EdgeFailure::MissingContract),
            Some((name, minimum)) => match contract_lookup(name) {
                None => Some(EdgeFailure::Unpublished(name)),
                Some((publisher, _)) if publisher != input.node_ids[from] => {
                    Some(EdgeFailure::WrongPublisher)
                }
                Some((_, version)) if version < minimum => {
                    Some(EdgeFailure::VersionTooLow(version, minimum))
                }
                Some(_) => None,
            },
        };
        if let Some(failure) = failure {
            diagnostics.record(|| {
                let detail = match failure {
                    EdgeFailure::MalformedContract => {
                        "required_output is not a valid contract requirement".to_owned()
                    }
                    EdgeFailure::MissingContract => {
                        "required_output does not name a contract".to_owned()
                    }
                    EdgeFailure::Unpublished(name) => format!(
                        "contract {} is not published",
                        truncate_utf8(name, MAX_VALIDATE_PATH_BYTES)
                    ),
                    EdgeFailure::WrongPublisher => {
                        "contract publisher does not match prerequisite".to_owned()
                    }
                    EdgeFailure::VersionTooLow(actual, minimum) => {
                        format!("contract version {actual} is below required {minimum}")
                    }
                };
                warning(
                    "edge_without_contract",
                    detail,
                    json!({
                        "prerequisite_id": input.node_ids[from],
                        "dependent_id": input.node_ids[to],
                    }),
                )
            });
        }
    }

    Ok(ShapeEvaluation {
        metrics: ShapeMetrics {
            node_count,
            edge_count: input.edges.len(),
            critical_path,
            widest_level,
            max_ready_antichain: max_ready,
            ownership_entries: input.ownership_entries,
            ownership_bytes: input.ownership_bytes,
        },
        diagnostics: diagnostics.items,
        diagnostics_total: diagnostics.total,
        reachability,
        topo_order,
    })
}

pub(crate) fn collect_node_owned_paths<'a>(
    state: &'a DaemonState,
    node_id: &str,
    locks_visited: &mut usize,
    ownership_entries: &mut usize,
    ownership_bytes: &mut usize,
) -> Result<Vec<&'a str>, Rejection> {
    let mut seen: BTreeSet<&'a str> = BTreeSet::new();
    let mut paths: Vec<&'a str> = Vec::new();
    for lock_key in state.tables.file_locks.lock_keys_for_holder(node_id) {
        let Some(lock) = state.tables.file_locks.get(lock_key) else {
            continue;
        };
        *locks_visited += 1;
        *ownership_entries += 1;
        if *ownership_entries > MAX_VALIDATE_OWNERSHIP_ENTRIES {
            return Err(invalid());
        }
        let path = lock.canonical_path.as_str();
        *ownership_bytes = ownership_bytes.saturating_add(path.len());
        if *ownership_bytes > MAX_VALIDATE_OWNERSHIP_BYTES {
            return Err(invalid());
        }
        seen.insert(path);
        paths.push(path);
    }
    if let Some(spec) = state.internal.node_specs.get(node_id) {
        for path in &spec.planned_owned_files {
            let p = path.as_str();
            if seen.insert(p) {
                *ownership_entries += 1;
                if *ownership_entries > MAX_VALIDATE_OWNERSHIP_ENTRIES {
                    return Err(invalid());
                }
                *ownership_bytes = ownership_bytes.saturating_add(p.len());
                if *ownership_bytes > MAX_VALIDATE_OWNERSHIP_BYTES {
                    return Err(invalid());
                }
                paths.push(p);
            }
        }
    }
    Ok(paths)
}

fn validate_plan_inner(
    state: &DaemonState,
    viewer: Option<&authz::Viewer<'_>>,
    mission_id: &str,
    stats: &mut ValidateStats,
) -> Result<Value, Rejection> {
    let mut mission_meta_ids: Vec<&str> = Vec::new();
    let mut node_ids: Vec<&str> = Vec::new();
    let mut kinds: Vec<Option<PlanNodeKind>> = Vec::new();
    let mut node_id_bytes = 0usize;
    for meta_id in state.internal.nodes.node_ids_for_mission(mission_id) {
        stats.nodes_visited += 1;
        if stats.nodes_visited > MAX_VALIDATE_NODES {
            return Err(invalid());
        }
        mission_meta_ids.push(meta_id);
        let Some(node) = state.tables.plan_nodes.get(meta_id) else {
            continue;
        };
        if let Some(viewer) = viewer
            && !authz::agent_can_see_node(state, viewer, &node.id)
        {
            return Err(issue(v1::IssueCode::PermissionDenied));
        }
        node_id_bytes = node_id_bytes.saturating_add(node.id.len());
        if node_id_bytes > MAX_VALIDATE_NODE_ID_BYTES {
            return Err(invalid());
        }
        node_ids.push(node.id.as_str());
        kinds.push(node.kind.and_then(|raw| PlanNodeKind::try_from(raw).ok()));
    }
    let index: BTreeMap<&str, usize> = node_ids
        .iter()
        .enumerate()
        .map(|(position, &id)| (id, position))
        .collect();

    let node_count = node_ids.len();
    let mut edges: Vec<(usize, usize, &str)> = Vec::new();
    let mut full_in_degree = vec![0usize; node_count];
    let mut contract_bytes = 0usize;
    let mut seen_edges: BTreeSet<&str> = BTreeSet::new();
    let mut incident_edge_visits = 0usize;
    for &mission_node_id in &mission_meta_ids {
        for edge_key in state.tables.edges.incident_edge_ids(mission_node_id) {
            incident_edge_visits += 1;
            if incident_edge_visits > MAX_VALIDATE_INCIDENT_EDGE_VISITS {
                return Err(invalid());
            }
            if !seen_edges.insert(edge_key) {
                continue;
            }
            let Some(edge) = state.tables.edges.get(edge_key) else {
                continue;
            };
            stats.edges_visited += 1;
            if let Some(viewer) = viewer
                && !authz::agent_can_see_edge(state, viewer, edge)
            {
                return Err(issue(v1::IssueCode::PermissionDenied));
            }
            let (Some(&from), Some(&to)) = (
                index.get(edge.prerequisite_id.as_str()),
                index.get(edge.dependent_id.as_str()),
            ) else {
                continue;
            };
            contract_bytes = contract_bytes.saturating_add(edge.required_output.len());
            if contract_bytes > MAX_VALIDATE_CONTRACT_BYTES {
                return Err(invalid());
            }
            full_in_degree[to] += 1;
            if full_in_degree[to] > MAX_VALIDATE_DEPS_PER_NODE {
                return Err(invalid());
            }
            edges.push((from, to, edge.required_output.as_str()));
        }
    }

    let mut ownership_entries = 0usize;
    let mut ownership_bytes = 0usize;
    let mut paths_by_node: Vec<Vec<&str>> = Vec::with_capacity(node_count);
    for &holder_id in &node_ids {
        let paths = collect_node_owned_paths(
            state,
            holder_id,
            &mut stats.locks_visited,
            &mut ownership_entries,
            &mut ownership_bytes,
        )?;
        paths_by_node.push(paths);
    }

    let shape_input = DagShapeInput {
        mission_id,
        node_ids: &node_ids,
        kinds: &kinds,
        edges: &edges,
        paths_by_node: &paths_by_node,
        ownership_entries,
        ownership_bytes,
        check_nodes_from: 0,
        check_edges_from: 0,
    };
    let mut eval = evaluate_dag_shape(&shape_input, |name| {
        let id = format!("{mission_id}:{name}");
        state
            .get::<v1::Contract>(&id)
            .map(|c| (c.publisher_node_id.as_str(), c.version))
    })
    .map_err(|err| match err {
        ShapeError::BoundsExceeded(rejection) => rejection,
        ShapeError::Cycle { .. } => invalid(),
    })?;

    let bounded_mission_id = truncate_utf8(mission_id, MAX_VALIDATE_PATH_BYTES);
    let build_payload = |items: &[Value], total: usize| {
        json!({
            "mission_id": bounded_mission_id,
            "advisory": true,
            "metrics": {
                "node_count": eval.metrics.node_count,
                "edge_count": eval.metrics.edge_count,
                "critical_path": eval.metrics.critical_path,
                "widest_level": eval.metrics.widest_level,
                "max_ready_antichain": eval.metrics.max_ready_antichain,
                "antichain_definition": "exact_dilworth_max_ready_antichain",
                "ownership_entries": eval.metrics.ownership_entries,
                "ownership_bytes": eval.metrics.ownership_bytes,
            },
            "diagnostics": items,
            "diagnostics_total": total,
            "diagnostics_truncated": items.len() < total,
        })
    };

    let mut payload = build_payload(&eval.diagnostics, eval.diagnostics_total);
    while serde_json::to_string(&payload).is_ok_and(|s| s.len() > MAX_VALIDATE_RESPONSE_BYTES)
        && !eval.diagnostics.is_empty()
    {
        eval.diagnostics.pop();
        payload = build_payload(&eval.diagnostics, eval.diagnostics_total);
    }

    Ok(payload)
}
