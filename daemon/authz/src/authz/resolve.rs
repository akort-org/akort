use akort_proto::v1;
use rusqlite::{OptionalExtension, params};
use tonic::Status;

use super::scope::{canonical_agent_mission, canonical_node_mission, non_empty};
use super::transcript_scope::artifact_readable_by_mission;
use crate::error::DaemonError;
use crate::staging::{STAGED_BATCH_KIND, digest as staged_digest, target_key};
use crate::state::{DaemonState, ref_id};
use crate::transcript::Transcripts;

pub(super) fn require_live_node_in_mission(
    state: &DaemonState,
    mission_id: &str,
    node_id: &str,
) -> Result<(), Status> {
    if node_id.is_empty() {
        return Err(Status::permission_denied("target node_id is required"));
    }
    if state.get::<v1::PlanNode>(node_id).is_none() {
        return Err(Status::permission_denied(
            "target node not found in caller mission",
        ));
    }
    if canonical_node_mission(state, node_id) != Some(mission_id) {
        return Err(Status::permission_denied(
            "target node belongs to another mission",
        ));
    }
    Ok(())
}

pub(super) fn read_sealed_for_authz(
    sql: &rusqlite::Connection,
    state: &DaemonState,
    actor_principal: &str,
    reference: &v1::Ref,
    expected_purpose: v1::StagePurpose,
    consumer: &v1::Target,
) -> Result<Vec<u8>, Status> {
    if reference.kind != STAGED_BATCH_KIND || reference.id.is_empty() {
        return Err(Status::permission_denied("invalid staged batch reference"));
    }
    if !reference.environment_id.is_empty() && reference.environment_id != consumer.environment_id {
        return Err(Status::permission_denied(
            "staged batch environment mismatch",
        ));
    }
    let Some(binding) = state.internal.staged_bindings.get(&reference.id) else {
        return Err(Status::permission_denied(
            "staged batch binding not found for caller",
        ));
    };
    let thread_entity_only_ok = consumer.thread_id.is_some()
        && consumer.entity_id.is_some()
        && binding.target_key
            == target_key(&v1::Target {
                environment_id: consumer.environment_id.clone(),
                mission_id: None,
                thread_id: consumer.thread_id.clone(),
                entity_id: consumer.entity_id.clone(),
                ..Default::default()
            });
    let target_ok = binding.target_key.is_empty()
        || binding.target_key == target_key(consumer)
        || thread_entity_only_ok;
    if binding.principal_id != actor_principal
        || binding.environment_id != consumer.environment_id
        || !target_ok
    {
        return Err(Status::permission_denied(
            "staged batch binding does not match caller or target",
        ));
    }
    let row: Option<(i32, String, Vec<u8>)> = sql
        .query_row(
            "SELECT purpose, digest, body FROM staged_batches WHERE batch_id = ?1",
            params![reference.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(DaemonError::from)?;
    let Some((purpose, saved_digest, body)) = row else {
        return Err(Status::permission_denied("staged batch not sealed"));
    };
    if purpose != expected_purpose as i32 || staged_digest(&body) != saved_digest {
        return Err(Status::permission_denied(
            "staged batch purpose or digest mismatch",
        ));
    }
    Ok(body)
}

pub(super) fn authorize_agent_artifact_ref(
    sql: Option<&rusqlite::Connection>,
    state: &DaemonState,
    mission_id: &str,
    agent_id: &str,
    actor_principal: &str,
    target: &v1::Target,
    reference: &v1::Ref,
) -> Result<(), Status> {
    if !reference.environment_id.is_empty() && reference.environment_id != target.environment_id {
        return Err(Status::permission_denied(
            "artifact reference environment mismatch",
        ));
    }
    if reference.id.is_empty() {
        return Ok(());
    }
    if reference.kind == STAGED_BATCH_KIND {
        let Some(binding) = state.internal.staged_bindings.get(&reference.id) else {
            return Err(Status::permission_denied(
                "staged batch binding not found for caller",
            ));
        };
        if binding.principal_id != actor_principal
            || binding.environment_id != target.environment_id
        {
            return Err(Status::permission_denied(
                "staged batch reference does not belong to caller",
            ));
        }
        return Ok(());
    }
    let base_id = reference.id.split('/').next().unwrap_or(&reference.id);
    if let Some(artifact) = state
        .get::<v1::Artifact>(&reference.id)
        .or_else(|| state.get::<v1::Artifact>(base_id))
    {
        let transcripts = sql.map(Transcripts::new);
        if !artifact_readable_by_mission(state, transcripts, mission_id, agent_id, artifact) {
            return Err(Status::permission_denied(
                "referenced artifact is outside caller mission scope",
            ));
        }
    } else if state.get::<v1::Chunk>(&reference.id).is_some() {
        return Err(Status::permission_denied(
            "referenced chunk has no readable parent artifact",
        ));
    }
    Ok(())
}

fn lookup_live_watcher_by_entity<'a>(
    state: &'a DaemonState,
    eid: &str,
) -> Option<(&'a str, Option<&'a str>)> {
    state
        .tables
        .watchers
        .get_key_value(eid)
        .map(|(wid, watcher)| {
            (
                wid.as_str(),
                canonical_agent_mission(state, &watcher.root_id),
            )
        })
        .or_else(|| {
            state
                .tables
                .watchers
                .iter()
                .find(|(_, watcher)| watcher.root_id == eid)
                .map(|(wid, watcher)| {
                    (
                        wid.as_str(),
                        canonical_agent_mission(state, &watcher.root_id),
                    )
                })
        })
}

fn lookup_removed_watcher_by_entity<'a>(
    state: &'a DaemonState,
    eid: &str,
) -> Option<(&'a str, &'a str)> {
    if !state.tables.watchers.contains_key(eid)
        && let Some((wid, mission)) = state.internal.removed_watcher_missions.get_key_value(eid)
        && !mission.is_empty()
    {
        return Some((wid.as_str(), mission.as_str()));
    }
    let mut matches = state
        .internal
        .removed_watcher_targets
        .iter()
        .filter_map(|(wid, meta)| {
            if state.tables.watchers.contains_key(wid.as_str()) || meta.root_id != eid {
                return None;
            }
            state
                .internal
                .removed_watcher_missions
                .get(wid)
                .filter(|mission| !mission.is_empty())
                .map(|mission| (wid.as_str(), mission.as_str()))
        });
    let first = matches.next()?;
    if matches.any(|(_, mission)| mission != first.1) {
        return None;
    }
    Some(first)
}

fn lookup_live_watcher_by_rule<'a>(
    state: &'a DaemonState,
    rid: &str,
) -> Option<(&'a str, Option<&'a str>)> {
    state
        .tables
        .watchers
        .iter()
        .find(|(_, watcher)| ref_id(&watcher.rule_ref) == rid)
        .map(|(wid, watcher)| {
            (
                wid.as_str(),
                canonical_agent_mission(state, &watcher.root_id),
            )
        })
}

fn lookup_removed_watcher_by_rule<'a>(
    state: &'a DaemonState,
    rid: &str,
    preferred_wid: Option<&str>,
) -> Option<(&'a str, &'a str)> {
    if let Some(wid) = preferred_wid
        && !state.tables.watchers.contains_key(wid)
        && state
            .internal
            .removed_watcher_targets
            .get(wid)
            .is_some_and(|meta| !meta.rule_id.is_empty() && meta.rule_id == rid)
        && let Some((stored_wid, mission)) =
            state.internal.removed_watcher_missions.get_key_value(wid)
        && !mission.is_empty()
    {
        return Some((stored_wid.as_str(), mission.as_str()));
    }
    let mut matches = state
        .internal
        .removed_watcher_targets
        .iter()
        .filter_map(|(wid, meta)| {
            if state.tables.watchers.contains_key(wid.as_str())
                || meta.rule_id.is_empty()
                || meta.rule_id != rid
            {
                return None;
            }
            state
                .internal
                .removed_watcher_missions
                .get(wid)
                .filter(|mission| !mission.is_empty())
                .map(|mission| (wid.as_str(), mission.as_str()))
        });
    let first = matches.next()?;
    if matches.any(|(_, mission)| mission != first.1) {
        return None;
    }
    Some(first)
}

pub(super) fn resolve_canonical_watcher<'a>(
    state: &'a DaemonState,
    target: &v1::Target,
    rule_ref: Option<&v1::Ref>,
    allow_removed: bool,
) -> Result<(&'a str, Option<&'a str>), Status> {
    if let Some(rule) = rule_ref
        && !rule.environment_id.is_empty()
        && rule.environment_id != target.environment_id
    {
        return Err(Status::permission_denied(
            "watcher rule_ref environment mismatch",
        ));
    }
    let by_entity = match non_empty(target.entity_id.as_ref()) {
        Some(eid) => {
            let found = lookup_live_watcher_by_entity(state, eid).or_else(|| {
                allow_removed
                    .then(|| lookup_removed_watcher_by_entity(state, eid))
                    .flatten()
                    .map(|(wid, mission)| (wid, Some(mission)))
            });
            if found.is_none() {
                return Err(Status::permission_denied("unknown watcher target"));
            }
            found
        }
        None => None,
    };
    let rule_id = rule_ref.map(|r| r.id.as_str()).filter(|id| !id.is_empty());
    let preferred_wid = by_entity.map(|(wid, _)| wid);
    let by_rule = rule_id.and_then(|rid| {
        lookup_live_watcher_by_rule(state, rid).or_else(|| {
            allow_removed
                .then(|| lookup_removed_watcher_by_rule(state, rid, preferred_wid))
                .flatten()
                .map(|(wid, mission)| (wid, Some(mission)))
        })
    });
    if let (Some((wid1, _)), Some((wid2, _))) = (by_entity, by_rule)
        && wid1 != wid2
    {
        return Err(Status::permission_denied(
            "conflicting watcher target and rule_ref",
        ));
    }
    by_entity
        .or(by_rule)
        .ok_or_else(|| Status::permission_denied("watcher target not found"))
}

pub(super) fn resolve_pr_for_thread<'a>(
    state: &'a DaemonState,
    thread_id: &str,
    target: &v1::Target,
) -> Result<(&'a v1::ReviewThread, &'a v1::PullRequest), Status> {
    if thread_id.is_empty() {
        return Err(Status::permission_denied("PR review thread_id is required"));
    }
    let thread = state
        .get::<v1::ReviewThread>(thread_id)
        .ok_or_else(|| Status::permission_denied("PR review thread not found"))?;
    let pr = state
        .get::<v1::PullRequest>(&thread.pr_id)
        .ok_or_else(|| Status::permission_denied("PR for review thread not found"))?;
    if let Some(eid) = non_empty(target.entity_id.as_ref())
        && eid != thread_id
        && eid != thread.pr_id
    {
        return Err(Status::permission_denied(
            "PR thread target entity_id does not match canonical PR or thread",
        ));
    }
    if let Some(nid) = non_empty(target.node_id.as_ref())
        && (pr.lane_id.is_empty() || nid != pr.lane_id)
    {
        return Err(Status::permission_denied(
            "PR thread target node_id does not match canonical PR lane",
        ));
    }
    Ok((thread, pr))
}
