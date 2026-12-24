//! Published interface contracts and `contract:<name>@>=<v>` required-output checks.

use akort_proto::v1;

use super::pipelining::hooks::on_contract_published;
use super::{live_node, node_target};
use crate::error::{invalid, revision_conflict};
use crate::state::DaemonState;
use crate::storage::{Accepted, Decision, Tx};

const CONTRACT_UNMET: &str = "contract_unmet";
const CONTRACT_REQUIREMENT_INVALID: &str = "contract_requirement_invalid";
const REQUIRED_PREFIX: &str = "contract:";
const VERSION_SEPARATOR: &str = "@>=";

#[doc(hidden)]
pub fn contract_id(mission_id: &str, name: &str) -> String {
    format!("{mission_id}:{name}")
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains(VERSION_SEPARATOR)
        && !name.contains('@')
        && !name.chars().any(char::is_whitespace)
}

/// `PublishContract`: `expected_version` must equal the published version (0 when none); the new version is `expected_version + 1`.
pub fn publish_contract(tx: &mut Tx, request: &v1::PublishContractRequest) -> Decision {
    let node_id = node_target(&request.meta)?;
    live_node(tx, &node_id)?;
    let signature_ref = request.signature_ref.clone().ok_or_else(invalid)?;
    if !valid_name(&request.name) {
        return Err(invalid());
    }
    let mission_id = tx
        .internal_ref()
        .nodes
        .get(&node_id)
        .map(|meta| meta.mission_id.clone())
        .filter(|mission| !mission.is_empty())
        .ok_or_else(invalid)?;
    let id = contract_id(&mission_id, &request.name);
    let current = tx.get::<v1::Contract>(&id).map(|c| c.version);
    if request.expected_version != current.unwrap_or(0) {
        let rejection = revision_conflict(current.unwrap_or(0));
        return Err(match current {
            Some(version) => rejection.with_winner(tx.make_ref("contracts", &id, version)),
            None => rejection,
        });
    }
    let version = request.expected_version + 1;
    let reference = tx.make_ref("contracts", &id, version);
    tx.put(v1::Contract {
        r#ref: Some(reference.clone()),
        name: request.name.clone(),
        signature_ref: Some(signature_ref),
        publisher_node_id: node_id,
        version,
        mission_id: mission_id.clone(),
    });
    on_contract_published(tx, &mission_id, &request.name)?;
    Ok(Accepted::completed(version, Some(reference)))
}

/// `None`: not a contract output. `Some(None)`: a malformed contract requirement. Otherwise `(name, minimum version)`.
pub(super) fn parse_requirement(required_output: &str) -> Option<Option<(&str, u64)>> {
    let rest = required_output.strip_prefix(REQUIRED_PREFIX)?;
    let (name, minimum) = match rest.split_once(VERSION_SEPARATOR) {
        Some((name, version)) => (name, version.parse().ok()),
        None => (rest, Some(1)),
    };
    Some(
        minimum
            .filter(|_| valid_name(name))
            .map(|minimum| (name, minimum)),
    )
}

/// `(blocking contract id, published version, reason)` for each contract required output of `node_id` that is not yet satisfied.
fn unmet_requirements(state: &DaemonState, node_id: &str) -> Vec<(String, u64, &'static str)> {
    let mission_id = state
        .internal
        .nodes
        .get(node_id)
        .map(|meta| meta.mission_id.as_str())
        .unwrap_or_default();
    state
        .tables
        .edges
        .values()
        .filter(|edge| edge.dependent_id == node_id)
        .filter_map(|edge| {
            let Some((name, minimum)) = parse_requirement(&edge.required_output)? else {
                return Some((
                    contract_id(mission_id, &edge.required_output),
                    0,
                    CONTRACT_REQUIREMENT_INVALID,
                ));
            };
            let id = contract_id(mission_id, name);
            let published = state.get::<v1::Contract>(&id).map(|c| c.version);
            published
                .is_none_or(|published| published < minimum)
                .then(|| (id, published.unwrap_or(0), CONTRACT_UNMET))
        })
        .collect()
}

/// Whether every `contract:<name>@>=<v>` required output of `node_id` is published; the launchability predicate.
pub fn required_outputs_met(state: &DaemonState, node_id: &str) -> bool {
    unmet_requirements(state, node_id).is_empty()
}

/// Gate-core input: one blocker per unmet `contract:<name>@>=<v>` required output of `node_id`.
pub fn required_outputs_blockers(
    state: &DaemonState,
    env: &str,
    node_id: &str,
) -> Vec<v1::Blocker> {
    let mut out = Vec::new();
    for (id, published, reason) in unmet_requirements(state, node_id) {
        out.push(v1::Blocker {
            r#ref: Some(v1::Ref {
                kind: "blockers".to_owned(),
                id: format!("{node_id}:{reason}:{id}"),
                revision: 0,
                environment_id: env.to_owned(),
            }),
            blocked: Some(v1::Ref {
                kind: "plan_nodes".to_owned(),
                id: node_id.to_owned(),
                revision: 0,
                environment_id: env.to_owned(),
            }),
            blocking: Some(v1::Ref {
                kind: "contracts".to_owned(),
                id,
                revision: published,
                environment_id: env.to_owned(),
            }),
            reason_code: reason.to_owned(),
        });
    }
    out
}
