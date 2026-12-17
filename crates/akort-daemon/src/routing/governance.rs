// SPDX-License-Identifier: AGPL-3.0-only
//! Track 4B §1 strict model and quota governance: one gate for every pre-dispatch path, approvals bound to the
//! exact resolved tuple in `model_approval_bindings`, consumed once at dispatch, and executed-model verification.

use std::collections::BTreeSet;

use akort_proto::v1;
use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::authz::CanonicalRole;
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
    #[error("dispatch refused: {0:?}")]
    Rejected(RejectReason),
    /// A strict role or policy-gated model ran something other than its authorized model; the turn must stop.
    #[error("executed model {} differs from authorized {}", .0.executed_model, .0.authorized_model)]
    ExecutedModelMismatch(Box<ExecutedModelMismatch>),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

/// An identifier taken exactly as given: non-empty and never padded, so nothing is trimmed silently.
fn exact_id<'s>(field: &'static str, value: &'s str) -> Result<&'s str, GovernanceError> {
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

/// Live dispatch facts read from the daemon projection inside the caller's Tx, including local-v1 endpoints.
pub(crate) struct DaemonLiveState<'a> {
    pub state: &'a DaemonState,
    pub now_ms: i64,
}

impl LiveDispatchState for DaemonLiveState<'_> {
    fn account(&self, account_id: &str) -> LiveAccount {
        live_account_from_state(self.state, account_id, self.now_ms, false)
    }
}

/// Existing-pin dispatch facts: slot and AIMD admissions gate new pins only, not warm delivery.
pub(crate) struct DispatchLiveState<'a> {
    pub state: &'a DaemonState,
    pub now_ms: i64,
}

impl LiveDispatchState for DispatchLiveState<'_> {
    fn account(&self, account_id: &str) -> LiveAccount {
        live_account_from_state(self.state, account_id, self.now_ms, true)
    }
}

fn live_account_from_state(
    state: &DaemonState,
    account_id: &str,
    now_ms: i64,
    existing_pin: bool,
) -> LiveAccount {
    let eligible = if existing_pin {
        crate::scheduler::account_dispatch_eligible(state, account_id, now_ms)
    } else {
        crate::scheduler::account_admits(state, account_id, now_ms)
    };
    let mut any_quota = false;
    let mut worst_used = 0.0_f64;
    for quota in state
        .tables
        .quotas
        .values()
        .filter(|quota| quota.account_key == account_id)
    {
        any_quota = true;
        worst_used = worst_used.max(quota.used_fraction);
    }
    let (remaining_quota_pct, sub_percent_remaining) =
        remaining_quota(any_quota.then_some(worst_used));
    let endpoint_fingerprint = state
        .get::<v1::Account>(account_id)
        .filter(|account| account.harness_key == LOCAL_V1_ADAPTER)
        .and_then(|_| {
            state
                .internal
                .accounts
                .get(account_id)
                .and_then(|meta| meta.endpoint.as_ref())
                .or_else(|| state.internal.route_endpoints.get(account_id))
        })
        .map(endpoint_fingerprint);
    LiveAccount {
        eligible,
        remaining_quota_pct,
        sub_percent_remaining,
        endpoint_fingerprint,
    }
}

/// F556: whole remaining percent, floored so it never rounds up past a quota floor; under 1% left reads `(Some(0), true)`.
fn remaining_quota(worst_used: Option<f64>) -> (Option<u8>, bool) {
    let Some(used) = worst_used else {
        return (None, false);
    };
    let used = used.clamp(0.0, 1.0);
    if used >= 1.0 {
        return (Some(0), false);
    }
    let remaining = (1.0 - used) * 100.0;
    // Only IEEE-754 subtraction noise (1 - 0.93 = 6.99…99e-2) snaps up; real sub-whole headroom stays floored.
    let snapped = remaining.round();
    let whole = if (remaining - snapped).abs() < 1e-10 {
        snapped
    } else {
        remaining.floor()
    };
    if whole < 1.0 {
        (Some(0), true)
    } else {
        (Some(whole as u8), false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalChoice {
    AllowThis { model: String, effort: String },
    UseStandard { role: String, primary_model: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalScope {
    Once,
    Mission,
    Role,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// The account has no quota left; an approval cannot create any.
    HardCap,
    FallbackOnly,
    AccountIneligible,
    /// The live endpoint differs from the one the dispatch was resolved against.
    EndpointChanged,
    /// Approval needs an enabled `account_sources` row to bind its generation.
    AccountNotRegistered,
}

/// The approval a gated dispatch was admitted under; [`recheck_before_dispatch`] requires it echoed back unchanged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovedDispatch {
    pub approval_id: String,
    pub scope: ApprovalScope,
    pub tuple: ApprovalTuple,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GovernanceDecision {
    Admit {
        approval: Option<ApprovedDispatch>,
    },
    /// `approval_id` is the pending binding the owner card decides.
    NeedsOwnerApproval {
        approval_id: String,
        tuple: ApprovalTuple,
        choices: Vec<ApprovalChoice>,
        scope: ApprovalScope,
    },
    Reject(RejectReason),
}

/// The policy in force for a (role, model): its row, else the built-in default at [`DEFAULT_POLICY_REVISION`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectivePolicy {
    pub require_owner_approval: bool,
    pub min_remaining_quota_pct: Option<u8>,
    pub policy_revision: u64,
}

impl EffectivePolicy {
    pub fn default_for(model: &str) -> Self {
        Self {
            require_owner_approval: SCARCE_TIER_MODELS.contains(&model),
            min_remaining_quota_pct: None,
            policy_revision: DEFAULT_POLICY_REVISION,
        }
    }

    /// Policy-gated models are verified strictly, like the cross-family review roles.
    pub fn is_gated(&self) -> bool {
        self.require_owner_approval || self.min_remaining_quota_pct.is_some()
    }
}

/// Pure pre-gate: `Ok(true)` when the dispatch needs a matching owner approval.
pub fn approval_requirement(
    input: &GovernanceInput<'_>,
    policy: &EffectivePolicy,
    live: LiveAccount,
) -> Result<bool, RejectReason> {
    if !live.eligible {
        return Err(RejectReason::AccountIneligible);
    }
    let local_unbound = input.adapter_key == LOCAL_V1_ADAPTER
        && (input.endpoint_fingerprint.is_none() || live.endpoint_fingerprint.is_none());
    if local_unbound || live.endpoint_fingerprint.as_deref() != input.endpoint_fingerprint {
        return Err(RejectReason::EndpointChanged);
    }
    if input.chain_entry
        == (ChainEntry::FallbackOnly {
            failover_eligible: false,
        })
    {
        return Err(RejectReason::FallbackOnly);
    }
    if live.remaining_quota_pct == Some(0) && !live.sub_percent_remaining {
        return Err(RejectReason::HardCap);
    }
    let below_floor = policy
        .min_remaining_quota_pct
        .is_some_and(|floor| live.remaining_quota_pct.is_none_or(|left| left < floor));
    Ok(policy.require_owner_approval || below_floor)
}

/// Reviewer roles run cross-family by contract, so a substituted model fails closed.
pub fn is_strict_role(role: &str) -> bool {
    matches!(
        CanonicalRole::parse(role),
        Some(CanonicalRole::Reviewer | CanonicalRole::SpecReviewer)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingState {
    Pending,
    Approved,
}

/// What the ledger says about a dispatch, without writing.
enum Assessment {
    Admit,
    Approved(ApprovedDispatch),
    Pending(String, ApprovalTuple),
    Unrequested(ApprovalTuple),
    Reject(RejectReason),
}

/// Reads the (role, model) policy row, else the built-in default.
pub fn load_policy(
    sql: &Connection,
    role: &str,
    model: &str,
) -> Result<EffectivePolicy, GovernanceError> {
    let (role, model) = policy_key(role, model)?;
    let row = sql
        .prepare_cached(
            "SELECT require_owner_approval, min_remaining_quota_pct, policy_revision
             FROM model_approval_policies WHERE role = ?1 AND model = ?2",
        )?
        .query_row(params![role, model], |row| {
            Ok(EffectivePolicy {
                require_owner_approval: row.get::<_, i64>(0)? != 0,
                min_remaining_quota_pct: row
                    .get::<_, Option<i64>>(1)?
                    .and_then(|pct| u8::try_from(pct).ok()),
                policy_revision: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
            })
        })
        .optional()?;
    Ok(row.unwrap_or_else(|| EffectivePolicy::default_for(model)))
}

/// Writes the owner's policy for (role, model); any change bumps the revision, which stales earlier approvals.
pub fn put_policy(
    sql: &Connection,
    role: &str,
    model: &str,
    require_owner_approval: bool,
    min_remaining_quota_pct: Option<u8>,
    now_ms: i64,
) -> Result<u64, GovernanceError> {
    let (role, model) = policy_key(role, model)?;
    if min_remaining_quota_pct.is_some_and(|pct| pct > 100) {
        return Err(GovernanceError::InvalidTuple("min_remaining_quota_pct"));
    }
    let existing = sql
        .prepare_cached(
            "SELECT require_owner_approval, min_remaining_quota_pct, policy_revision
             FROM model_approval_policies WHERE role = ?1 AND model = ?2",
        )?
        .query_row(params![role, model], |row| {
            Ok((
                row.get::<_, i64>(0)? != 0,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .optional()?;
    let wanted_pct = min_remaining_quota_pct.map(i64::from);
    let reserved = db_int(DEFAULT_POLICY_REVISION + 1);
    let revision = match existing {
        Some((require, pct, revision))
            if require == require_owner_approval
                && pct == wanted_pct
                && revision > db_int(DEFAULT_POLICY_REVISION) =>
        {
            revision
        }
        Some((require, pct, _revision))
            if require == require_owner_approval && pct == wanted_pct =>
        {
            sql.prepare_cached(
                "UPDATE model_approval_policies
                 SET policy_revision = ?5, updated_at_ms = ?6
                 WHERE role = ?1 AND model = ?2",
            )?
            .execute(params![
                role,
                model,
                require_owner_approval,
                wanted_pct,
                reserved,
                now_ms
            ])?;
            reserved
        }
        Some((_, _, revision)) => {
            let next = (revision + 1).max(reserved);
            sql.prepare_cached(
                "UPDATE model_approval_policies
                 SET require_owner_approval = ?3, min_remaining_quota_pct = ?4, policy_revision = ?5,
                     updated_at_ms = ?6
                 WHERE role = ?1 AND model = ?2",
            )?
            .execute(params![
                role,
                model,
                require_owner_approval,
                wanted_pct,
                next,
                now_ms
            ])?;
            next
        }
        None => {
            let first = reserved;
            sql.prepare_cached(
                "INSERT INTO model_approval_policies
                   (role, model, require_owner_approval, min_remaining_quota_pct, policy_revision, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                role,
                model,
                require_owner_approval,
                wanted_pct,
                first,
                now_ms
            ])?;
            first
        }
    };
    Ok(u64::try_from(revision).unwrap_or(0))
}

/// The current generation of an enabled account, the value an approval binds.
pub fn account_generation(
    sql: &Connection,
    account_id: &str,
) -> Result<Option<u64>, GovernanceError> {
    Ok(sql
        .prepare_cached(
            "SELECT generation FROM account_sources WHERE account_id = ?1 AND enabled = 1",
        )?
        .query_row(params![account_id], |row| row.get::<_, i64>(0))
        .optional()?
        .and_then(|generation| u64::try_from(generation).ok()))
}

/// Live eligibility, also refused when the account's `account_sources` row is disabled.
fn live_account(
    sql: &Connection,
    live: &dyn LiveDispatchState,
    account_id: &str,
) -> Result<LiveAccount, GovernanceError> {
    let disabled = sql
        .prepare_cached("SELECT enabled = 0 FROM account_sources WHERE account_id = ?1")?
        .query_row(params![account_id], |row| row.get::<_, bool>(0))
        .optional()?
        .unwrap_or(false);
    let mut account = live.account(account_id);
    account.eligible &= !disabled;
    Ok(account)
}

impl ApprovalScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Mission => "mission",
            Self::Role => "role",
        }
    }

    fn parse(scope: &str) -> Option<Self> {
        match scope {
            "once" => Some(Self::Once),
            "mission" => Some(Self::Mission),
            "role" => Some(Self::Role),
            _ => None,
        }
    }
}

fn find_binding(
    sql: &Connection,
    role: &str,
    requester_mission_id: &str,
    requester_agent_id: &str,
    tuple: &ApprovalTuple,
) -> Result<Option<(String, BindingState)>, GovernanceError> {
    Ok(sql
        .prepare_cached(
            "SELECT approval_id, state FROM model_approval_bindings
             WHERE role = ?1 AND route_spec = ?2 AND selected_model = ?3 AND reasoning_effort = ?4
               AND account_id = ?5 AND account_generation = ?6 AND policy_revision = ?7
               AND scope = 'once'
               AND requester_mission_id = ?8 AND requester_agent_id = ?9
               AND requester_mission_id <> '' AND requester_agent_id <> ''
               AND state IN ('pending','approved')
             ORDER BY state = 'pending'
             LIMIT 1",
        )?
        .query_row(
            params![
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
                requester_mission_id,
                requester_agent_id,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .map(|(id, state)| {
            let state = if state == "approved" {
                BindingState::Approved
            } else {
                BindingState::Pending
            };
            (id, state)
        }))
}

/// The live `mission` or `role` grant matching the exact tuple, preferring a mission-scoped grant.
fn find_active_grant(
    sql: &Connection,
    role: &str,
    requester_mission_id: &str,
    tuple: &ApprovalTuple,
) -> Result<Option<(String, ApprovalScope)>, GovernanceError> {
    Ok(sql
        .prepare_cached(
            "SELECT grant_id, scope FROM model_approval_grants
             WHERE revoked_at_ms IS NULL
               AND role = ?1 AND route_spec = ?2 AND selected_model = ?3 AND reasoning_effort = ?4
               AND account_id = ?5 AND account_generation = ?6 AND policy_revision = ?7
               AND ((scope = 'mission' AND mission_id = ?8)
                    OR (scope = 'role' AND mission_id IS NULL))
             ORDER BY scope = 'role', grant_id
             LIMIT 1",
        )?
        .query_row(
            params![
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
                requester_mission_id,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
        .and_then(|(id, scope)| ApprovalScope::parse(&scope).map(|scope| (id, scope))))
}

fn storage_error(error: crate::error::DaemonError) -> GovernanceError {
    match error {
        crate::error::DaemonError::Sqlite(error) => GovernanceError::Db(error),
        other => {
            tracing::error!(%other, "model approval storage failed");
            GovernanceError::Db(rusqlite::Error::InvalidQuery)
        }
    }
}

fn db_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn assess(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    live: &dyn LiveDispatchState,
) -> Result<Assessment, GovernanceError> {
    let (role, model) = policy_key(input.role, &input.route.model_key)?;
    let requester_mission_id = exact_id("requester.mission_id", input.requester.mission_id)?;
    let requester_agent_id = exact_id("requester.agent_id", input.requester.agent_id)?;
    let account_id = exact_id("account_id", input.dispatch_account_key)?;
    ApprovalTuple::for_input(input, 1, 1)?;
    let policy = load_policy(sql, role, model)?;
    match approval_requirement(input, &policy, live_account(sql, live, account_id)?) {
        Err(reason) => return Ok(Assessment::Reject(reason)),
        Ok(false) => return Ok(Assessment::Admit),
        Ok(true) => {}
    }
    let Some(generation) = account_generation(sql, account_id)? else {
        return Ok(Assessment::Reject(RejectReason::AccountNotRegistered));
    };
    let tuple = ApprovalTuple::for_input(input, generation, policy.policy_revision)?;
    if let Some((grant_id, scope)) = find_active_grant(sql, role, requester_mission_id, &tuple)? {
        return Ok(Assessment::Approved(ApprovedDispatch {
            approval_id: grant_id,
            scope,
            tuple,
        }));
    }
    Ok(
        match find_binding(sql, role, requester_mission_id, requester_agent_id, &tuple)? {
            Some((approval_id, BindingState::Approved)) => Assessment::Approved(ApprovedDispatch {
                approval_id,
                scope: ApprovalScope::Once,
                tuple,
            }),
            Some((id, BindingState::Pending)) => Assessment::Pending(id, tuple),
            None => Assessment::Unrequested(tuple),
        },
    )
}

fn owner_card(
    input: &GovernanceInput<'_>,
    approval_id: String,
    tuple: ApprovalTuple,
) -> GovernanceDecision {
    let mut choices = vec![ApprovalChoice::AllowThis {
        model: tuple.selected_model.clone(),
        effort: tuple.reasoning_effort.clone(),
    }];
    if let Some(primary) = input
        .standard_primary_model
        .filter(|primary| !primary.is_empty() && *primary != tuple.selected_model)
    {
        choices.push(ApprovalChoice::UseStandard {
            role: input.role.to_owned(),
            primary_model: primary.to_owned(),
        });
    }
    GovernanceDecision::NeedsOwnerApproval {
        approval_id,
        tuple,
        choices,
        scope: ApprovalScope::Once,
    }
}

/// F215/F224: records a pending `once` binding for its requester; `None` when a concurrent writer holds the live tuple.
fn insert_pending(
    sql: &Connection,
    role: &str,
    requester_mission_id: &str,
    requester_agent_id: &str,
    tuple: &ApprovalTuple,
    now_ms: i64,
) -> Result<Option<String>, GovernanceError> {
    let approval_id = uuid::Uuid::now_v7().to_string();
    let inserted = sql
        .prepare_cached(
            "INSERT INTO model_approval_bindings
               (approval_id, role, route_spec, selected_model, reasoning_effort, account_id,
                account_generation, policy_revision, state, requested_at_ms, requester_mission_id,
                requester_agent_id, scope)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9, ?10, ?11, 'once')",
        )?
        .execute(params![
            approval_id,
            role,
            tuple.route_spec,
            tuple.selected_model,
            tuple.reasoning_effort,
            tuple.account_id,
            db_int(tuple.account_generation),
            db_int(tuple.policy_revision),
            now_ms,
            requester_mission_id,
            requester_agent_id,
        ]);
    match inserted {
        Ok(_) => Ok(Some(approval_id)),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == ErrorCode::ConstraintViolation =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// The single governance gate for every new pin; records a pending binding when the owner must decide.
pub fn evaluate(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    live: &dyn LiveDispatchState,
    now_ms: i64,
) -> Result<GovernanceDecision, GovernanceError> {
    for _ in 0..2 {
        let decision = match assess(sql, input, live)? {
            Assessment::Admit => GovernanceDecision::Admit { approval: None },
            Assessment::Approved(approval) => GovernanceDecision::Admit {
                approval: Some(approval),
            },
            Assessment::Pending(id, tuple) => owner_card(input, id, tuple),
            Assessment::Unrequested(tuple) => {
                match insert_pending(
                    sql,
                    input.role,
                    input.requester.mission_id,
                    input.requester.agent_id,
                    &tuple,
                    now_ms,
                )? {
                    Some(id) => owner_card(input, id, tuple),
                    None => continue,
                }
            }
            Assessment::Reject(reason) => GovernanceDecision::Reject(reason),
        };
        return Ok(decision);
    }
    Err(GovernanceError::Stale)
}

/// The owner's decision on the card's own pending binding, one-shot.
pub fn decide_approval(
    sql: &Connection,
    role: &str,
    approval_id: &str,
    tuple: &ApprovalTuple,
    approve: bool,
    decided_by: &str,
    now_ms: i64,
) -> Result<(), GovernanceError> {
    decide_approval_with_scope(
        sql,
        role,
        approval_id,
        tuple,
        approve,
        ApprovalScope::Once,
        decided_by,
        now_ms,
    )
    .map(|_| ())
}

/// The owner's decision on the card's own pending binding: the id, role and echoed tuple must all match.
/// A binding is decided once; widening to `Mission` or `Role` also issues a reusable grant row in the same savepoint.
#[allow(clippy::too_many_arguments)]
pub fn decide_approval_with_scope(
    sql: &Connection,
    role: &str,
    approval_id: &str,
    tuple: &ApprovalTuple,
    approve: bool,
    scope: ApprovalScope,
    decided_by: &str,
    now_ms: i64,
) -> Result<Option<String>, GovernanceError> {
    let role = exact_id("role", role)?;
    let decided_by = exact_id("decided_by", decided_by)?;
    if !approve {
        let changed = sql
            .prepare_cached(
                "UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = ?2, decided_by = ?3
                 WHERE approval_id = ?1 AND state = 'pending' AND role = ?4 AND route_spec = ?5
                   AND selected_model = ?6 AND reasoning_effort = ?7 AND account_id = ?8
                   AND account_generation = ?9 AND policy_revision = ?10
                   AND requester_mission_id <> '' AND requester_agent_id <> ''",
            )?
            .execute(params![
                approval_id,
                now_ms,
                decided_by,
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
            ])?;
        return if changed == 1 {
            Ok(None)
        } else {
            Err(GovernanceError::Stale)
        };
    }
    if !tuple_is_live(sql, role, tuple)? {
        return Err(GovernanceError::Stale);
    }
    if scope == ApprovalScope::Once {
        let changed = sql
            .prepare_cached(
                "UPDATE model_approval_bindings SET state = 'approved', decided_at_ms = ?2, decided_by = ?3
                 WHERE approval_id = ?1 AND state = 'pending' AND role = ?4 AND route_spec = ?5
                   AND selected_model = ?6 AND reasoning_effort = ?7 AND account_id = ?8
                   AND account_generation = ?9 AND policy_revision = ?10
                   AND requester_mission_id <> '' AND requester_agent_id <> ''",
            )?
            .execute(params![
                approval_id,
                now_ms,
                decided_by,
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
            ])?;
        return if changed == 1 {
            Ok(None)
        } else {
            Err(GovernanceError::Stale)
        };
    }
    sql.execute_batch("SAVEPOINT decide_approval_scope")?;
    let written = (|| -> Result<String, GovernanceError> {
        let requester_mission_id = sql
            .prepare_cached(
                "SELECT requester_mission_id FROM model_approval_bindings
                 WHERE approval_id = ?1 AND state = 'pending' AND role = ?2 AND route_spec = ?3
                   AND selected_model = ?4 AND reasoning_effort = ?5 AND account_id = ?6
                   AND account_generation = ?7 AND policy_revision = ?8
                   AND requester_mission_id <> '' AND requester_agent_id <> ''",
            )?
            .query_row(
                params![
                    approval_id,
                    role,
                    tuple.route_spec,
                    tuple.selected_model,
                    tuple.reasoning_effort,
                    tuple.account_id,
                    db_int(tuple.account_generation),
                    db_int(tuple.policy_revision),
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or(GovernanceError::Stale)?;
        let changed = sql
            .prepare_cached(
                "UPDATE model_approval_bindings SET state = 'approved', scope = ?2, decided_at_ms = ?3, decided_by = ?4
                 WHERE approval_id = ?1 AND state = 'pending' AND role = ?5 AND route_spec = ?6
                   AND selected_model = ?7 AND reasoning_effort = ?8 AND account_id = ?9
                   AND account_generation = ?10 AND policy_revision = ?11
                   AND requester_mission_id <> '' AND requester_agent_id <> ''",
            )?
            .execute(params![
                approval_id,
                scope.as_str(),
                now_ms,
                decided_by,
                role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
            ])?;
        if changed != 1 {
            return Err(GovernanceError::Stale);
        }
        let mission_id = (scope == ApprovalScope::Mission).then_some(requester_mission_id.as_str());
        let existing = sql
            .prepare_cached(
                "SELECT grant_id FROM model_approval_grants
                 WHERE revoked_at_ms IS NULL AND scope = ?1 AND mission_id IS ?2
                   AND role = ?3 AND route_spec = ?4 AND selected_model = ?5 AND reasoning_effort = ?6
                   AND account_id = ?7 AND account_generation = ?8 AND policy_revision = ?9
                 ORDER BY grant_id LIMIT 1",
            )?
            .query_row(
                params![
                    scope.as_str(),
                    mission_id,
                    role,
                    tuple.route_spec,
                    tuple.selected_model,
                    tuple.reasoning_effort,
                    tuple.account_id,
                    db_int(tuple.account_generation),
                    db_int(tuple.policy_revision),
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(grant_id) = existing {
            return Ok(grant_id);
        }
        let grant_id = uuid::Uuid::now_v7().to_string();
        sql.prepare_cached(
            "INSERT INTO model_approval_grants
               (grant_id, source_approval_id, scope, mission_id, role, route_spec, selected_model,
                reasoning_effort, account_id, account_generation, policy_revision, granted_by, granted_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?
        .execute(params![
            grant_id,
            approval_id,
            scope.as_str(),
            mission_id,
            role,
            tuple.route_spec,
            tuple.selected_model,
            tuple.reasoning_effort,
            tuple.account_id,
            db_int(tuple.account_generation),
            db_int(tuple.policy_revision),
            decided_by,
            now_ms,
        ])?;
        Ok(grant_id)
    })();
    if written.is_err() {
        sql.execute_batch("ROLLBACK TO decide_approval_scope")?;
    }
    sql.execute_batch("RELEASE decide_approval_scope")?;
    written.map(Some)
}

/// F529: an approval may only land on a tuple whose enabled account generation and policy revision are still current.
fn tuple_is_live(
    sql: &Connection,
    role: &str,
    tuple: &ApprovalTuple,
) -> Result<bool, GovernanceError> {
    let policy = load_policy(sql, role, &tuple.selected_model)?;
    Ok(
        account_generation(sql, &tuple.account_id)? == Some(tuple.account_generation)
            && policy.policy_revision == tuple.policy_revision,
    )
}

/// Revokes a live approval grant; a second revocation is stale.
pub fn revoke_grant(
    sql: &Connection,
    grant_id: &str,
    revoked_by: &str,
    now_ms: i64,
) -> Result<(), GovernanceError> {
    let grant_id = exact_id("grant_id", grant_id)?;
    let revoked_by = exact_id("revoked_by", revoked_by)?;
    let changed = sql
        .prepare_cached(
            "UPDATE model_approval_grants SET revoked_at_ms = ?2, revoked_by = ?3
             WHERE grant_id = ?1 AND revoked_at_ms IS NULL",
        )?
        .execute(params![grant_id, now_ms, revoked_by])?;
    if changed == 1 {
        Ok(())
    } else {
        Err(GovernanceError::Stale)
    }
}

/// Runs immediately before dispatch, inside the delivery fence (`harness::session_store::revalidate_delivery`) and
/// the same Tx: re-reads policy, account generation and `live` quota/eligibility, then consumes the exact handed-out
/// approval or verifies its active grant. Ungated dispatches pass `None` and are still re-checked for eligibility and quota.
pub fn recheck_before_dispatch(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    live: &dyn LiveDispatchState,
    approval: Option<&ApprovedDispatch>,
    now_ms: i64,
) -> Result<EffectivePolicy, GovernanceError> {
    let (role, model) = policy_key(input.role, &input.route.model_key)?;
    let requester_mission_id = exact_id("requester.mission_id", input.requester.mission_id)?;
    let requester_agent_id = exact_id("requester.agent_id", input.requester.agent_id)?;
    let account_id = exact_id("account_id", input.dispatch_account_key)?;
    ApprovalTuple::for_input(input, 1, 1)?;
    let policy = load_policy(sql, role, model)?;
    match approval_requirement(input, &policy, live_account(sql, live, account_id)?) {
        Err(reason) => return Err(GovernanceError::Rejected(reason)),
        Ok(false) if approval.is_none() => return Ok(policy),
        _ => {}
    }
    let current = match (assess(sql, input, live)?, approval) {
        (Assessment::Reject(reason), _) => return Err(GovernanceError::Rejected(reason)),
        (Assessment::Admit, None) => return Ok(policy),
        (Assessment::Approved(current), Some(handed)) if current == *handed => current,
        _ => return Err(GovernanceError::Stale),
    };
    let tuple = &current.tuple;
    let spawn = ResolvedSpawn {
        role,
        route_spec: &tuple.route_spec,
        selected_model: &tuple.selected_model,
        reasoning_effort: &tuple.reasoning_effort,
        account_id: &tuple.account_id,
        account_generation: i64::try_from(tuple.account_generation).unwrap_or(i64::MAX),
        policy_revision: i64::try_from(tuple.policy_revision).unwrap_or(i64::MAX),
        requester_mission_id,
        requester_agent_id,
    };
    let valid = match current.scope {
        ApprovalScope::Once => consume_model_approval(sql, &current.approval_id, &spawn, now_ms)
            .map_err(storage_error)?,
        ApprovalScope::Mission => verify_model_approval_grant(
            sql,
            &current.approval_id,
            "mission",
            Some(requester_mission_id),
            &spawn,
        )
        .map_err(storage_error)?,
        ApprovalScope::Role => {
            verify_model_approval_grant(sql, &current.approval_id, "role", None, &spawn)
                .map_err(storage_error)?
        }
    };
    if valid {
        Ok(policy)
    } else {
        Err(GovernanceError::Stale)
    }
}

/// A provider-reported model that differs from the authorized chain entry; persisted as a guardrail by the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecutedModelMismatch {
    pub role: String,
    pub authorized_model: String,
    pub executed_model: String,
    pub reasoning_effort: String,
    pub route_spec: String,
    pub account_id: String,
}

/// A strict mismatch is never a value here: it is `Err(GovernanceError::ExecutedModelMismatch)`, so `?` fails closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutedModelCheck {
    Matches,
    /// A non-strict role proceeds but the discrepancy is still recorded.
    Surfaced(Box<ExecutedModelMismatch>),
}

/// Pure check: exact ids, strict (an `Err`) when the role is a reviewer or the policy gates the model.
pub fn executed_model_check(
    authorized: &GovernanceInput<'_>,
    policy: &EffectivePolicy,
    executed_model: &str,
) -> Result<ExecutedModelCheck, GovernanceError> {
    let (role, model) = policy_key(authorized.role, &authorized.route.model_key)?;
    if executed_model == model {
        return Ok(ExecutedModelCheck::Matches);
    }
    let account_id = exact_id("account_id", authorized.dispatch_account_key)?;
    let mismatch = Box::new(ExecutedModelMismatch {
        role: role.to_owned(),
        authorized_model: model.to_owned(),
        executed_model: executed_model.to_owned(),
        reasoning_effort: canonical_effort(authorized.route.effort_key.as_deref())?,
        route_spec: route_spec(
            authorized.route,
            authorized.adapter_key,
            account_id,
            authorized.endpoint_fingerprint,
        )?,
        account_id: account_id.to_owned(),
    });
    if is_strict_role(role) || policy.is_gated() {
        Err(GovernanceError::ExecutedModelMismatch(mismatch))
    } else {
        Ok(ExecutedModelCheck::Surfaced(mismatch))
    }
}

/// Verifies the provider-reported model against the policy captured at dispatch (F228).
pub fn verify_executed_model(
    authorized: &GovernanceInput<'_>,
    dispatched_policy: &EffectivePolicy,
    executed_model: &str,
) -> Result<ExecutedModelCheck, GovernanceError> {
    executed_model_check(authorized, dispatched_policy, executed_model)
}

/// Verifies and persists a mismatch in `guardrail_events`; a strict mismatch is recorded, then fails closed (F218).
pub fn record_executed_model_check(
    tx: &mut crate::storage::Tx,
    mission_id: &str,
    plan_node_id: Option<&str>,
    authorized: &GovernanceInput<'_>,
    dispatched_policy: &EffectivePolicy,
    executed_model: &str,
) -> Result<ExecutedModelCheck, GovernanceError> {
    let outcome = executed_model_check(authorized, dispatched_policy, executed_model);
    let mismatch = match &outcome {
        Ok(ExecutedModelCheck::Surfaced(mismatch)) => mismatch,
        Err(GovernanceError::ExecutedModelMismatch(mismatch)) => mismatch,
        _ => return outcome,
    };
    let event = GuardrailEvent {
        mission_id: mission_id.to_owned(),
        kind: GuardrailKind::ExecutedModelMismatch,
        plan_node_id: plan_node_id.map(str::to_owned),
        detail: serde_json::to_string(mismatch).ok(),
    };
    crate::telemetry::record_guardrail(tx, &event).map_err(|rejection| {
        tracing::error!(?rejection, "executed model mismatch guardrail write failed");
        GovernanceError::Db(rusqlite::Error::InvalidQuery)
    })?;
    outcome
}

/// F184: why a spawn call's arguments would bypass server-side routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnBypass {
    OverrideKey(String),
    UnadvertisedPool(String),
    /// A `route_ref` in any shape or kind other than an exact `{kind: pool|pools, id}` object.
    UnsupportedRouteRef,
}

fn normalized_key(key: &str) -> String {
    key.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn is_override_key(key: &str) -> bool {
    let normalized = normalized_key(key);
    OVERRIDE_EXACT.contains(&normalized.as_str())
        || OVERRIDE_STEMS
            .iter()
            .any(|stem| normalized.starts_with(stem) || normalized.ends_with(stem))
}

/// F227: nested or aliased `route_ref` spellings are refused wherever they appear.
fn is_route_ref_alias(key: &str) -> bool {
    let normalized = normalized_key(key);
    normalized.starts_with("routeref") || normalized.ends_with("routeref")
}

fn scan_overrides(value: &Value) -> Result<(), SpawnBypass> {
    match value {
        Value::Object(map) => map.iter().try_for_each(|(key, nested)| {
            if is_override_key(key) || is_route_ref_alias(key) {
                Err(SpawnBypass::OverrideKey(key.clone()))
            } else {
                scan_overrides(nested)
            }
        }),
        Value::Array(items) => items.iter().try_for_each(scan_overrides),
        _ => Ok(()),
    }
}

/// F184 typed check on the decoded `route_ref`, whatever wire form produced it.
pub fn authorize_route_ref(
    route_ref: Option<&v1::Ref>,
    advertised_pools: &BTreeSet<String>,
) -> Result<(), SpawnBypass> {
    let Some(route_ref) = route_ref else {
        return Ok(());
    };
    if !matches!(route_ref.kind.as_str(), "pool" | "pools")
        || route_ref.id.is_empty()
        || route_ref.id.trim() != route_ref.id
    {
        return Err(SpawnBypass::UnsupportedRouteRef);
    }
    if advertised_pools.contains(&route_ref.id) {
        Ok(())
    } else {
        Err(SpawnBypass::UnadvertisedPool(route_ref.id.clone()))
    }
}

fn raw_route_ref(raw: &Map<String, Value>) -> Result<v1::Ref, SpawnBypass> {
    let unsupported = || SpawnBypass::UnsupportedRouteRef;
    if raw
        .keys()
        .any(|key| !ROUTE_REF_FIELDS.contains(&key.as_str()))
    {
        return Err(unsupported());
    }
    let text = |field: &str| match raw.get(field) {
        None => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(unsupported()),
    };
    let revision = match raw.get("revision") {
        None => 0,
        Some(value) => value.as_u64().ok_or_else(unsupported)?,
    };
    Ok(v1::Ref {
        kind: text("kind")?,
        id: text("id")?,
        revision,
        environment_id: text("environment_id")?,
    })
}

/// F227: no override key or `route_ref` alias at any depth and only an exactly understood top-level `route_ref`.
pub fn check_spawn_args(
    args: &Map<String, Value>,
    advertised_pools: &BTreeSet<String>,
) -> Result<(), SpawnBypass> {
    for (key, value) in args {
        if key == "route_ref" {
            scan_overrides(value)?;
        } else if is_override_key(key) || is_route_ref_alias(key) {
            return Err(SpawnBypass::OverrideKey(key.clone()));
        } else {
            scan_overrides(value)?;
        }
    }
    match args.get("route_ref") {
        None => Ok(()),
        Some(Value::Null) => Err(SpawnBypass::UnsupportedRouteRef),
        Some(Value::Object(raw)) => {
            authorize_route_ref(Some(&raw_route_ref(raw)?), advertised_pools)
        }
        Some(_) => Err(SpawnBypass::UnsupportedRouteRef),
    }
}

/// F219: the deterministic `vault:` secret reference for an endpoint's optional secret, hashed if too long for the SQL CHECK.
pub(crate) fn endpoint_secret_ref(secret: &Option<SecretRef>) -> Option<String> {
    let raw = match secret {
        None => return None,
        Some(SecretRef::Env(name)) => format!("vault:env/{name}"),
        Some(SecretRef::File(path)) => format!("vault:file/{path}"),
    };
    if raw.len() <= 512 && !raw.chars().any(char::is_control) {
        return Some(raw);
    }
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    Some(format!("vault:sha256/{}", hex::encode(hasher.finalize())))
}

fn valid_legacy_base_url(url: &str) -> bool {
    akort_proto::validate_account_source(&v1::AccountSource {
        kind: Some(v1::AccountSourceKind::Custom as i32),
        harness_key: "local_v1".into(),
        priority: 0,
        enabled: true,
        base_url: Some(url.to_owned()),
        upstream_identity: "legacy".into(),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        generation: 1,
        ..Default::default()
    })
    .is_ok()
}

/// F219: provisions an `account_sources` row with generation 1 for a legacy account, never re-enabling a disabled one.
#[allow(dead_code, reason = "consumed by Wave 2 dispatch wiring")]
pub(crate) fn ensure_legacy_account_source(
    sql: &Connection,
    state: &DaemonState,
    account_id: &str,
    now_ms: i64,
) -> Result<Option<u64>, GovernanceError> {
    let existing = sql
        .prepare_cached("SELECT generation, enabled FROM account_sources WHERE account_id = ?1")?
        .query_row(params![account_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .optional()?;
    if let Some((generation, enabled)) = existing {
        return Ok((enabled != 0)
            .then(|| u64::try_from(generation).unwrap_or(0))
            .filter(|generation| *generation >= 1));
    }
    let Some(account) = state.get::<v1::Account>(account_id) else {
        return Ok(None);
    };
    let meta = state.internal.accounts.get(account_id);
    let provider = match account.harness_key.as_str() {
        "claude" | "codex" | "antigravity" | "opencode" => account.harness_key.as_str(),
        LOCAL_V1_ADAPTER => "local_v1",
        _ => return Ok(None),
    };
    if provider == "local_v1" {
        let Some(endpoint) = meta
            .and_then(|meta| meta.endpoint.as_ref())
            .or_else(|| state.internal.route_endpoints.get(account_id))
        else {
            return Ok(None);
        };
        if !valid_legacy_base_url(&endpoint.url) {
            return Ok(None);
        }
        let secret_ref = endpoint_secret_ref(&endpoint.secret);
        sql.prepare_cached(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, base_url, secret_ref, generation,
               created_at_ms, updated_at_ms)
             VALUES (?1, 'local_v1', ?2, 'custom', 100, 1, 'none', NULL, ?3, ?4, 1, ?5, ?5)",
        )?
        .execute(params![
            account_id,
            format!("legacy:{account_id}"),
            endpoint.url,
            secret_ref,
            now_ms,
        ])?;
    } else {
        sql.prepare_cached(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, base_url, secret_ref, generation,
               created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, 'local', 100, 1, 'local_harness', ?4, NULL, NULL, 1, ?5, ?5)",
        )?
        .execute(params![
            account_id,
            provider,
            format!("legacy:{account_id}"),
            format!("/legacy/accounts/{account_id}"),
            now_ms,
        ])?;
    }
    Ok(Some(1))
}

fn write_rejection(error: GovernanceError) -> Rejection {
    match error {
        GovernanceError::InvalidTuple(_) => crate::error::invalid(),
        GovernanceError::Stale => crate::error::issue(v1::IssueCode::RevisionConflict),
        GovernanceError::Rejected(reason) => crate::error::issue(match reason {
            RejectReason::HardCap | RejectReason::AccountIneligible => v1::IssueCode::GateBlocked,
            RejectReason::FallbackOnly => v1::IssueCode::PermissionDenied,
            RejectReason::EndpointChanged => v1::IssueCode::RevisionConflict,
            RejectReason::AccountNotRegistered => v1::IssueCode::NotFound,
        }),
        other => {
            tracing::error!(%other, "model governance write failed");
            crate::error::issue(v1::IssueCode::Unsupported)
        }
    }
}

/// F224: resolves the matching `OwnerRequest` if one exists, waking a parked source agent when no blocker remains.
fn resolve_model_owner_request(
    tx: &mut crate::storage::Tx,
    request_id: &str,
    decision: v1::ApprovalDecision,
    approved_binding: Option<&ApprovalTuple>,
) -> Result<(), Rejection> {
    let Some(owner_request) = tx.get::<v1::OwnerRequest>(request_id).cloned() else {
        return Ok(());
    };
    if owner_request.resolution.is_some() {
        return Err(crate::error::revision_conflict(crate::mission::revision(
            &owner_request.r#ref,
        )));
    }
    let Some(v1::owner_request::Body::ModelApproval(body)) = owner_request.body.as_ref() else {
        return Ok(());
    };
    if let Some(expected) = approved_binding {
        let Some(binding) = body.binding.as_ref() else {
            return Err(crate::error::revision_conflict(crate::mission::revision(
                &owner_request.r#ref,
            )));
        };
        let tuple = ApprovalTuple::from_binding(binding).map_err(write_rejection)?;
        if &tuple != expected {
            return Err(crate::error::revision_conflict(crate::mission::revision(
                &owner_request.r#ref,
            )));
        }
    }
    let mut owner_request = owner_request;
    owner_request.resolution = Some(v1::RequestResolution {
        actor_id: tx.actor.to_owned(),
        device_id: tx.device.to_owned(),
        resolved_at: Some(crate::clock::ts(tx.now)),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::Approval(decision as i32)),
        }),
    });
    crate::mission::bump(&mut owner_request.r#ref);
    let source = owner_request.source_id.clone();
    tx.put(owner_request);
    let still_blocked = tx
        .rows::<v1::OwnerRequest>()
        .values()
        .any(|other| other.source_id == source && other.blocking && other.resolution.is_none());
    if !still_blocked {
        crate::scheduler::resume_after_model_approval(tx, &source, request_id)?;
    }
    if let Some(mission_id) = crate::mission::mission_of_agent(tx.state(), &source) {
        crate::mission::refresh_mission(tx, &mission_id);
    }
    Ok(())
}

pub(crate) fn set_model_approval_policy(
    tx: &mut crate::storage::Tx,
    request: &akort_proto::v1::SetModelApprovalPolicyRequest,
) -> crate::storage::Decision {
    let policy = request.policy.as_ref().ok_or_else(crate::error::invalid)?;
    let current =
        load_policy(tx.sql, &policy.role_key, &policy.model_key).map_err(write_rejection)?;
    let expected_revision = request
        .meta
        .as_ref()
        .map_or(0, |meta| meta.expected_revision);
    if expected_revision != 0 && expected_revision != current.policy_revision {
        return Err(crate::error::revision_conflict(current.policy_revision));
    }
    let min_pct = policy
        .min_remaining_quota_pct
        .map(|pct| u8::try_from(pct).map_err(|_| crate::error::invalid()))
        .transpose()?;
    let rev = put_policy(
        tx.sql,
        &policy.role_key,
        &policy.model_key,
        policy.require_owner_approval,
        min_pct,
        tx.now.timestamp_millis(),
    )
    .map_err(write_rejection)?;
    Ok(crate::storage::Accepted::completed(
        rev,
        Some(tx.make_ref(
            "model_approval_policies",
            &format!("{}/{}", policy.role_key, policy.model_key),
            rev,
        )),
    ))
}

pub(crate) fn approve_model(
    tx: &mut crate::storage::Tx,
    request: &akort_proto::v1::ApproveModelRequest,
) -> crate::storage::Decision {
    let request_id = exact_id("request_id", &request.request_id).map_err(write_rejection)?;
    let binding = request.binding.as_ref().ok_or_else(crate::error::invalid)?;
    let tuple = ApprovalTuple::from_binding(binding).map_err(write_rejection)?;
    decide_approval(
        tx.sql,
        &binding.role_key,
        request_id,
        &tuple,
        true,
        tx.actor,
        tx.now.timestamp_millis(),
    )
    .map_err(write_rejection)?;
    resolve_model_owner_request(
        tx,
        request_id,
        v1::ApprovalDecision::AllowOnce,
        Some(&tuple),
    )?;
    Ok(crate::storage::Accepted::completed(
        1,
        Some(tx.make_ref("model_approvals", request_id, 1)),
    ))
}

pub(crate) fn deny_model(
    tx: &mut crate::storage::Tx,
    request: &akort_proto::v1::DenyModelRequest,
) -> crate::storage::Decision {
    let request_id = exact_id("request_id", &request.request_id).map_err(write_rejection)?;
    let changed = tx
        .sql
        .prepare_cached(
            "UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = ?2, decided_by = ?3
             WHERE approval_id = ?1 AND state = 'pending'
               AND requester_mission_id <> '' AND requester_agent_id <> ''",
        )
        .and_then(|mut statement| {
            statement.execute(params![
                request_id,
                tx.now.timestamp_millis(),
                tx.actor,
            ])
        })
        .map_err(|error| write_rejection(GovernanceError::Db(error)))?;
    if changed == 0 {
        let exists = tx
            .sql
            .prepare_cached(
                "SELECT 1 FROM model_approval_bindings
                 WHERE approval_id = ?1
                   AND requester_mission_id <> '' AND requester_agent_id <> ''",
            )
            .and_then(|mut statement| statement.exists(params![request_id]))
            .map_err(|error| write_rejection(GovernanceError::Db(error)))?;
        return Err(if exists {
            crate::error::issue(v1::IssueCode::RevisionConflict)
        } else {
            crate::error::not_found()
        });
    }
    resolve_model_owner_request(tx, request_id, v1::ApprovalDecision::Deny, None)?;
    Ok(crate::storage::Accepted::completed(
        1,
        Some(tx.make_ref("model_approvals", request_id, 1)),
    ))
}

pub fn get_model_approval_policy(
    sql: &rusqlite::Connection,
    request: &akort_proto::v1::GetModelApprovalPolicyRequest,
) -> Result<akort_proto::v1::ModelApprovalPolicy, crate::error::DaemonError> {
    let policy =
        load_policy(sql, &request.role_key, &request.model_key).map_err(|error| match error {
            GovernanceError::InvalidTuple(field) => {
                crate::error::DaemonError::Invalid(format!("governance field {field} is invalid"))
            }
            GovernanceError::Db(error) => crate::error::DaemonError::Sqlite(error),
            other => crate::error::DaemonError::Invalid(other.to_string()),
        })?;
    Ok(v1::ModelApprovalPolicy {
        role_key: request.role_key.clone(),
        model_key: request.model_key.clone(),
        require_owner_approval: policy.require_owner_approval,
        min_remaining_quota_pct: policy.min_remaining_quota_pct.map(u32::from),
        policy_revision: policy.policy_revision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(model: &str, effort: Option<&str>) -> v1::RouteTarget {
        v1::RouteTarget {
            environment_id: "env".into(),
            harness_key: "codex".into(),
            model_key: model.into(),
            pool_key: "pool".into(),
            effort_key: effort.map(str::to_owned),
            execution_mode: None,
        }
    }

    fn input(route: &v1::RouteTarget) -> GovernanceInput<'_> {
        GovernanceInput {
            kind: DispatchKind::FreshLaunch,
            requester: ApprovalRequester {
                mission_id: "m",
                agent_id: "a",
            },
            role: "implementer",
            route,
            adapter_key: "codex",
            dispatch_account_key: "acct",
            endpoint_fingerprint: None,
            chain_entry: ChainEntry::Standard,
            standard_primary_model: None,
        }
    }

    const HEALTHY: LiveAccount = LiveAccount {
        eligible: true,
        remaining_quota_pct: Some(50),
        sub_percent_remaining: false,
        endpoint_fingerprint: None,
    };

    #[test]
    fn sub_percent_headroom_never_rounds_past_a_one_percent_floor() {
        let r = route("gpt-6.2", None);
        let plain = EffectivePolicy::default_for("gpt-6.2");
        let floor_one = EffectivePolicy {
            min_remaining_quota_pct: Some(1),
            ..plain
        };
        let live = |used: f64| {
            let (remaining_quota_pct, sub_percent_remaining) = remaining_quota(Some(used));
            LiveAccount {
                remaining_quota_pct,
                sub_percent_remaining,
                ..HEALTHY
            }
        };
        for policy in [&plain, &floor_one] {
            assert_eq!(
                approval_requirement(&input(&r), policy, live(1.0)),
                Err(RejectReason::HardCap)
            );
        }
        assert_eq!(remaining_quota(Some(0.995)), (Some(0), true));
        assert_eq!(
            approval_requirement(&input(&r), &floor_one, live(0.995)),
            Ok(true)
        );
        assert_eq!(
            approval_requirement(&input(&r), &plain, live(0.995)),
            Ok(false)
        );
        assert_eq!(remaining_quota(Some(0.99)), (Some(1), false));
        assert_eq!(
            approval_requirement(&input(&r), &floor_one, live(0.99)),
            Ok(false)
        );
        assert_eq!(remaining_quota(Some(0.93)), (Some(7), false));
        assert_eq!(remaining_quota(None), (None, false));
    }

    #[test]
    fn f563_only_float_noise_snaps_up_to_a_whole_percent() {
        assert_eq!(remaining_quota(Some(0.93)), (Some(7), false));
        assert_eq!(remaining_quota(Some(0.99)), (Some(1), false));
        assert_eq!(remaining_quota(Some(0.995)), (Some(0), true));
        assert_eq!(remaining_quota(Some(0.990_000_01)), (Some(0), true));
        assert_eq!(remaining_quota(Some(0.990_001)), (Some(0), true));
        assert_eq!(remaining_quota(Some(0.989_999_9)), (Some(1), false));
        assert_eq!(remaining_quota(Some(0.930_000_01)), (Some(6), false));
        let r = route("gpt-6.2", None);
        let floor_one = EffectivePolicy {
            min_remaining_quota_pct: Some(1),
            ..EffectivePolicy::default_for("gpt-6.2")
        };
        let (remaining_quota_pct, sub_percent_remaining) = remaining_quota(Some(0.990_000_01));
        let live = LiveAccount {
            remaining_quota_pct,
            sub_percent_remaining,
            ..HEALTHY
        };
        assert_eq!(approval_requirement(&input(&r), &floor_one, live), Ok(true));
    }

    fn db() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open");
        crate::storage::migrate_through(&mut conn, i64::MAX).expect("migrate");
        conn
    }

    #[test]
    fn canonical_effort_refuses_padding_and_the_sentinel() {
        assert_eq!(
            canonical_effort(None).ok().as_deref(),
            Some(NO_REASONING_EFFORT)
        );
        assert_eq!(
            canonical_effort(Some("")).ok().as_deref(),
            Some(NO_REASONING_EFFORT)
        );
        assert!(canonical_effort(Some(" high")).is_err());
        assert!(canonical_effort(Some(" ")).is_err());
        assert!(canonical_effort(Some(NO_REASONING_EFFORT)).is_err());
        assert_eq!(canonical_effort(Some("none")).ok().as_deref(), Some("none"));
    }

    #[test]
    fn tuples_refuse_empty_padded_or_zero_fields() {
        let ok = route("m", None);
        assert!(ApprovalTuple::new(&route(" m", None), "codex", "acct", None, 1, 1).is_err());
        assert!(ApprovalTuple::new(&ok, "codex", "acct ", None, 1, 1).is_err());
        assert!(ApprovalTuple::new(&ok, " codex", "acct", None, 1, 1).is_err());
        assert!(ApprovalTuple::new(&ok, "codex", "acct", None, 0, 1).is_err());
        assert!(ApprovalTuple::new(&ok, "codex", "acct", None, 1, 0).is_err());
        assert!(ApprovalTuple::new(&ok, "codex", "acct", Some("fp"), 1, 1).is_err());
        assert!(ApprovalTuple::new(&ok, LOCAL_V1_ADAPTER, "acct", None, 1, 1).is_err());
        let mut bad_mode = ok.clone();
        bad_mode.execution_mode = Some(999);
        assert!(ApprovalTuple::new(&bad_mode, "codex", "acct", None, 1, 1).is_err());
    }

    #[test]
    fn route_spec_fields_cannot_collide_through_separators() {
        let mut a = route("m", None);
        a.harness_key = "h/x".into();
        a.pool_key = "p".into();
        let mut b = route("m", None);
        b.harness_key = "h".into();
        b.pool_key = "x/p".into();
        assert_ne!(
            route_spec(&a, "codex", "acct", None).ok(),
            route_spec(&b, "codex", "acct", None).ok()
        );
    }

    #[test]
    fn endpoint_fingerprints_cover_url_and_secret_identity_only() {
        let base = AccountEndpoint {
            url: "https://gpu.internal/v1".into(),
            secret: Some(SecretRef::Env("VLLM_KEY".into())),
        };
        let same = base.clone();
        let mut file = base.clone();
        file.secret = Some(SecretRef::File("VLLM_KEY".into()));
        let mut moved = base.clone();
        moved.url = "https://gpu2.internal/v1".into();
        assert_eq!(endpoint_fingerprint(&base), endpoint_fingerprint(&same));
        assert_ne!(endpoint_fingerprint(&base), endpoint_fingerprint(&file));
        assert_ne!(endpoint_fingerprint(&base), endpoint_fingerprint(&moved));
    }

    #[test]
    fn explicit_revision_one_policy_row_is_promoted_by_put_policy() {
        let conn = db();
        conn.execute(
            "INSERT INTO model_approval_policies
               (role, model, require_owner_approval, min_remaining_quota_pct, policy_revision, updated_at_ms)
             VALUES ('implementer', 'gpt-6.3-astra', 1, NULL, 1, 1)",
            [],
        )
        .expect("seed explicit rev-1 row");
        let revision = put_policy(&conn, "implementer", "gpt-6.3-astra", true, None, 10)
            .expect("put unchanged explicit rev-1 row");
        assert_eq!(revision, DEFAULT_POLICY_REVISION + 1);
        let loaded = load_policy(&conn, "implementer", "gpt-6.3-astra").expect("load");
        assert_eq!(loaded.policy_revision, DEFAULT_POLICY_REVISION + 1);
    }

    #[test]
    fn the_requirement_follows_live_state_policy_and_provenance() {
        let r = route("gpt-6.3-astra", None);
        let scarce = EffectivePolicy::default_for("gpt-6.3-astra");
        assert_eq!(approval_requirement(&input(&r), &scarce, HEALTHY), Ok(true));
        let plain = EffectivePolicy::default_for("gpt-6.2");
        assert_eq!(approval_requirement(&input(&r), &plain, HEALTHY), Ok(false));
        let floor = EffectivePolicy {
            min_remaining_quota_pct: Some(60),
            ..plain
        };
        assert_eq!(approval_requirement(&input(&r), &floor, HEALTHY), Ok(true));
        let capped = LiveAccount {
            remaining_quota_pct: Some(0),
            ..HEALTHY
        };
        assert_eq!(
            approval_requirement(&input(&r), &plain, capped),
            Err(RejectReason::HardCap)
        );
        let gone = LiveAccount {
            eligible: false,
            ..HEALTHY
        };
        assert_eq!(
            approval_requirement(&input(&r), &plain, gone),
            Err(RejectReason::AccountIneligible)
        );
        let mut fallback = input(&r);
        fallback.chain_entry = ChainEntry::FallbackOnly {
            failover_eligible: false,
        };
        assert_eq!(
            approval_requirement(&fallback, &plain, HEALTHY),
            Err(RejectReason::FallbackOnly)
        );
        fallback.kind = DispatchKind::Retry;
        fallback.chain_entry = ChainEntry::FallbackOnly {
            failover_eligible: true,
        };
        assert_eq!(approval_requirement(&fallback, &plain, HEALTHY), Ok(false));
    }

    #[test]
    fn a_concurrent_pending_insert_yields_to_the_live_binding() {
        let conn = db();
        let tuple = ApprovalTuple::new(&route("gpt-6.3-astra", None), "codex", "acct", None, 1, 1)
            .expect("tuple");
        let first = insert_pending(&conn, "implementer", "m", "a", &tuple, 1).expect("insert");
        assert!(first.is_some());
        assert_eq!(
            insert_pending(&conn, "implementer", "m", "a", &tuple, 2).expect("conflict"),
            None
        );
        assert_eq!(
            find_binding(&conn, "implementer", "m", "a", &tuple)
                .expect("read")
                .map(|(id, _)| id),
            first
        );
    }

    #[test]
    fn f529_an_approval_refuses_a_stale_generation_or_policy_revision() {
        let conn = db();
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, base_url, secret_ref, generation,
               created_at_ms, updated_at_ms)
             VALUES ('acct', 'codex', 'legacy:acct', 'local', 100, 1, 'local_harness',
                     '/legacy/accounts/acct', NULL, NULL, 1, 1, 1)",
            [],
        )
        .expect("seed account source");
        let r = route("gpt-6.3-astra", None);
        let pending = |agent: &str, generation, revision| {
            let tuple =
                ApprovalTuple::new(&r, "codex", "acct", None, generation, revision).expect("tuple");
            let id = insert_pending(&conn, "implementer", "m", agent, &tuple, 1)
                .expect("insert")
                .expect("id");
            (id, tuple)
        };
        let approve = |(id, tuple): &(String, ApprovalTuple)| {
            decide_approval(&conn, "implementer", id, tuple, true, "owner", 2)
        };
        let fresh = pending("a", 1, DEFAULT_POLICY_REVISION);
        conn.execute("UPDATE account_sources SET generation = 2", [])
            .expect("bump generation");
        assert!(matches!(approve(&fresh), Err(GovernanceError::Stale)));
        let regenerated = pending("a", 2, DEFAULT_POLICY_REVISION);
        put_policy(&conn, "implementer", "gpt-6.3-astra", true, None, 3).expect("policy");
        assert!(matches!(approve(&regenerated), Err(GovernanceError::Stale)));
        let current = pending("a", 2, DEFAULT_POLICY_REVISION + 1);
        assert!(approve(&current).is_ok());
        conn.execute("UPDATE account_sources SET enabled = 0", [])
            .expect("disable");
        let disabled = pending("b", 2, DEFAULT_POLICY_REVISION + 1);
        assert!(matches!(approve(&disabled), Err(GovernanceError::Stale)));
    }

    #[test]
    fn override_keys_match_normalized_stems_but_not_role_key() {
        for key in [
            "Model",
            "modelId",
            "model-name",
            "llm_model",
            "reasoningLevel",
            "pool_key",
        ] {
            assert!(is_override_key(key), "{key}");
        }
        for key in [
            "role_key",
            "task",
            "owned_files",
            "stages",
            "expected_kind",
            "environment_id",
        ] {
            assert!(!is_override_key(key), "{key}");
        }
    }

    #[test]
    fn a_live_endpoint_must_equal_the_resolved_one() {
        let r = route("gpt-6.2", None);
        let plain = EffectivePolicy::default_for("gpt-6.2");
        let mut local = input(&r);
        local.adapter_key = LOCAL_V1_ADAPTER;
        local.endpoint_fingerprint = Some("fp-a");
        let live = |fp: Option<&str>| LiveAccount {
            endpoint_fingerprint: fp.map(str::to_owned),
            ..HEALTHY
        };
        assert_eq!(
            approval_requirement(&local, &plain, live(Some("fp-a"))),
            Ok(false)
        );
        for moved in [Some("fp-b"), None] {
            assert_eq!(
                approval_requirement(&local, &plain, live(moved)),
                Err(RejectReason::EndpointChanged)
            );
        }
        local.endpoint_fingerprint = None;
        assert_eq!(
            approval_requirement(&local, &plain, live(None)),
            Err(RejectReason::EndpointChanged)
        );
    }

    #[test]
    fn f561_a_retired_local_endpoint_refuses_the_existing_pin_recheck() {
        let conn = db();
        let r = route("gpt-6.2", None);
        let mut local = input(&r);
        local.adapter_key = LOCAL_V1_ADAPTER;
        local.endpoint_fingerprint = None;
        let unbound = |_: &str| LiveAccount {
            endpoint_fingerprint: None,
            ..HEALTHY
        };
        assert!(
            recheck_before_dispatch(&conn, &local, &unbound, None, 1).is_err(),
            "an ungated local-v1 pin with no endpoint must not be delivered"
        );
    }

    #[test]
    fn executed_models_compare_exactly_and_strictness_is_derived() {
        let r = route("gpt-6.2", Some("high"));
        let plain = EffectivePolicy::default_for("gpt-6.2");
        let implementer = input(&r);
        assert_eq!(
            executed_model_check(&implementer, &plain, "gpt-6.2").ok(),
            Some(ExecutedModelCheck::Matches)
        );
        assert!(matches!(
            executed_model_check(&implementer, &plain, "GPT-6.2"),
            Ok(ExecutedModelCheck::Surfaced(_))
        ));
        let mut reviewer = input(&r);
        reviewer.role = "spec_reviewer";
        assert!(matches!(
            executed_model_check(&reviewer, &plain, " gpt-6.2"),
            Err(GovernanceError::ExecutedModelMismatch(_))
        ));
        let gated = EffectivePolicy {
            require_owner_approval: true,
            ..plain
        };
        assert!(matches!(
            executed_model_check(&implementer, &gated, ""),
            Err(GovernanceError::ExecutedModelMismatch(_))
        ));
    }
}
