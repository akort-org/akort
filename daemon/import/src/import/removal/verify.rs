// SPDX-License-Identifier: AGPL-3.0-only
//! Refuses a removal once anything the import created was changed, rebound or gained work.

use std::collections::HashSet;
use std::path::Path;

use akort_proto::v1;

use crate::docs::{REPO_BINDING_KIND, bound_root};
use crate::error::{Rejection, gate_blocked, unsupported};
use crate::harness::workspace::DIR_BINDING_KIND;
use crate::import::source::SourceKind;
use crate::import::store::ImportRow;
use crate::import::{
    AGENTS, IMPORT_THREAD_PREFIX, MCP_SERVERS, MISSIONS, PINS, PROJECTS, TRANSCRIPT,
};
use crate::storage::Tx;

pub(super) fn verify_removable(tx: &Tx, row: &ImportRow, copy: &v1::Ref) -> Result<(), Rejection> {
    let mut created_missions: HashSet<&str> = HashSet::new();
    let mut created_pins: HashSet<&str> = HashSet::new();
    let mut created_transcripts: HashSet<&str> = HashSet::new();

    for created in &row.record.created {
        let current = match created.kind.as_str() {
            PROJECTS => tx
                .get::<v1::Project>(&created.id)
                .and_then(|p| p.r#ref.clone()),
            MISSIONS => {
                created_missions.insert(created.id.as_str());
                tx.get::<v1::Mission>(&created.id)
                    .and_then(|m| m.r#ref.clone())
            }
            AGENTS => tx
                .get::<v1::Agent>(&created.id)
                .and_then(|a| a.r#ref.clone()),
            PINS => {
                created_pins.insert(created.id.as_str());
                tx.get::<v1::Pin>(&created.id).and_then(|p| p.r#ref.clone())
            }
            TRANSCRIPT => {
                created_transcripts.insert(created.id.as_str());
                let row = tx.transcripts().get(&created.id);
                row.map_err(crate::transcript::unreadable)?
                    .and_then(|t| t.r#ref)
            }
            MCP_SERVERS => tx
                .get::<v1::McpServer>(&created.id)
                .and_then(|s| s.r#ref.clone()),
            _ => None,
        };
        if current.map(|r| r.revision) != Some(created.revision) {
            return Err(gate_blocked(created.clone(), 1));
        }
    }

    for created in &row.record.created {
        if created.kind == AGENTS
            && tx.get::<v1::Pin>(&created.id).is_some()
            && !created_pins.contains(created.id.as_str())
        {
            return Err(gate_blocked(created.clone(), 1));
        }
    }

    for created in &row.record.created {
        if created.kind == MISSIONS {
            verify_mission_removable(tx, created, &created_transcripts)?;
        }
    }

    if row.kind == SourceKind::Session {
        let thread_id = format!("{IMPORT_THREAD_PREFIX}{}", row.id);
        let extra = extra_transcripts(tx, &thread_id, &created_transcripts)?;
        if extra > 0 {
            return Err(gate_blocked(copy.clone(), extra));
        }
    }

    for created in &row.record.created {
        if created.kind == PROJECTS {
            verify_project_removable(tx, created, &created_missions)?;
        }
    }
    Ok(())
}

/// How many of the thread's rows the import did not create.
pub(super) fn extra_transcripts(
    tx: &Tx,
    thread_id: &str,
    created: &HashSet<&str>,
) -> Result<u64, Rejection> {
    let ids = tx.transcripts().thread_item_ids(thread_id);
    let ids = ids.map_err(crate::transcript::unreadable)?;
    Ok(ids
        .iter()
        .filter(|id| !created.contains(id.as_str()))
        .count() as u64)
}

fn verify_mission_removable(
    tx: &Tx,
    mission_ref: &v1::Ref,
    created_transcripts: &HashSet<&str>,
) -> Result<(), Rejection> {
    let mission_id = &mission_ref.id;
    let mission = tx
        .get::<v1::Mission>(mission_id)
        .ok_or_else(|| gate_blocked(mission_ref.clone(), 1))?;
    let root_id = &mission.root_id;
    let root_thread_id = format!("thread-{root_id}");

    let child_agents = tx
        .internal_ref()
        .agents
        .iter()
        .filter(|(agent_id, meta)| meta.mission_id == *mission_id && *agent_id != root_id)
        .count() as u64;
    if child_agents > 0
        || tx
            .rows::<v1::Agent>()
            .values()
            .any(|agent| agent.parent_id.as_deref() == Some(root_id.as_str()))
        || tx
            .get::<v1::Agent>(root_id)
            .is_some_and(|root| root.child_count > 0)
    {
        return Err(gate_blocked(mission_ref.clone(), child_agents.max(1)));
    }

    let mission_nodes = tx
        .internal_ref()
        .nodes
        .node_ids_for_mission(mission_id)
        .count() as u64;
    if mission_nodes > 0
        || tx
            .rows::<v1::PlanNode>()
            .values()
            .any(|node| node.owner == *root_id)
    {
        return Err(gate_blocked(mission_ref.clone(), mission_nodes.max(1)));
    }

    if tx
        .rows::<v1::Wave>()
        .values()
        .any(|wave| wave.parent_id == *root_id)
    {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx.rows::<v1::OwnerRequest>().values().any(|req| {
        req.source_id == *root_id
            || req.source_id == *mission_id
            || req.source_mission_id.as_deref() == Some(mission_id.as_str())
    }) {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx.rows::<v1::PullRequest>().values().any(|pr| {
        pr.lane_id == *root_id
            || pr.lane_id == *mission_id
            || tx
                .internal_ref()
                .nodes
                .node_ids_for_mission(mission_id)
                .any(|node_id| node_id == pr.lane_id)
    }) {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx
        .rows::<v1::QueueItem>()
        .values()
        .any(|item| item.thread_id == root_thread_id)
    {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx
        .rows::<v1::Todo>()
        .values()
        .any(|todo| todo.agent_id == *root_id)
    {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    if tx
        .rows::<v1::Watcher>()
        .values()
        .any(|watcher| watcher.root_id == *root_id)
    {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    let extra = extra_transcripts(tx, &root_thread_id, created_transcripts)?;
    if extra > 0 {
        return Err(gate_blocked(mission_ref.clone(), extra));
    }

    if tx.internal_ref().agents.get(root_id).is_some_and(|meta| {
        meta.active_attempt.is_some() || !meta.system_inbox.is_empty() || meta.wake_send.is_some()
    }) {
        return Err(gate_blocked(mission_ref.clone(), 1));
    }

    let pending_outbox: i64 = tx
        .sql()
        .query_row(
            "SELECT COUNT(*) FROM outbox
             WHERE state != 'done'
               AND ((target_kind = 'agents' AND target_id = ?1)
                 OR (target_kind = 'missions' AND target_id = ?2))",
            rusqlite::params![root_id, mission_id],
            |row| row.get(0),
        )
        .map_err(|_| unsupported())?;
    if pending_outbox > 0 {
        return Err(gate_blocked(mission_ref.clone(), pending_outbox as u64));
    }

    let live_sessions: i64 = tx
        .sql()
        .query_row(
            "SELECT COUNT(*) FROM session_handles WHERE agent_id = ?1 AND state != 'closed'",
            rusqlite::params![root_id],
            |row| row.get(0),
        )
        .map_err(|_| unsupported())?;
    if live_sessions > 0 {
        return Err(gate_blocked(mission_ref.clone(), live_sessions as u64));
    }

    Ok(())
}

fn verify_project_removable(
    tx: &Tx,
    project_ref: &v1::Ref,
    created_missions: &HashSet<&str>,
) -> Result<(), Rejection> {
    let project_id = &project_ref.id;
    let project = tx
        .get::<v1::Project>(project_id)
        .ok_or_else(|| gate_blocked(project_ref.clone(), 1))?;
    let extra_missions = tx
        .rows::<v1::Mission>()
        .iter()
        .filter(|(mid, mission)| {
            mission.project_id == *project_id && !created_missions.contains(mid.as_str())
        })
        .count() as u64;
    if extra_missions > 0 {
        return Err(gate_blocked(project_ref.clone(), extra_missions));
    }
    if tx
        .rows::<v1::PullRequest>()
        .values()
        .any(|pr| pr.repo_id == *project_id)
    {
        return Err(gate_blocked(project_ref.clone(), 1));
    }
    let bound = bound_root(tx.sql(), project_id).map_err(|_| unsupported())?;
    let expected_workspace = project.workspace_ref.as_ref();
    let expects_binding = expected_workspace
        .is_some_and(|w| matches!(w.kind.as_str(), REPO_BINDING_KIND | DIR_BINDING_KIND));
    if expects_binding {
        let expected_id = expected_workspace.map(|w| w.id.as_str());
        if bound.as_deref().and_then(Path::to_str) != expected_id {
            return Err(gate_blocked(project_ref.clone(), 1));
        }
    } else if bound.is_some() {
        return Err(gate_blocked(project_ref.clone(), 1));
    }
    Ok(())
}
