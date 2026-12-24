use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use crate::error::{invalid, issue, revision_conflict};
use crate::fsutil::canonical_path;
use crate::state::DaemonState;

/// Project of a command/read target: `project_id`, else the mission's project.
#[doc(hidden)]
pub fn project_for_target(state: &DaemonState, target: Option<&v1::Target>) -> Option<String> {
    let target = target?;
    if let Some(project) = target.project_id.as_deref().filter(|p| !p.is_empty()) {
        return Some(project.to_owned());
    }
    let mission = target.mission_id.as_deref()?;
    state
        .get::<v1::Mission>(mission)
        .map(|m| m.project_id.clone())
        .filter(|p| !p.is_empty())
}

#[doc(hidden)]
pub fn meta(meta: &Option<v1::CommandMeta>) -> Result<&v1::CommandMeta, crate::error::Rejection> {
    meta.as_ref().ok_or_else(invalid)
}

#[doc(hidden)]
pub fn target(
    meta_field: &Option<v1::CommandMeta>,
) -> Result<&v1::Target, crate::error::Rejection> {
    meta(meta_field)?.target.as_ref().ok_or_else(invalid)
}

#[doc(hidden)]
pub fn required(value: Option<&String>) -> Result<String, crate::error::Rejection> {
    value.filter(|v| !v.is_empty()).cloned().ok_or_else(invalid)
}

#[doc(hidden)]
pub fn expect_revision(
    meta_field: &Option<v1::CommandMeta>,
    current: u64,
) -> Result<(), crate::error::Rejection> {
    if meta(meta_field)?.expected_revision == current {
        Ok(())
    } else {
        Err(revision_conflict(current))
    }
}

#[doc(hidden)]
pub fn enum_field<E: TryFrom<i32>>(
    field: &'static str,
    raw: Option<i32>,
) -> Result<E, crate::error::Rejection> {
    akort_proto::require_enum(field, raw).map_err(|_| invalid())
}

#[doc(hidden)]
pub fn revision(value: &Option<v1::Ref>) -> u64 {
    value.as_ref().map(|r| r.revision).unwrap_or_default()
}

/// Increments the revision on a row's `Ref`, returning the new revision.
#[doc(hidden)]
pub fn bump(value: &mut Option<v1::Ref>) -> u64 {
    let r = value.get_or_insert_with(Default::default);
    r.revision += 1;
    r.revision
}

#[doc(hidden)]
pub fn mission_of_agent(state: &DaemonState, agent_id: &str) -> Option<String> {
    state
        .internal
        .agents
        .get(agent_id)
        .map(|meta| meta.mission_id.clone())
}

#[doc(hidden)]
pub fn pause_phase(mission: &v1::Mission) -> v1::PausePhase {
    mission
        .pause_phase
        .and_then(|raw| v1::PausePhase::try_from(raw).ok())
        .unwrap_or(v1::PausePhase::Live)
}

#[doc(hidden)]
pub fn descendants(state: &DaemonState, root_id: &str) -> Vec<(String, u32)> {
    let mut children: std::collections::BTreeMap<&str, Vec<&str>> = Default::default();
    for (id, agent) in &state.tables.agents {
        if let Some(parent) = agent.parent_id.as_deref() {
            children.entry(parent).or_default().push(id.as_str());
        }
    }
    let mut out = vec![(root_id.to_owned(), 0)];
    let mut index = 0;
    while index < out.len() {
        let (id, depth) = out[index].clone();
        if let Some(kids) = children.get(id.as_str()) {
            for kid in kids {
                out.push(((*kid).to_owned(), depth + 1));
            }
        }
        index += 1;
    }
    out
}

#[doc(hidden)]
pub fn node_target(
    meta_field: &Option<v1::CommandMeta>,
) -> Result<String, crate::error::Rejection> {
    required(target(meta_field)?.node_id.as_ref())
}

/// A grant scope: a canonical file path, or a canonical directory keeping its trailing `/` marker.
pub fn canonical_scope(path: &str) -> Option<String> {
    let canonical = canonical_path(path)?;
    Some(if path.ends_with('/') {
        canonical + "/"
    } else {
        canonical
    })
}

#[doc(hidden)]
pub fn is_node_archived(
    sql: &rusqlite::Connection,
    node_id: &str,
) -> Result<bool, crate::error::Rejection> {
    sql.query_row(
        "SELECT 1 FROM archived_plan_nodes WHERE node_id = ?1 LIMIT 1",
        params![node_id],
        |_| Ok(()),
    )
    .optional()
    .map(|found| found.is_some())
    .map_err(|_| issue(IssueCode::Unsupported))
}
