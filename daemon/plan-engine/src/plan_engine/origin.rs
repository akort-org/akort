//! Whether the owner asked for a plan step. Anything that does not prove it is an extra step, which is stored as unset.

use akort_daemon_mission::mission::owner_words::{self, Refusal};
use akort_proto::v1;
use rusqlite::Connection;

use crate::authz::ActorKind;
use crate::daemon::Actor;
use crate::state::DaemonState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Mark {
    Extra,
    /// With the row of `asked_messages` that was quoted, `None` when the owner changed the plan directly.
    Asked(Option<String>),
}

impl Mark {
    pub(super) fn of(node: &v1::PlanNode) -> Self {
        match node.origin() {
            v1::PlanNodeOrigin::Asked => Self::Asked(node.asked_item_id.clone()),
            v1::PlanNodeOrigin::Unspecified => Self::Extra,
        }
    }

    pub(super) fn stamp(self, node: &mut v1::PlanNode) {
        if let Self::Asked(item_id) = self {
            node.origin = Some(v1::PlanNodeOrigin::Asked as i32);
            node.asked_item_id = item_id;
        }
    }
}

/// The mark of the steps one request adds, and why its quote does not count; without a `request_id` nothing is spent.
pub(super) fn of_request(
    sql: &Connection,
    actor: &Actor,
    mission_id: &str,
    quote: Option<&str>,
    request_id: Option<&str>,
) -> (Mark, Option<&'static str>) {
    if owner_words::is_owner(&actor.kind) {
        return (Mark::Asked(None), None);
    }
    let Some(quote) = quote else {
        return (Mark::Extra, None);
    };
    match spend(sql, mission_id, quote, request_id) {
        Ok(item_id) => (Mark::Asked(Some(item_id)), None),
        Err(refusal) => {
            tracing::warn!(mission_id, ?refusal, "a quote does not count");
            (Mark::Extra, Some(refusal.reason()))
        }
    }
}

fn spend(
    sql: &Connection,
    mission_id: &str,
    quote: &str,
    request_id: Option<&str>,
) -> Result<String, Refusal> {
    let item_id = owner_words::find_quoted(sql, mission_id, quote)?;
    if let Some(request_id) = request_id {
        owner_words::use_up(sql, &item_id, request_id)?;
    }
    Ok(item_id)
}

/// A part of an unfinished asked step is asked too: `actor` owns that step and its planned files hold all of `files`.
pub(super) fn of_split(
    state: &DaemonState,
    actor: &Actor,
    steps: &[String],
    repo_id: &str,
    files: &[String],
) -> Mark {
    let ActorKind::Agent { agent_id, .. } = &actor.kind else {
        return Mark::Extra;
    };
    if files.is_empty() {
        return Mark::Extra;
    }
    let nodes = &state.internal.nodes;
    let open = |id: &&String| nodes.get(id.as_str()).is_some_and(|meta| !meta.done);
    steps
        .iter()
        .filter(open)
        .filter_map(|id| {
            let node = state.get::<v1::PlanNode>(id)?;
            let spec = state.internal.node_specs.get(id)?;
            let planned = &spec.planned_owned_files;
            let is_part = files
                .iter()
                .all(|file| planned.iter().any(|path| holds(path, file)));
            (node.owner == *agent_id && spec.repo_id == repo_id && is_part).then(|| Mark::of(node))
        })
        .find(|mark| *mark != Mark::Extra)
        .unwrap_or(Mark::Extra)
}

/// Only a planned folder, which ends in `/`, holds more than itself; `grants::path_covers` ignores that mark.
fn holds(planned: &str, file: &str) -> bool {
    planned == file || (planned.ends_with('/') && file.starts_with(planned))
}
