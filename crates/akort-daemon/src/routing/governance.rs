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
use crate::state::{AccountEndpoint, SecretRef};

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
    fn gated(&self) -> bool {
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
    if live.endpoint_fingerprint.as_deref() != input.endpoint_fingerprint {
        return Err(RejectReason::EndpointChanged);
    }
    if input.chain_entry
        == (ChainEntry::FallbackOnly {
            failover_eligible: false,
        })
    {
        return Err(RejectReason::FallbackOnly);
    }
    if live.remaining_quota_pct == Some(0) {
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
    let revision = match existing {
        Some((require, pct, revision))
            if require == require_owner_approval && pct == wanted_pct =>
        {
            revision
        }
        Some((_, _, revision)) => {
            let next = revision + 1;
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
            let first = db_int(DEFAULT_POLICY_REVISION + 1);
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

fn find_binding(
    sql: &Connection,
    role: &str,
    tuple: &ApprovalTuple,
) -> Result<Option<(String, BindingState)>, GovernanceError> {
    Ok(sql
        .prepare_cached(
            "SELECT approval_id, state FROM model_approval_bindings
             WHERE role = ?1 AND route_spec = ?2 AND selected_model = ?3 AND reasoning_effort = ?4
               AND account_id = ?5 AND account_generation = ?6 AND policy_revision = ?7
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

fn db_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn assess(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    live: &dyn LiveDispatchState,
) -> Result<Assessment, GovernanceError> {
    let (role, model) = policy_key(input.role, &input.route.model_key)?;
    exact_id("requester.mission_id", input.requester.mission_id)?;
    exact_id("requester.agent_id", input.requester.agent_id)?;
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
    Ok(match find_binding(sql, role, &tuple)? {
        Some((approval_id, BindingState::Approved)) => {
            Assessment::Approved(ApprovedDispatch { approval_id, tuple })
        }
        Some((id, BindingState::Pending)) => Assessment::Pending(id, tuple),
        None => Assessment::Unrequested(tuple),
    })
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

/// F215: records a pending binding; `None` when a concurrent writer already holds the live tuple.
fn insert_pending(
    sql: &Connection,
    role: &str,
    tuple: &ApprovalTuple,
    now_ms: i64,
) -> Result<Option<String>, GovernanceError> {
    let approval_id = uuid::Uuid::now_v7().to_string();
    // parked: F224, needs 0013 scope/requester columns; until then every binding is a requester-less Once grant.
    let inserted = sql
        .prepare_cached(
            "INSERT INTO model_approval_bindings
               (approval_id, role, route_spec, selected_model, reasoning_effort, account_id,
                account_generation, policy_revision, state, requested_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9)",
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
                match insert_pending(sql, input.role, &tuple, now_ms)? {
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

/// The owner's decision on the card's own pending binding: the id, role and echoed tuple must all match.
/// A binding is decided once and a denial never blocks a later request.
pub fn decide_approval(
    sql: &Connection,
    role: &str,
    approval_id: &str,
    tuple: &ApprovalTuple,
    approve: bool,
    decided_by: &str,
    now_ms: i64,
) -> Result<(), GovernanceError> {
    let role = exact_id("role", role)?;
    let state = if approve { "approved" } else { "denied" };
    let changed = sql
        .prepare_cached(
            "UPDATE model_approval_bindings SET state = ?2, decided_at_ms = ?3, decided_by = ?4
             WHERE approval_id = ?1 AND state = 'pending' AND role = ?5 AND route_spec = ?6
               AND selected_model = ?7 AND reasoning_effort = ?8 AND account_id = ?9
               AND account_generation = ?10 AND policy_revision = ?11",
        )?
        .execute(params![
            approval_id,
            state,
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
    if changed == 1 {
        Ok(())
    } else {
        Err(GovernanceError::Stale)
    }
}

/// Runs immediately before dispatch, inside the delivery fence (`harness::session_store::revalidate_delivery`) and
/// the same Tx: re-reads policy, account generation and `live` quota/eligibility, then moves the exact handed-out
/// binding approved→used. Ungated dispatches pass `None` and are still re-checked for eligibility and quota.
pub fn recheck_before_dispatch(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    live: &dyn LiveDispatchState,
    approval: Option<&ApprovedDispatch>,
    now_ms: i64,
) -> Result<(), GovernanceError> {
    let current = match (assess(sql, input, live)?, approval) {
        (Assessment::Reject(reason), _) => return Err(GovernanceError::Rejected(reason)),
        (Assessment::Admit, None) => return Ok(()),
        (Assessment::Approved(current), Some(handed)) if current == *handed => current,
        _ => return Err(GovernanceError::Stale),
    };
    let tuple = &current.tuple;
    let consumed = sql
        .prepare_cached(
            "UPDATE model_approval_bindings SET state = 'used', used_at_ms = ?2
             WHERE approval_id = ?1 AND state = 'approved' AND role = ?3 AND route_spec = ?4
               AND selected_model = ?5 AND reasoning_effort = ?6 AND account_id = ?7
               AND account_generation = ?8 AND policy_revision = ?9
               AND account_generation =
                   (SELECT generation FROM account_sources WHERE account_id = ?7 AND enabled = 1)
               AND policy_revision = COALESCE(
                   (SELECT policy_revision FROM model_approval_policies WHERE role = ?3 AND model = ?5), ?10)",
        )?
        .execute(params![
            current.approval_id,
            now_ms,
            input.role,
            tuple.route_spec,
            tuple.selected_model,
            tuple.reasoning_effort,
            tuple.account_id,
            db_int(tuple.account_generation),
            db_int(tuple.policy_revision),
            db_int(DEFAULT_POLICY_REVISION),
        ])?;
    if consumed == 1 {
        Ok(())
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
    if is_strict_role(role) || policy.gated() {
        Err(GovernanceError::ExecutedModelMismatch(mismatch))
    } else {
        Ok(ExecutedModelCheck::Surfaced(mismatch))
    }
}

// parked: the caller persists mismatches once guardrail_events.kind (0007) and GuardrailKind admit executed_model_mismatch.
/// Verifies the provider-reported model against the authorized entry under the current (role, model) policy.
pub fn verify_executed_model(
    sql: &Connection,
    authorized: &GovernanceInput<'_>,
    executed_model: &str,
) -> Result<ExecutedModelCheck, GovernanceError> {
    let policy = load_policy(sql, authorized.role, &authorized.route.model_key)?;
    executed_model_check(authorized, &policy, executed_model)
}

/// F184: why a spawn call's arguments would bypass server-side routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnBypass {
    OverrideKey(String),
    UnadvertisedPool(String),
    /// A `route_ref` in any shape or kind other than an exact `{kind: pool|pools, id}` object.
    UnsupportedRouteRef,
}

fn is_override_key(key: &str) -> bool {
    let normalized: String = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    OVERRIDE_EXACT.contains(&normalized.as_str())
        || OVERRIDE_STEMS
            .iter()
            .any(|stem| normalized.starts_with(stem) || normalized.ends_with(stem))
}

fn scan_overrides(value: &Value) -> Result<(), SpawnBypass> {
    match value {
        Value::Object(map) => map.iter().try_for_each(|(key, nested)| {
            if is_override_key(key) {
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
    if !matches!(route_ref.kind.as_str(), "pool" | "pools") {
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

/// F184 deny-by-default raw guard: no override key at any depth and only an exactly understood `route_ref`.
pub fn check_spawn_args(
    args: &Map<String, Value>,
    advertised_pools: &BTreeSet<String>,
) -> Result<(), SpawnBypass> {
    args.iter().try_for_each(|(key, value)| {
        if is_override_key(key) {
            Err(SpawnBypass::OverrideKey(key.clone()))
        } else {
            scan_overrides(value)
        }
    })?;
    match args.get("route_ref") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Object(raw)) => {
            authorize_route_ref(Some(&raw_route_ref(raw)?), advertised_pools)
        }
        Some(_) => Err(SpawnBypass::UnsupportedRouteRef),
    }
}

pub(crate) fn set_model_approval_policy(
    _tx: &mut crate::storage::Tx,
    _request: &akort_proto::v1::SetModelApprovalPolicyRequest,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub(crate) fn approve_model(
    _tx: &mut crate::storage::Tx,
    _request: &akort_proto::v1::ApproveModelRequest,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub(crate) fn deny_model(
    _tx: &mut crate::storage::Tx,
    _request: &akort_proto::v1::DenyModelRequest,
) -> crate::storage::Decision {
    Err(crate::error::unsupported())
}

pub fn get_model_approval_policy(
    _sql: &rusqlite::Connection,
    _request: &akort_proto::v1::GetModelApprovalPolicyRequest,
) -> Result<akort_proto::v1::ModelApprovalPolicy, crate::error::DaemonError> {
    Err(crate::error::DaemonError::Unsupported(
        "GetModelApprovalPolicy".into(),
    ))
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
        endpoint_fingerprint: None,
    };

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
        let first = insert_pending(&conn, "implementer", &tuple, 1).expect("insert");
        assert!(first.is_some());
        assert_eq!(
            insert_pending(&conn, "implementer", &tuple, 2).expect("conflict"),
            None
        );
        assert_eq!(
            find_binding(&conn, "implementer", &tuple)
                .expect("read")
                .map(|(id, _)| id),
            first
        );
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
