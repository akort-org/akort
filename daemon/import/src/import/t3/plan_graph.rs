// SPDX-License-Identifier: AGPL-3.0-only
//! Pure shaping of a raw plan into importable nodes, edges, findings and a text record.

#[cfg(test)]
mod tests;

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

use akort_proto::v1::{FindingState, PlanNodeKind, Severity, TriageDisposition};

use super::plan::{RawDecision, RawEdge, RawFinding, RawNode, RawPlan};
use super::report::Report;
use crate::import::UNSCRUBBED_MIGRATION_REDACTED;
use crate::import::snapshots::{MAX_TITLE_BYTES, MigrationTurn, clip_clean, scrubbed_turn};
use crate::import::source::{clip, scrub_session_text};
use crate::import::umcode::{AgentSlot, LoadedFinding, LoadedNode, SYSTEM_ROLE, Tally};

/// Plan nodes of one mission without the "Plan-wide findings" node.
const MAX_PLAN_NODES: usize = 160;
const MAX_PLAN_EDGES: usize = 1_024;
pub(super) const MAX_PLAN_FINDINGS: usize = 120;
const MAX_RECORD_BYTES: usize = 32 * 1024;
const MAX_SUMMARY_BYTES: usize = 512;
const MAX_NOTE_BYTES: usize = 4_096;
const DONE_SUFFIX: &str = " · done";

/// The share of one mission; `nodes` counts the "Plan-wide findings" node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PlanLimits {
    pub nodes: usize,
    pub findings: usize,
}

impl PlanLimits {
    pub(super) const FULL: Self = Self {
        nodes: MAX_PLAN_NODES + 1,
        findings: MAX_PLAN_FINDINGS,
    };
}

pub(super) struct ShapedPlan {
    pub title: String,
    /// Topological order, then the "Plan-wide findings" node.
    pub nodes: Vec<LoadedNode>,
    /// `(prerequisite, dependent)` with prerequisite below dependent.
    pub edges: Vec<(usize, usize)>,
    /// The most important first, so a smaller share is a prefix.
    pub findings: Vec<LoadedFinding>,
    /// Leaves out the "Plan-wide findings" node.
    pub node_tally: Tally,
    pub finding_tally: Tally,
    /// Nodes were left out because of a cycle, an unknown prerequisite or the read limits.
    pub damaged: bool,
    /// Resolved decisions and finished nodes as one system turn.
    pub record: Option<MigrationTurn>,
    usable_nodes: usize,
    found_edges: usize,
    /// Lines found and kept.
    record_lines: (usize, usize),
    texts: Texts,
}

impl ShapedPlan {
    pub(super) fn report(&self, to: &Report) {
        let nodes = self.node_tally;
        let kept = nodes.kept as usize;
        if self.damaged {
            let usable = self.usable_nodes;
            to.cut("umcode_plan_damaged", None, nodes.found as usize, usable);
        }
        to.cut("umcode_plan_nodes_capped", None, self.usable_nodes, kept);
        let findings = self.finding_tally;
        let (found, kept) = (findings.found as usize, findings.kept as usize);
        to.cut("umcode_findings_capped", None, found, kept);
        let edges = self.edges.len();
        to.cut("umcode_plan_edges_capped", None, self.found_edges, edges);
        let (found, kept) = self.record_lines;
        to.cut("umcode_plan_record_capped", None, found, kept);
        to.lost("umcode_text_redacted", None, self.texts.redacted);
        to.lost("umcode_plan_value_unknown", None, self.texts.unknown_values);
    }
}

/// `done_agent` knows only agents imported as Done; it changes no count.
pub(super) fn shape_plan(
    raw: &RawPlan,
    done_agent: &dyn Fn(&str) -> Option<AgentSlot>,
    limits: PlanLimits,
) -> ShapedPlan {
    let mut texts = Texts::default();
    let title = texts.title("", &raw.title, "");
    let graph = Graph::new(&raw.nodes, &raw.edges);
    let damaged = raw.too_large || graph.order.len() < raw.nodes.len();

    let limit = limits.nodes;
    let taken = limits.findings.min(MAX_PLAN_FINDINGS);
    let taken_findings = &raw.findings[..raw.findings.len().min(taken)];
    let mut kept = graph.select(limit.min(MAX_PLAN_NODES));
    let plan_wide = taken_findings
        .iter()
        .any(|finding| graph.position(&kept, finding).is_none());
    if plan_wide {
        kept = graph.select(limit.saturating_sub(1).min(MAX_PLAN_NODES));
    }

    let answers: HashMap<&str, &RawDecision> = raw
        .decisions
        .iter()
        .filter(|decision| decision.resolved)
        .filter_map(|decision| Some((decision.node.as_deref()?, decision)))
        .collect();
    let mut nodes: Vec<LoadedNode> = kept
        .iter()
        .map(|&index| {
            let node = &raw.nodes[index];
            shape_node(node, answers.get(node.id.as_str()), done_agent, &mut texts)
        })
        .collect();
    let node_tally = tally(raw.found_nodes, nodes.len());
    let findings_node = (plan_wide && limit > 0).then_some(nodes.len());
    if findings_node.is_some() {
        nodes.push(LoadedNode {
            title: "Plan-wide findings".to_owned(),
            kind: PlanNodeKind::Review,
            done: true,
            owner: None,
        });
    }
    let findings: Vec<LoadedFinding> = taken_findings
        .iter()
        .filter_map(|finding| {
            let node = graph.position(&kept, finding).or(findings_node)?;
            Some(shape_finding(finding, node, &mut texts))
        })
        .collect();

    let (record, record_lines) = record(&title, &raw.nodes, &raw.decisions, &answers, &mut texts);
    let (edges, found_edges) = graph.edges(&kept);
    ShapedPlan {
        title,
        edges,
        node_tally,
        finding_tally: tally(raw.found_findings, findings.len()),
        nodes,
        findings,
        damaged,
        record,
        usable_nodes: graph.order.len(),
        found_edges,
        record_lines,
        texts,
    }
}

fn tally(found: usize, kept: usize) -> Tally {
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    Tally {
        found: count(found),
        kept: count(kept),
    }
}

/// Indices are positions in `RawPlan::nodes`, so a higher one has a newer sort key.
struct Graph<'a> {
    index: HashMap<&'a str, usize>,
    prerequisites: Vec<Vec<usize>>,
    done: Vec<bool>,
    /// Topological; without every node on or after a cycle or an unknown prerequisite.
    order: Vec<usize>,
}

impl<'a> Graph<'a> {
    fn new(nodes: &'a [RawNode], edges: &[RawEdge]) -> Self {
        let index: HashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(at, node)| (node.id.as_str(), at))
            .collect();
        let mut prerequisites = vec![Vec::new(); nodes.len()];
        let mut dependents = vec![Vec::new(); nodes.len()];
        let mut waiting = vec![0usize; nodes.len()];
        let mut seen = HashSet::new();
        for edge in edges {
            let Some(&to) = index.get(edge.node.as_str()) else {
                continue;
            };
            let from = edge
                .prerequisite
                .as_deref()
                .and_then(|id| index.get(id).copied());
            if !seen.insert((from, to)) {
                continue;
            }
            // An unknown prerequisite is never released, so its dependents stay out like a cycle.
            waiting[to] += 1;
            if let Some(from) = from {
                prerequisites[to].push(from);
                dependents[from].push(to);
            }
        }

        let mut ready: BinaryHeap<Reverse<usize>> = (0..nodes.len())
            .filter(|&at| waiting[at] == 0)
            .map(Reverse)
            .collect();
        let mut order = Vec::with_capacity(nodes.len());
        while let Some(Reverse(at)) = ready.pop() {
            order.push(at);
            for &to in &dependents[at] {
                waiting[to] -= 1;
                if waiting[to] == 0 {
                    ready.push(Reverse(to));
                }
            }
        }
        Self {
            index,
            prerequisites,
            done: nodes.iter().map(RawNode::is_done).collect(),
            order,
        }
    }

    /// An edge that keeps an unfinished node from looking ready; it is never dropped on its own.
    fn blocks(&self, from: usize, to: usize) -> bool {
        !self.done[from] && !self.done[to]
    }

    /// Unfinished nodes first, always with all their unfinished prerequisites, then the newest done ones.
    fn select(&self, limit: usize) -> Vec<usize> {
        let mut kept = HashSet::new();
        let mut blocking = 0;
        for &at in self.order.iter().filter(|&&at| !self.done[at]) {
            blocking += self.blocking_prerequisites(at);
            if kept.len() == limit || blocking > MAX_PLAN_EDGES {
                break;
            }
            kept.insert(at);
        }
        let mut done: Vec<usize> = self
            .order
            .iter()
            .copied()
            .filter(|&at| self.done[at])
            .collect();
        done.sort_unstable_by_key(|&at| Reverse(at));
        kept.extend(done.into_iter().take(limit - kept.len()));
        self.order
            .iter()
            .copied()
            .filter(|at| kept.contains(at))
            .collect()
    }

    fn blocking_prerequisites(&self, to: usize) -> usize {
        self.prerequisites[to]
            .iter()
            .filter(|&&from| self.blocks(from, to))
            .count()
    }

    fn position(&self, kept: &[usize], finding: &RawFinding) -> Option<usize> {
        let at = self.index.get(finding.node.as_deref()?)?;
        kept.iter().position(|kept| kept == at)
    }

    /// Edges between kept nodes, and how many there were; a cut drops only edges that block nothing.
    fn edges(&self, kept: &[usize]) -> (Vec<(usize, usize)>, usize) {
        let position: HashMap<usize, usize> =
            kept.iter().enumerate().map(|(to, &at)| (at, to)).collect();
        let mut blocking = Vec::new();
        let mut history = Vec::new();
        for (to_position, &to) in kept.iter().enumerate() {
            for from in &self.prerequisites[to] {
                let Some(&from_position) = position.get(from) else {
                    continue;
                };
                let edge = (from_position, to_position);
                if self.blocks(*from, to) {
                    blocking.push(edge);
                } else {
                    history.push(edge);
                }
            }
        }
        let found = blocking.len() + history.len();
        history.truncate(MAX_PLAN_EDGES.saturating_sub(blocking.len()));
        let mut edges = blocking;
        edges.append(&mut history);
        edges.sort_unstable_by_key(|&(from, to)| (to, from));
        (edges, found)
    }
}

fn shape_node(
    node: &RawNode,
    answer: Option<&&RawDecision>,
    done_agent: &dyn Fn(&str) -> Option<AgentSlot>,
    texts: &mut Texts,
) -> LoadedNode {
    let done = node.is_done();
    let owner = node.thread.as_deref().filter(|_| done).and_then(done_agent);
    let suffix = match node.status.as_str() {
        "done" if owner.is_none() => DONE_SUFFIX,
        "done" | "pending" => "",
        "running" => " · was running",
        "blocked" => " · was blocked",
        "failed" => " · failed",
        _ => {
            texts.unknown_values += 1;
            ""
        }
    };
    let kind = match node.kind.as_str() {
        "seam" => PlanNodeKind::Seam,
        "lane" => PlanNodeKind::Lane,
        "build" | "milestone" => PlanNodeKind::Build,
        "review" => PlanNodeKind::Review,
        // Without a verdict the plan view shows a decision as "Needs you" and a hotfix as "In review".
        "decision" if done => PlanNodeKind::Build,
        "decision" => PlanNodeKind::Decision,
        "hotfix" if done => PlanNodeKind::Lane,
        "hotfix" => PlanNodeKind::Hotfix,
        _ => {
            texts.unknown_values += 1;
            PlanNodeKind::Lane
        }
    };
    let (prefix, title) = node.titled(answer.copied());
    LoadedNode {
        title: texts.title(prefix, &title, suffix),
        kind,
        done,
        owner,
    }
}

fn shape_finding(finding: &RawFinding, node: usize, texts: &mut Texts) -> LoadedFinding {
    let severity = match finding.severity.as_str() {
        "P0" => Some(Severity::P0),
        "P1" => Some(Severity::P1),
        "P2" => Some(Severity::P2),
        "info" => None,
        _ => {
            texts.unknown_values += 1;
            None
        }
    };
    let (state, disposition, lead) = match finding.status.as_str() {
        "assigned" => (
            FindingState::Assigned,
            Some(TriageDisposition::FixNow),
            "Assigned in Umcode".to_owned(),
        ),
        "verified_closed" => (
            FindingState::Resolved,
            Some(TriageDisposition::FixNow),
            "Closed in Umcode".to_owned(),
        ),
        "owner_deferred" => {
            let decision = finding.deferred_by.as_deref();
            (
                FindingState::Deferred,
                Some(TriageDisposition::Deferred),
                decision.map_or("Deferred in Umcode".to_owned(), |id| {
                    format!("Deferred in Umcode ({id})")
                }),
            )
        }
        status => {
            // An unknown status stays open, which blocks instead of hiding the finding.
            texts.unknown_values += usize::from(status != "open");
            (FindingState::Open, None, String::new())
        }
    };
    let note = finding.note.trim();
    let reason = match (lead.is_empty(), note.is_empty()) {
        (true, _) => note.to_owned(),
        (false, true) => lead,
        (false, false) => format!("{lead}: {note}"),
    };
    let revisit = state == FindingState::Deferred;
    LoadedFinding {
        node,
        summary: clip_clean(&texts.scrub(&finding.summary), MAX_SUMMARY_BYTES),
        severity,
        state,
        disposition,
        reason: (!reason.is_empty()).then(|| clip(texts.scrub(&reason), MAX_NOTE_BYTES)),
        revisit_when: revisit.then(|| "Not recorded in Umcode".to_owned()),
    }
}

/// Decisions, then finished nodes, both in plan order, with the lines found and kept; the oldest go first.
fn record(
    title: &str,
    nodes: &[RawNode],
    decisions: &[RawDecision],
    answers: &HashMap<&str, &RawDecision>,
    texts: &mut Texts,
) -> (Option<MigrationTurn>, (usize, usize)) {
    let mut decided: Vec<String> = decisions
        .iter()
        .filter(|decision| decision.resolved)
        .map(|d| texts.line(&format!("{} {} -> {}", d.id, d.question, d.answer)))
        .collect();
    let mut finished: Vec<String> = nodes
        .iter()
        .rev()
        .filter(|node| node.is_done())
        .filter(|node| node.kind != "decision" || !answers.contains_key(node.id.as_str()))
        .map(|node| {
            let (prefix, title) = node.titled(None);
            let sha = node.sha.as_deref().map(|sha| format!(" · {sha}"));
            texts.title(prefix, &title, DONE_SUFFIX) + &sha.unwrap_or_default()
        })
        .collect();
    let found = decided.len() + finished.len();
    if found == 0 {
        return (None, (0, 0));
    }

    let head = format!("Umcode plan record: {title}");
    let mut left = MAX_RECORD_BYTES - head.len() - 64;
    let mut open = true;
    for lines in [&mut decided, &mut finished] {
        let fits = lines
            .iter()
            .take_while(|line| {
                open &= line.len() < left;
                if open {
                    left -= line.len() + 1;
                }
                open
            })
            .count();
        lines.truncate(fits);
        lines.reverse();
    }
    let kept = decided.len() + finished.len();
    let mut lines = vec![head];
    if kept < found {
        lines.push(format!("{} older lines not imported.", found - kept));
    }
    lines.append(&mut decided);
    lines.append(&mut finished);
    let turn = scrubbed_turn(SYSTEM_ROLE, &lines.join("\n"), None);
    texts.redacted += usize::from(turn.as_ref().is_some_and(|turn| !turn.fully_scrubbed));
    (turn, (found, kept))
}

/// Scrubs source text and counts what had to be replaced.
#[derive(Default)]
struct Texts {
    redacted: usize,
    unknown_values: usize,
}

impl Texts {
    fn scrub(&mut self, raw: &str) -> String {
        let scrubbed = scrub_session_text(raw);
        if scrubbed.fully_scrubbed {
            return scrubbed.text;
        }
        self.redacted += 1;
        UNSCRUBBED_MIGRATION_REDACTED.to_owned()
    }

    fn line(&mut self, raw: &str) -> String {
        clip_clean(&self.scrub(raw), MAX_RECORD_BYTES)
    }

    /// At most `MAX_TITLE_BYTES`; the prefix and suffix are never cut.
    fn title(&mut self, prefix: &str, raw: &str, suffix: &str) -> String {
        let room = MAX_TITLE_BYTES - prefix.len() - suffix.len();
        let clean = clip_clean(&self.scrub(raw), room);
        let title = if clean.is_empty() { "Untitled" } else { &clean };
        format!("{prefix}{title}{suffix}")
    }
}
