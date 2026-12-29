// SPDX-License-Identifier: AGPL-3.0-only
//! Reads the active fork plan of a root thread.
#![allow(dead_code)]

use rusqlite::Row;

use super::reader::{Query, ReadError, Reader, id_sql, warn_ids_too_long};

/// Four times Umcode's own limits; a larger plan is not read.
const MAX_READ_NODES: usize = 1_000;
const MAX_READ_EDGES: usize = 4_096;
const MAX_READ_DECISIONS: usize = 1_000;
const MAX_READ_FINDINGS: usize = 1_000;
const TITLE_CHARS: usize = 512;
const TEXT_CHARS: usize = 4_096;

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
    /// Rows in the source, including the ones that were not read.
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
        text_sql("title", TITLE_CHARS)
    );
    let query = Query {
        name: "plan",
        sql: &sql,
    };
    let Some((plan_id, title)) = fork.one(query, &[&top], |row| {
        Ok((row.get::<_, Option<String>>(0)?, text(row, 1)?))
    })?
    else {
        return Ok(None);
    };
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
    let nodes: Vec<RawNode> = node_rows.into_iter().flatten().collect();
    warn_ids_too_long("plan_nodes", found_nodes - nodes.len());

    let mut findings = read_findings(fork, shape, &plan_id)?;
    let mut found_findings = findings.len();
    if found_findings > MAX_READ_FINDINGS {
        findings.truncate(MAX_READ_FINDINGS);
        found_findings = count(fork, "fork_orch_plan_findings", "1", &plan_id)?;
    }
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

/// One entry per row, None for a row whose own id is over the limit.
fn read_nodes(
    fork: &Reader<'_>,
    shape: &PlanShape,
    live: &str,
    plan_id: &str,
) -> Result<Vec<Option<RawNode>>, ReadError> {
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
    let sql = format!(
        "SELECT {}, {}, {}, {}, {}, {} FROM fork_orch_plan_nodes
         WHERE plan_id = ?1 AND {live} ORDER BY sort_key, node_id LIMIT {}",
        id_sql("node_id"),
        text_sql("title", TITLE_CHARS),
        text_sql("kind", 32),
        text_sql("status", 32),
        id_sql(thread),
        text_sql(sha, 65),
        MAX_READ_NODES + 1
    );
    let query = Query {
        name: "plan_nodes",
        sql: &sql,
    };
    fork.rows(query, &[&plan_id], |row| {
        let Some(id) = row.get::<_, Option<String>>(0)? else {
            return Ok(None);
        };
        Ok(Some(RawNode {
            id,
            title: text(row, 1)?,
            kind: text(row, 2)?,
            status: text(row, 3)?,
            thread: row.get(4)?,
            sha: row.get::<_, Option<String>>(5)?.filter(|sha| is_sha(sha)),
        }))
    })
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
    let sql = format!(
        "SELECT {}, {}, {}, status = 'resolved', {} FROM fork_orch_plan_decisions
         WHERE plan_id = ?1
         ORDER BY CAST(substr(decision_id, 2) AS INTEGER) DESC, decision_id LIMIT {}",
        text_sql("decision_id", 32),
        id_sql("node_id"),
        text_sql("question", TEXT_CHARS),
        text_sql("answer", TEXT_CHARS),
        MAX_READ_DECISIONS + 1
    );
    let query = Query {
        name: "plan_decisions",
        sql: &sql,
    };
    let mut decisions = fork.rows(query, &[&plan_id], |row| {
        Ok(RawDecision {
            id: text(row, 0)?,
            node: row.get(1)?,
            question: text(row, 2)?,
            resolved: row.get(3)?,
            answer: text(row, 4)?,
        })
    })?;
    if decisions.len() > MAX_READ_DECISIONS {
        decisions.truncate(MAX_READ_DECISIONS);
        tracing::warn!(
            reason = "umcode_plan_decisions_capped",
            found = count(fork, "fork_orch_plan_decisions", "1", plan_id)?,
            kept = MAX_READ_DECISIONS
        );
    }
    Ok(decisions)
}

fn read_findings(
    fork: &Reader<'_>,
    shape: &PlanShape,
    plan_id: &str,
) -> Result<Vec<RawFinding>, ReadError> {
    let (node, join) = if shape.compacted_into {
        (
            "COALESCE(n.compacted_into, f.node_id)",
            "LEFT JOIN fork_orch_plan_nodes n ON n.plan_id = f.plan_id AND n.node_id = f.node_id",
        )
    } else {
        ("f.node_id", "")
    };
    let sql = format!(
        "SELECT {}, {}, {}, {}, {}, {} FROM fork_orch_plan_findings f {join}
         WHERE f.plan_id = ?1
         ORDER BY CASE f.status WHEN 'assigned' THEN 1 WHEN 'owner_deferred' THEN 2
             WHEN 'verified_closed' THEN 3 ELSE 0 END,
           f.severity, CAST(substr(f.finding_id, 2) AS INTEGER), f.finding_id LIMIT {}",
        text_sql("f.severity", 32),
        text_sql("f.summary", TITLE_CHARS),
        id_sql(node),
        text_sql("f.status", 32),
        text_sql("f.deferred_by", 32),
        text_sql("f.note", TEXT_CHARS),
        MAX_READ_FINDINGS + 1
    );
    let query = Query {
        name: "plan_findings",
        sql: &sql,
    };
    fork.rows(query, &[&plan_id], |row| {
        Ok(RawFinding {
            severity: text(row, 0)?,
            summary: text(row, 1)?,
            node: row.get(2)?,
            status: text(row, 3)?,
            deferred_by: row.get(4)?,
            note: text(row, 5)?,
        })
    })
}

fn count(
    fork: &Reader<'_>,
    table: &'static str,
    filter: &str,
    plan_id: &str,
) -> Result<usize, ReadError> {
    let sql = format!("SELECT count(*) FROM {table} WHERE plan_id = ?1 AND {filter}");
    let query = Query {
        name: "plan_count",
        sql: &sql,
    };
    let rows: Option<i64> = fork.one(query, &[&plan_id], |row| row.get(0))?;
    Ok(rows.map_or(0, |rows| usize::try_from(rows).unwrap_or(usize::MAX)))
}

fn text_sql(value: &str, chars: usize) -> String {
    format!("substr(CAST({value} AS TEXT), 1, {chars})")
}

fn text(row: &Row<'_>, index: usize) -> rusqlite::Result<String> {
    Ok(row.get::<_, Option<String>>(index)?.unwrap_or_default())
}

fn is_sha(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}
