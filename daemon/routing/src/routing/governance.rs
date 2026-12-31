// SPDX-License-Identifier: AGPL-3.0-only
//! Track 4B §1 strict model and quota governance: one gate for every pre-dispatch path, approvals bound to the
//! exact resolved tuple in `model_approval_bindings`, consumed once at dispatch, and executed-model verification.

use std::collections::BTreeSet;

use akort_proto::v1;
use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::accounts::{self, AccountError};
use crate::authz::CanonicalRole;
use crate::capacity::InFlight;
use crate::error::{GuardrailEvent, GuardrailKind, Rejection};
use crate::state::{AccountEndpoint, DaemonState, SecretRef};
use crate::storage::{ResolvedSpawn, consume_model_approval, verify_model_approval_grant};

/// F196/F226: the stored form of an absent reasoning effort; no adapter effort can be spelled with angle brackets.
pub const NO_REASONING_EFFORT: &str = "<absent>";
/// The revision of a built-in default policy; `put_policy` starts explicit rows above it so they stale default approvals.
pub const DEFAULT_POLICY_REVISION: u64 = 1;
/// Scarce tiers that need the owner when no `model_approval_policies` row exists.
pub const SCARCE_TIER_MODELS: &[&str] = &["gpt-6.3-astra"];
/// The adapter whose dispatch target is the account key and its endpoint rather than a pool or harness alias.
pub const LOCAL_V1_ADAPTER: &str = "local-v1";
/// Normalized key stems that would choose a model, provider, effort or account around the role chain.
const OVERRIDE_STEMS: &[&str] = &[
    "model",
    "provider",
    "effort",
    "reasoning",
    "harness",
    "adapter",
    "account",
    "endpoint",
];
/// Normalized keys that would name a pool or route outside `route_ref`.
const OVERRIDE_EXACT: &[&str] = &[
    "pool",
    "pools",
    "poolkey",
    "poolid",
    "routekey",
    "routespec",
    "routetarget",
];
/// The only fields a raw `route_ref` object may carry.
const ROUTE_REF_FIELDS: &[&str] = &["kind", "id", "revision", "environment_id"];

#[derive(Debug, thiserror::Error)]
pub enum GovernanceError {
    #[error("governance field {0} is empty, padded or invalid")]
    InvalidTuple(&'static str),
    #[error("the approval is stale, already used, or does not match this dispatch")]
    Stale,
    #[error("dispatch refused: {0}")]
    Rejected(RejectReason),
    /// A strict role or policy-gated model ran something other than its authorized model; the turn must stop.
    #[error("executed model {} differs from authorized {}", .0.executed_model, .0.authorized_model)]
    ExecutedModelMismatch(Box<ExecutedModelMismatch>),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

/// An identifier taken exactly as given: non-empty and never padded, so nothing is trimmed silently.
#[doc(hidden)]
pub fn exact_id<'s>(field: &'static str, value: &'s str) -> Result<&'s str, GovernanceError> {
    if value.is_empty() || value.trim() != value {
        Err(GovernanceError::InvalidTuple(field))
    } else {
        Ok(value)
    }
}

/// Like [`exact_id`] but admits the empty value (an unset environment id).
fn exact_or_empty<'s>(field: &'static str, value: &'s str) -> Result<&'s str, GovernanceError> {
    if value.is_empty() {
        Ok(value)
    } else {
        exact_id(field, value)
    }
}

/// F225: the one validated (role, model) policy key used by every policy read, write and evaluation.
pub fn policy_key<'s>(
    role: &'s str,
    model: &'s str,
) -> Result<(&'s str, &'s str), GovernanceError> {
    Ok((exact_id("role", role)?, exact_id("model", model)?))
}

/// The canonical reasoning effort: absent and `""` become [`NO_REASONING_EFFORT`]; padded or sentinel values are refused.
pub fn canonical_effort(effort: Option<&str>) -> Result<String, GovernanceError> {
    match effort {
        None | Some("") => Ok(NO_REASONING_EFFORT.to_owned()),
        Some(NO_REASONING_EFFORT) => Err(GovernanceError::InvalidTuple("reasoning_effort")),
        Some(effort) => Ok(exact_id("reasoning_effort", effort)?.to_owned()),
    }
}

/// A stable Local /v1 endpoint identity: the URL and the secret reference, never the secret value.
pub fn endpoint_fingerprint(endpoint: &AccountEndpoint) -> String {
    let (secret_kind, secret_name) = match &endpoint.secret {
        None => ("none", ""),
        Some(SecretRef::Env(name)) => ("env", name.as_str()),
        Some(SecretRef::File(path)) => ("file", path.as_str()),
    };
    let mut hasher = Sha256::new();
    for field in [endpoint.url.as_str(), secret_kind, secret_name] {
        hasher.update((field.len() as u64).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn execution_mode(route: &v1::RouteTarget) -> Result<&'static str, GovernanceError> {
    match route.execution_mode {
        None => Ok("unspecified"),
        Some(raw) => v1::RouteExecutionMode::try_from(raw)
            .map(|mode| mode.as_str_name())
            .map_err(|_| GovernanceError::InvalidTuple("execution_mode")),
    }
}

/// The route identity an approval binds, as a JSON array so no field can bleed into another.
fn route_spec(
    route: &v1::RouteTarget,
    adapter_key: &str,
    account_id: &str,
    endpoint_fingerprint: Option<&str>,
) -> Result<String, GovernanceError> {
    let adapter = exact_id("adapter_key", adapter_key)?;
    let environment = exact_or_empty("environment_id", &route.environment_id)?;
    let mode = execution_mode(route)?;
    let parts = if adapter == LOCAL_V1_ADAPTER {
        let fingerprint = exact_id(
            "endpoint_fingerprint",
            endpoint_fingerprint.ok_or(GovernanceError::InvalidTuple("endpoint_fingerprint"))?,
        )?;
        vec![adapter, environment, mode, account_id, fingerprint]
    } else {
        if endpoint_fingerprint.is_some() {
            return Err(GovernanceError::InvalidTuple("endpoint_fingerprint"));
        }
        vec![
            adapter,
            environment,
            mode,
            exact_id("harness_key", &route.harness_key)?,
            exact_id("pool_key", &route.pool_key)?,
        ]
    };
    Ok(Value::from(parts).to_string())
}

/// The exact resolved spawn an owner approval covers; built only through [`ApprovalTuple::new`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalTuple {
    route_spec: String,
    selected_model: String,
    reasoning_effort: String,
    account_id: String,
    account_generation: u64,
    policy_revision: u64,
}

impl ApprovalTuple {
    /// `endpoint_fingerprint` is required for Local /v1 (see [`endpoint_fingerprint`]) and refused elsewhere.
    pub fn new(
        route: &v1::RouteTarget,
        adapter_key: &str,
        dispatch_account_key: &str,
        endpoint_fingerprint: Option<&str>,
        account_generation: u64,
        policy_revision: u64,
    ) -> Result<Self, GovernanceError> {
        let account_id = exact_id("account_id", dispatch_account_key)?;
        if account_generation == 0 {
            return Err(GovernanceError::InvalidTuple("account_generation"));
        }
        if policy_revision == 0 {
            return Err(GovernanceError::InvalidTuple("policy_revision"));
        }
        Ok(Self {
            route_spec: route_spec(route, adapter_key, account_id, endpoint_fingerprint)?,
            selected_model: exact_id("selected_model", &route.model_key)?.to_owned(),
            reasoning_effort: canonical_effort(route.effort_key.as_deref())?,
            account_id: account_id.to_owned(),
            account_generation,
            policy_revision,
        })
    }

    /// Rebuilds the tuple from an owner card's binding; the stored absent-effort sentinel is accepted as-is.
    pub fn from_binding(binding: &v1::ModelApprovalBinding) -> Result<Self, GovernanceError> {
        exact_id("role_key", &binding.role_key)?;
        let effort = if binding.reasoning_effort == NO_REASONING_EFFORT {
            NO_REASONING_EFFORT.to_owned()
        } else {
            canonical_effort(Some(&binding.reasoning_effort))?
        };
        if binding.account_generation == 0 {
            return Err(GovernanceError::InvalidTuple("account_generation"));
        }
        if binding.policy_revision == 0 {
            return Err(GovernanceError::InvalidTuple("policy_revision"));
        }
        Ok(Self {
            route_spec: exact_id("route_spec", &binding.route_spec)?.to_owned(),
            selected_model: exact_id("selected_model", &binding.selected_model)?.to_owned(),
            reasoning_effort: effort,
            account_id: exact_id("account_id", &binding.account_id)?.to_owned(),
            account_generation: binding.account_generation,
            policy_revision: binding.policy_revision,
        })
    }

    fn for_input(
        input: &GovernanceInput<'_>,
        account_generation: u64,
        policy_revision: u64,
    ) -> Result<Self, GovernanceError> {
        Self::new(
            input.route,
            input.adapter_key,
            input.dispatch_account_key,
            input.endpoint_fingerprint,
            account_generation,
            policy_revision,
        )
    }

    pub fn route_spec(&self) -> &str {
        &self.route_spec
    }

    pub fn selected_model(&self) -> &str {
        &self.selected_model
    }

    pub fn reasoning_effort(&self) -> &str {
        &self.reasoning_effort
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn account_generation(&self) -> u64 {
        self.account_generation
    }

    pub fn policy_revision(&self) -> u64 {
        self.policy_revision
    }
}

/// Which pre-dispatch path asked; every one goes through [`evaluate`] and [`recheck_before_dispatch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchKind {
    FreshLaunch,
    WarmReuse,
    WarmReviewer,
    CallerPool,
    InheritedParent,
    SetAgentRoute,
    Retry,
    Failover,
}

impl DispatchKind {
    pub const ALL: [Self; 8] = [
        Self::FreshLaunch,
        Self::WarmReuse,
        Self::WarmReviewer,
        Self::CallerPool,
        Self::InheritedParent,
        Self::SetAgentRoute,
        Self::Retry,
        Self::Failover,
    ];
}

/// F217: where the pinned chain entry sits, carried by the caller rather than inferred from the dispatch kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainEntry {
    Standard,
    /// `failover_eligible` once a failover trigger reached this entry; later retries and warm reuse keep it.
    FallbackOnly {
        failover_eligible: bool,
    },
}

/// The mission and agent that asked for the dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApprovalRequester<'a> {
    pub mission_id: &'a str,
    pub agent_id: &'a str,
}

/// One resolved pin about to dispatch: the route and the account the daemon will dispatch with.
#[derive(Debug, Clone)]
pub struct GovernanceInput<'a> {
    pub kind: DispatchKind,
    pub requester: ApprovalRequester<'a>,
    pub role: &'a str,
    pub route: &'a v1::RouteTarget,
    pub adapter_key: &'a str,
    pub dispatch_account_key: &'a str,
    /// Required for Local /v1 routes: [`endpoint_fingerprint`] of the endpoint akortd dispatches that account to.
    /// Contract: any change to that account's stored endpoint (URL or secret ref) MUST bump `account_sources.generation`
    /// in the same transaction; the generation, not this caller-supplied value, keeps an A→B→A round trip stale.
    pub endpoint_fingerprint: Option<&'a str>,
    pub chain_entry: ChainEntry,
    /// The role's standard primary model, offered as the alternative on the owner card.
    pub standard_primary_model: Option<&'a str>,
}

/// An account's dispatch facts at the moment of the call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAccount {
    pub eligible: bool,
    /// `None` when unknown, which fails closed against a quota floor.
    pub remaining_quota_pct: Option<u8>,
    /// Some headroom is left but under 1%: `remaining_quota_pct` reads `Some(0)` without being a hard cap.
    pub sub_percent_remaining: bool,
    /// The live [`endpoint_fingerprint`] of a Local /v1 account, `None` for other adapters; must equal the input's.
    pub endpoint_fingerprint: Option<String>,
}

/// F221: live quota, eligibility and endpoint identity, read inside the caller's Tx when the gate runs.
/// Contract: an endpoint (URL or secret ref) change MUST bump `account_sources.generation` in the same transaction.
pub trait LiveDispatchState {
    fn account(&self, account_id: &str) -> LiveAccount;
}

impl<F: Fn(&str) -> LiveAccount> LiveDispatchState for F {
    fn account(&self, account_id: &str) -> LiveAccount {
        self(account_id)
    }
}

mod approvals;
mod executed_model;
mod gate;
mod live;
mod policy;
mod rpc;
mod spawn_args;

use approvals::{
    db_int, find_active_grant, find_binding, insert_pending, owner_card, storage_error,
};
pub use approvals::{decide_approval, decide_approval_with_scope, revoke_grant};
pub use executed_model::{
    ExecutedModelCheck, ExecutedModelMismatch, executed_model_check, record_executed_model_check,
    verify_executed_model,
};
pub use gate::{effort_enforceable, evaluate, recheck_before_dispatch, would_admit};
use live::live_account;
#[cfg(test)]
use live::remaining_quota;
#[doc(hidden)]
pub use live::{DaemonLiveState, DispatchLiveState};
pub use policy::{
    ApprovalChoice, ApprovalScope, ApprovedDispatch, EffectivePolicy, GovernanceDecision,
    RejectReason, account_generation, approval_requirement, is_strict_role, load_policy,
    put_policy,
};
use policy::{Assessment, BindingState};
pub use rpc::get_model_approval_policy;
#[doc(hidden)]
pub use rpc::{set_model_approval_policy, write_rejection};
#[cfg(test)]
use spawn_args::is_override_key;
pub use spawn_args::{SpawnBypass, authorize_route_ref, check_spawn_args};

#[cfg(test)]
mod no_source_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod unsupported_binding_tests;
