// SPDX-License-Identifier: AGPL-3.0-only
//! Reads the active fork plan of a root thread.
#![allow(dead_code)]

#[cfg(test)]
mod tests;

use rusqlite::Row;
use rusqlite::types::ValueRef;

use super::reader::{Query, ReadError, Reader, id_sql, warn_ids_too_long};
use super::threads::bounds::{Losses, TITLE_BYTES, count_rows, window_sql};
use super::threads::sql::{clip_sql, id_columns};

/// Four times Umcode's own limits; a larger plan is not read.
const MAX_READ_NODES: usize = 1_000;
const MAX_READ_EDGES: usize = 4_096;
const MAX_READ_DECISIONS: usize = 1_000;
const MAX_READ_FINDINGS: usize = 1_000;
/// Holds every question, answer and note Umcode accepts, at four bytes a character.
const TEXT_BYTES: usize = 8_192;

/// What the opened fork version has; `tables` covers plans, nodes, edges, decisions and findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PlanShape {
    pub tables: bool,
    /// `fork_orch_plan_nodes.compacted_into`, since version 24.
    pub compacted_into: bool,
    /// `fork_orch_plan_nodes.last_thread_id`, since version 7.
    pub last_thread_id: bool,
    /// `fork_orch_plan_nodes.attested_sha`, since version 10.
    pub attested_sha: bool,
}

/// Plan rows as stored and not scrubbed yet; compacted nodes are already folded into their milestone.
#[derive(Default)]
pub(super) struct RawPlan {
    pub title: String,
    /// In Umcode's display order.
    pub nodes: Vec<RawNode>,
    pub edges: Vec<RawEdge>,
    /// Newest first.
    pub decisions: Vec<RawDecision>,
    /// Open, assigned, deferred, closed; the most severe first in each.
    pub findings: Vec<RawFinding>,
    /// Rows in the source, including the ones that were not read; past the counting limit a lower bound.
    pub found_nodes: usize,
    pub found_findings: usize,
    /// Over the read limits: only the title and `found_nodes` are filled.
    pub too_large: bool,
}

pub(super) struct RawNode {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    pub thread: Option<String>,
    /// A historical commit, for text only.
    pub sha: Option<String>,
}

impl RawNode {
    pub(super) fn is_done(&self) -> bool {
        self.status == "done"
    }

    /// Prefix and title; a finished decision or hotfix names its kind, which the import changes.
    pub(super) fn titled(&self, answer: Option<&RawDecision>) -> (&'static str, String) {
        match (self.kind.as_str(), answer) {
            ("milestone", _) => ("", "Compacted work".to_owned()),
            ("decision", Some(decision)) if self.is_done() => (
                "Decision: ",
                format!("{} -> {}", decision.question, decision.answer),
            ),
            ("decision", None) if self.is_done() => ("Decision: ", self.title.clone()),
            ("hotfix", _) if self.is_done() => ("Hotfix: ", self.title.clone()),
            _ => ("", self.title.clone()),
        }
    }
}

pub(super) struct RawEdge {
    pub node: String,
    /// None when the prerequisite is not a readable node of the plan.
    pub prerequisite: Option<String>,
}

pub(super) struct RawDecision {
    pub id: String,
    pub node: Option<String>,
    pub question: String,
    pub resolved: bool,
    pub answer: String,
}

pub(super) struct RawFinding {
    pub severity: String,
    pub summary: String,
    pub node: Option<String>,
    pub status: String,
    pub deferred_by: Option<String>,
    pub note: String,
}

pub(super) fn read_plan(
    fork: &Reader<'_>,
    shape: &PlanShape,
    top: &str,
) -> Result<Option<RawPlan>, ReadError> {
    if !shape.tables {
        return Ok(None);
    }
    let sql = format!(
        "SELECT {}, {} FROM fork_orch_plans WHERE root_thread_id = ?1 AND state = 'active'",
        id_sql("plan_id"),
        window_sql("title", TITLE_BYTES)
    );
    let losses = Losses::default();
    let query = Query {
        name: "plan",
        sql: &sql,
    };
    let Some((plan_id, title)) = fork.one(query, &[&top], |row| {
        let title = losses.title(row, 1)?.unwrap_or_default();
        Ok((row.get::<_, Option<String>>(0)?, title))
    })?
    else {
        return Ok(None);
    };
    losses.warn("plan");
    let Some(plan_id) = plan_id else {
        warn_ids_too_long("plan", 1);
        return Ok(None);
    };

    let live = if shape.compacted_into {
        "compacted_into IS NULL"
    } else {
        "1"
    };
    let node_rows = read_nodes(fork, shape, live, &plan_id)?;
    if node_rows.len() > MAX_READ_NODES {
        return Ok(Some(RawPlan {
            title,
            found_nodes: count(fork, "fork_orch_plan_nodes", live, &plan_id)?,
            too_large: true,
            ..Default::default()
        }));
    }
    let found_nodes = node_rows.len();
    let edge_rows = read_edges(fork, shape, &plan_id)?;
    if edge_rows.len() > MAX_READ_EDGES {
        return Ok(Some(RawPlan {
            title,
            found_nodes,
            too_large: true,
            ..Default::default()
        }));
    }
    let mut keyed: Vec<(i64, RawNode)> = node_rows.into_iter().flatten().collect();
    keyed.sort_by(|(a_key, a), (b_key, b)| (a_key, &a.id).cmp(&(b_key, &b.id)));
    let nodes: Vec<RawNode> = keyed.into_iter().map(|(_, node)| node).collect();

    let (findings, found_findings) = read_findings(fork, shape, &plan_id)?;
    Ok(Some(RawPlan {
        title,
        nodes,
        edges: edge_rows.into_iter().flatten().collect(),
        decisions: read_decisions(fork, &plan_id)?,
        findings,
        found_nodes,
        found_findings,
        too_large: false,
    }))
}

/// Sort key and node of each row in index order, None for a row whose own id is over the limit.
fn read_nodes(
    fork: &Reader<'_>,
    shape: &PlanShape,
    live: &str,
    plan_id: &str,
) -> Result<Vec<Option<(i64, RawNode)>>, ReadError> {
    let thread = if shape.last_thread_id {
        "COALESCE(thread_id, last_thread_id)"
    } else {
        "thread_id"
    };
    let sha = if shape.attested_sha {
        "COALESCE(verified_head_sha, attested_sha)"
    } else {
        "verified_head_sha"
    };
    let ([id, thread], too_long) = id_columns(["node_id".to_owned(), thread.to_owned()]);
    let sql = format!(
        "SELECT {id}, {}, {}, {}, {thread}, {}, {too_long}, sort_key FROM fork_orch_plan_nodes
         WHERE plan_id = ?1 AND {live} LIMIT {}",
        window_sql("title", TITLE_BYTES),
        word_sql("kind"),
        word_sql("status"),
        clip_sql(&format!("CAST({sha} AS TEXT)"), 65),
        MAX_READ_NODES + 1
    );
    let query = Query {
        name: "plan_nodes",
        sql: &sql,
    };
    let losses = Losses::default();
    let rows = fork.rows(query, &[&plan_id], |row| {
        losses.names(row, 6)?;
        let Some(id) = row.get::<_, Option<String>>(0)? else {
            return Ok(None);
        };
        let sort_key = match row.get_ref(7)? {
            ValueRef::Integer(key) => key,
            _ => i64::MAX,
        };
        let node = RawNode {
            id,
            title: losses.title(row, 1)?.unwrap_or_default(),
            kind: text(row, 2)?,
            status: text(row, 3)?,
            thread: row.get(4)?,
            sha: row.get::<_, Option<String>>(5)?.filter(|sha| is_sha(sha)),
        };
        Ok(Some((sort_key, node)))
    })?;
    losses.warn("plan_nodes");
    Ok(rows)
}

/// One entry per row, None when the dependent's own id is over the limit.
fn read_edges(
    fork: &Reader<'_>,
    shape: &PlanShape,
    plan_id: &str,
) -> Result<Vec<Option<RawEdge>>, ReadError> {
    let (target, live, folds_unfinished) = if shape.compacted_into {
        (
            "COALESCE(dep.compacted_into, e.depends_on)",
            "child.compacted_into IS NULL",
            "(dep.compacted_into IS NOT NULL AND dep.status <> 'done')",
        )
    } else {
        ("e.depends_on", "1", "0")
    };
    let sql = format!(
        "SELECT DISTINCT {}, CASE WHEN NOT (dep.node_id IS NULL OR {folds_unfinished}) THEN {} END
         FROM fork_orch_plan_nodes child
         CROSS JOIN fork_orch_plan_edges e ON e.plan_id = child.plan_id AND e.node_id = child.node_id
         LEFT JOIN fork_orch_plan_nodes dep ON dep.plan_id = e.plan_id AND dep.node_id = e.depends_on
         WHERE child.plan_id = ?1 AND {live}
           AND (e.node_id = e.depends_on OR e.node_id <> {target}) LIMIT {}",
        id_sql("e.node_id"),
        id_sql(target),
        MAX_READ_EDGES + 1
    );
    let query = Query {
        name: "plan_edges",
        sql: &sql,
    };
    fork.rows(query, &[&plan_id], |row| {
        let node: Option<String> = row.get(0)?;
        let prerequisite = row.get(1)?;
        Ok(node.map(|node| RawEdge { node, prerequisite }))
    })
}

fn read_decisions(fork: &Reader<'_>, plan_id: &str) -> Result<Vec<RawDecision>, ReadError> {
    let ([id, node], too_long) = id_columns(["decision_id".to_owned(), "node_id".to_owned()]);
    let sql = format!(
        "SELECT {id}, {node}, {}, status = 'resolved', {}, {too_long} FROM fork_orch_plan_decisions
         WHERE plan_id = ?1
         ORDER BY CAST(substr(decision_id, 2) AS INTEGER) DESC, decision_id LIMIT {}",
        window_sql("question", TEXT_BYTES),
        window_sql("answer", TEXT_BYTES),
        MAX_READ_DECISIONS + 1
    );
    let query = Query {
        name: "plan_decisions",
        sql: &sql,
    };
    let losses = Losses::default();
    let mut decisions = fork.rows(query, &[&plan_id], |row| {
        losses.names(row, 5)?;
        let Some(id) = row.get::<_, Option<String>>(0)? else {
            return Ok(None);
        };
        Ok(Some(RawDecision {
            id,
            node: row.get(1)?,
            question: losses.text(row, 2, TEXT_BYTES)?.unwrap_or_default(),
            resolved: row.get(3)?,
            answer: losses.text(row, 4, TEXT_BYTES)?.unwrap_or_default(),
        }))
    })?;
    losses.warn("plan_decisions");
    if decisions.len() > MAX_READ_DECISIONS {
        decisions.truncate(MAX_READ_DECISIONS);
        tracing::warn!(
            reason = "umcode_plan_decisions_capped",
            found = count(fork, "fork_orch_plan_decisions", "1", plan_id)?,
            kept = MAX_READ_DECISIONS
        );
    }
    Ok(decisions.into_iter().flatten().collect())
}

/// The findings in display order and how many the source has; open ones are read first.
fn read_findings(
    fork: &Reader<'_>,
    shape: &PlanShape,
    plan_id: &str,
) -> Result<(Vec<RawFinding>, usize), ReadError> {
    let (node, join) = if shape.compacted_into {
        (
            "COALESCE(n.compacted_into, f.node_id)",
            "LEFT JOIN fork_orch_plan_nodes n ON n.plan_id = f.plan_id AND n.node_id = f.node_id",
        )
    } else {
        ("f.node_id", "")
    };
    let ([id, node, deferred_by], too_long) = id_columns([
        "f.finding_id".to_owned(),
        node.to_owned(),
        "f.deferred_by".to_owned(),
    ]);
    let losses = Losses::default();
    let mut rows = Vec::new();
    let mut cut = false;
    for settled in ["NOT IN", "IN"] {
        let room = MAX_READ_FINDINGS - rows.len();
        let sql = format!(
            "SELECT {id}, {}, {}, {node}, {}, {deferred_by}, {}, {too_long},
               CAST(substr(f.finding_id, 2) AS INTEGER) FROM fork_orch_plan_findings f {join}
             WHERE f.plan_id = ?1 AND f.status {settled} ('owner_deferred', 'verified_closed')
             ORDER BY f.finding_id LIMIT {}",
            word_sql("f.severity"),
            window_sql("f.summary", TITLE_BYTES),
            word_sql("f.status"),
            window_sql("f.note", TEXT_BYTES),
            room + 1
        );
        let query = Query {
            name: "plan_findings",
            sql: &sql,
        };
        let mut found = fork.rows(query, &[&plan_id], |row| {
            losses.names(row, 7)?;
            let Some(id) = row.get::<_, Option<String>>(0)? else {
                return Ok(None);
            };
            let finding = RawFinding {
                severity: text(row, 1)?,
                summary: losses.text(row, 2, TITLE_BYTES)?.unwrap_or_default(),
                node: row.get(3)?,
                status: text(row, 4)?,
                deferred_by: row.get(5)?,
                note: losses.text(row, 6, TEXT_BYTES)?.unwrap_or_default(),
            };
            let group = match finding.status.as_str() {
                "assigned" => 1,
                "owner_deferred" => 2,
                "verified_closed" => 3,
                _ => 0,
            };
            let number: i64 = row.get(8)?;
            Ok(Some((
                (group, finding.severity.clone(), number, id),
                finding,
            )))
        })?;
        cut |= found.len() > room;
        found.truncate(room);
        rows.append(&mut found);
    }
    losses.warn("plan_findings");
    let found = if cut {
        count(fork, "fork_orch_plan_findings", "1", plan_id)?
    } else {
        rows.len()
    };
    let mut keyed: Vec<_> = rows.into_iter().flatten().collect();
    keyed.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok((
        keyed.into_iter().map(|(_, finding)| finding).collect(),
        found,
    ))
}

/// Past the counting limit this is a lower bound, which is logged.
fn count(
    fork: &Reader<'_>,
    table: &'static str,
    filter: &str,
    plan_id: &str,
) -> Result<usize, ReadError> {
    let from = format!("FROM {table} WHERE plan_id = ?1 AND {filter}");
    let count = count_rows(fork, "plan_count", &from, &[&plan_id])?;
    if count.more {
        tracing::warn!(
            reason = "umcode_plan_not_counted",
            table,
            more_than = count.rows
        );
    }
    Ok(count.rows + usize::from(count.more))
}

/// A word of a closed set; a longer one is cut and then unknown.
fn word_sql(column: &str) -> String {
    clip_sql(&format!("CAST({column} AS TEXT)"), 32)
}

fn text(row: &Row<'_>, index: usize) -> rusqlite::Result<String> {
    Ok(row.get::<_, Option<String>>(index)?.unwrap_or_default())
}

fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}
