// SPDX-License-Identifier: AGPL-3.0-only
//! Track 4B §1 strict model and quota governance: one gate for every pre-dispatch path, approvals bound to the
//! exact resolved tuple in `model_approval_bindings`, consumed once at dispatch, and executed-model verification.

use std::collections::BTreeSet;

use akort_proto::v1;
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value};

/// F196: the one stored form of an absent reasoning effort, so `None`, `""` and blanks never drift apart.
pub const NO_REASONING_EFFORT: &str = "none";
/// The revision of a built-in default policy; `put_policy` starts explicit rows above it so they stale default approvals.
pub const DEFAULT_POLICY_REVISION: u64 = 1;
/// Scarce tiers that need the owner when no `model_approval_policies` row exists.
pub const SCARCE_TIER_MODELS: &[&str] = &["gpt-6.3-astra"];
/// The adapter whose dispatch target is the account key itself rather than its pool or harness alias.
pub const LOCAL_V1_ADAPTER: &str = "local-v1";
/// Agent-supplied spawn arguments that would pick a model, provider or effort around the role chain.
pub const OVERRIDE_KEYS: &[&str] = &[
    "model",
    "model_key",
    "provider",
    "provider_key",
    "effort",
    "effort_key",
    "reasoning_effort",
];

#[derive(Debug, thiserror::Error)]
pub enum GovernanceError {
    #[error("approval tuple field {0} is empty or invalid")]
    InvalidTuple(&'static str),
    #[error("the approval is stale, already used, or does not match this dispatch")]
    Stale,
    #[error("dispatch refused: {0:?}")]
    Rejected(RejectReason),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
}

/// The canonical reasoning effort: trimmed, with absent and blank mapped to [`NO_REASONING_EFFORT`].
pub fn canonical_effort(effort: Option<&str>) -> String {
    match effort.map(str::trim) {
        None | Some("") => NO_REASONING_EFFORT.to_owned(),
        Some(effort) => effort.to_owned(),
    }
}

/// The route identity an approval binds: Local /v1 routes by the dispatched account key, others by harness and pool.
fn route_spec(route: &v1::RouteTarget, adapter_key: &str, dispatch_account_key: &str) -> String {
    let parts = if adapter_key == LOCAL_V1_ADAPTER {
        vec![
            LOCAL_V1_ADAPTER,
            route.environment_id.trim(),
            dispatch_account_key,
        ]
    } else {
        vec![
            adapter_key,
            route.environment_id.trim(),
            route.harness_key.trim(),
            route.pool_key.trim(),
        ]
    };
    serde_json::Value::from(parts).to_string()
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
    pub fn new(
        route: &v1::RouteTarget,
        adapter_key: &str,
        dispatch_account_key: &str,
        account_generation: u64,
        policy_revision: u64,
    ) -> Result<Self, GovernanceError> {
        let selected_model = route.model_key.trim();
        let account_id = dispatch_account_key.trim();
        if selected_model.is_empty() {
            return Err(GovernanceError::InvalidTuple("selected_model"));
        }
        if account_id.is_empty() {
            return Err(GovernanceError::InvalidTuple("account_id"));
        }
        if account_generation == 0 {
            return Err(GovernanceError::InvalidTuple("account_generation"));
        }
        if policy_revision == 0 {
            return Err(GovernanceError::InvalidTuple("policy_revision"));
        }
        Ok(Self {
            route_spec: route_spec(route, adapter_key.trim(), account_id),
            selected_model: selected_model.to_owned(),
            reasoning_effort: canonical_effort(route.effort_key.as_deref()),
            account_id: account_id.to_owned(),
            account_generation,
            policy_revision,
        })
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

/// One resolved pin about to dispatch: the route, the account the daemon will dispatch with, and its quota.
#[derive(Debug, Clone)]
pub struct GovernanceInput<'a> {
    pub kind: DispatchKind,
    pub role: &'a str,
    pub route: &'a v1::RouteTarget,
    pub adapter_key: &'a str,
    pub dispatch_account_key: &'a str,
    /// `None` when unknown, which fails closed against a quota floor.
    pub remaining_quota_pct: Option<u8>,
    /// The chain entry may only be reached by failover.
    pub fallback_only: bool,
    /// The role's standard primary model, offered as the alternative on the owner card.
    pub standard_primary_model: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalChoice {
    AllowThis { model: String, effort: String },
    UseStandard { role: String, primary_model: String },
}

/// `model_approval_bindings` has no scope column and consumes a binding on use, so only `Once` is offered today.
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
    /// Approval needs an enabled `account_sources` row to bind its generation.
    AccountNotRegistered,
    ApprovalDenied,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GovernanceDecision {
    Admit {
        approval_id: Option<String>,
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
}

/// Pure pre-gate: `Ok(true)` when the dispatch needs a matching owner approval.
pub fn approval_requirement(
    input: &GovernanceInput<'_>,
    policy: &EffectivePolicy,
) -> Result<bool, RejectReason> {
    if input.fallback_only && input.kind != DispatchKind::Failover {
        return Err(RejectReason::FallbackOnly);
    }
    if input.remaining_quota_pct == Some(0) {
        return Err(RejectReason::HardCap);
    }
    let below_floor = policy
        .min_remaining_quota_pct
        .is_some_and(|floor| input.remaining_quota_pct.is_none_or(|left| left < floor));
    Ok(policy.require_owner_approval || below_floor)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingState {
    Pending,
    Approved,
    Denied,
}

/// What the ledger says about a dispatch, without writing.
enum Assessment {
    Admit,
    Approved(String),
    Pending(String, ApprovalTuple),
    Unrequested(ApprovalTuple),
    Reject(RejectReason),
}

fn selected_model(input: &GovernanceInput<'_>) -> String {
    input.route.model_key.trim().to_owned()
}

/// Reads the (role, model) policy row, else the built-in default.
pub fn load_policy(
    sql: &Connection,
    role: &str,
    model: &str,
) -> Result<EffectivePolicy, GovernanceError> {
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
    if role.trim().is_empty() || model.trim().is_empty() {
        return Err(GovernanceError::InvalidTuple("policy key"));
    }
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
            return Ok(u64::try_from(revision).unwrap_or(0));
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
            let first = i64::try_from(DEFAULT_POLICY_REVISION + 1).unwrap_or(i64::MAX);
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
               AND state IN ('pending','approved','denied')
             ORDER BY CASE state WHEN 'approved' THEN 0 WHEN 'pending' THEN 1 ELSE 2 END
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
        .and_then(|(id, state)| {
            let state = match state.as_str() {
                "pending" => BindingState::Pending,
                "approved" => BindingState::Approved,
                "denied" => BindingState::Denied,
                _ => return None,
            };
            Some((id, state))
        }))
}

fn db_int(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn assess(sql: &Connection, input: &GovernanceInput<'_>) -> Result<Assessment, GovernanceError> {
    let model = selected_model(input);
    let policy = load_policy(sql, input.role, &model)?;
    match approval_requirement(input, &policy) {
        Err(reason) => return Ok(Assessment::Reject(reason)),
        Ok(false) => return Ok(Assessment::Admit),
        Ok(true) => {}
    }
    let Some(generation) = account_generation(sql, input.dispatch_account_key.trim())? else {
        return Ok(Assessment::Reject(RejectReason::AccountNotRegistered));
    };
    let tuple = ApprovalTuple::new(
        input.route,
        input.adapter_key,
        input.dispatch_account_key,
        generation,
        policy.policy_revision,
    )?;
    Ok(match find_binding(sql, input.role, &tuple)? {
        Some((id, BindingState::Approved)) => Assessment::Approved(id),
        Some((id, BindingState::Pending)) => Assessment::Pending(id, tuple),
        Some((_, BindingState::Denied)) => Assessment::Reject(RejectReason::ApprovalDenied),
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
        .map(str::trim)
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

/// The single governance gate for every new pin; records a pending binding when the owner must decide.
pub fn evaluate(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    now_ms: i64,
) -> Result<GovernanceDecision, GovernanceError> {
    Ok(match assess(sql, input)? {
        Assessment::Admit => GovernanceDecision::Admit { approval_id: None },
        Assessment::Approved(id) => GovernanceDecision::Admit {
            approval_id: Some(id),
        },
        Assessment::Pending(id, tuple) => owner_card(input, id, tuple),
        Assessment::Unrequested(tuple) => {
            let approval_id = uuid::Uuid::now_v7().to_string();
            sql.prepare_cached(
                "INSERT INTO model_approval_bindings
                   (approval_id, role, route_spec, selected_model, reasoning_effort, account_id,
                    account_generation, policy_revision, state, requested_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', ?9)",
            )?
            .execute(params![
                approval_id,
                input.role,
                tuple.route_spec,
                tuple.selected_model,
                tuple.reasoning_effort,
                tuple.account_id,
                db_int(tuple.account_generation),
                db_int(tuple.policy_revision),
                now_ms,
            ])?;
            owner_card(input, approval_id, tuple)
        }
        Assessment::Reject(reason) => GovernanceDecision::Reject(reason),
    })
}

/// The owner's decision on a pending binding; a binding is decided once.
pub fn decide_approval(
    sql: &Connection,
    approval_id: &str,
    approve: bool,
    decided_by: &str,
    now_ms: i64,
) -> Result<(), GovernanceError> {
    let state = if approve { "approved" } else { "denied" };
    let changed = sql
        .prepare_cached(
            "UPDATE model_approval_bindings SET state = ?2, decided_at_ms = ?3, decided_by = ?4
             WHERE approval_id = ?1 AND state = 'pending'",
        )?
        .execute(params![approval_id, state, now_ms, decided_by])?;
    if changed == 1 {
        Ok(())
    } else {
        Err(GovernanceError::Stale)
    }
}

/// Runs immediately before dispatch: re-reads policy and account generation and moves the binding approved→used.
pub fn recheck_before_dispatch(
    sql: &Connection,
    input: &GovernanceInput<'_>,
    approval_id: Option<&str>,
    now_ms: i64,
) -> Result<(), GovernanceError> {
    let current = match assess(sql, input)? {
        Assessment::Reject(reason) => return Err(GovernanceError::Rejected(reason)),
        Assessment::Admit if approval_id.is_none() => return Ok(()),
        Assessment::Approved(id) if Some(id.as_str()) == approval_id => id,
        _ => return Err(GovernanceError::Stale),
    };
    let account_id = input.dispatch_account_key.trim();
    let model = selected_model(input);
    let consumed = sql
        .prepare_cached(
            "UPDATE model_approval_bindings SET state = 'used', used_at_ms = ?2
             WHERE approval_id = ?1 AND state = 'approved' AND role = ?3 AND selected_model = ?4
               AND account_id = ?5
               AND account_generation =
                   (SELECT generation FROM account_sources WHERE account_id = ?5 AND enabled = 1)
               AND policy_revision = COALESCE(
                   (SELECT policy_revision FROM model_approval_policies WHERE role = ?3 AND model = ?4), ?6)",
        )?
        .execute(params![
            current,
            now_ms,
            input.role,
            model,
            account_id,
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

/// `Err` on a strict role, `Ok(Some)` to surface the discrepancy elsewhere; an unreported model is a mismatch.
// parked: the caller persists this once guardrail_events.kind (0007) and GuardrailKind admit executed_model_mismatch.
pub fn verify_executed_model(
    authorized: &GovernanceInput<'_>,
    executed_model: &str,
    strict_role: bool,
) -> Result<Option<Box<ExecutedModelMismatch>>, Box<ExecutedModelMismatch>> {
    let authorized_model = selected_model(authorized);
    let executed = executed_model.trim();
    if !executed.is_empty() && executed.eq_ignore_ascii_case(&authorized_model) {
        return Ok(None);
    }
    let account_id = authorized.dispatch_account_key.trim();
    let mismatch = Box::new(ExecutedModelMismatch {
        role: authorized.role.to_owned(),
        authorized_model,
        executed_model: executed.to_owned(),
        reasoning_effort: canonical_effort(authorized.route.effort_key.as_deref()),
        route_spec: route_spec(authorized.route, authorized.adapter_key.trim(), account_id),
        account_id: account_id.to_owned(),
    });
    if strict_role {
        Err(mismatch)
    } else {
        Ok(Some(mismatch))
    }
}

/// F184: why a spawn call's arguments would bypass server-side routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnBypass {
    OverrideKey(String),
    UnadvertisedPool(String),
}

fn override_key(args: &Map<String, Value>) -> Option<String> {
    args.keys()
        .find(|key| OVERRIDE_KEYS.contains(&key.to_ascii_lowercase().as_str()))
        .cloned()
}

/// F184: refuses model/provider/effort overrides and any `route_ref` pool the caller was not advertised.
pub fn check_spawn_args(
    args: &Map<String, Value>,
    advertised_pools: &BTreeSet<String>,
) -> Result<(), SpawnBypass> {
    if let Some(key) = override_key(args) {
        return Err(SpawnBypass::OverrideKey(key));
    }
    let Some(Value::Object(route_ref)) = args.get("route_ref") else {
        return Ok(());
    };
    if let Some(key) = override_key(route_ref) {
        return Err(SpawnBypass::OverrideKey(key));
    }
    let names_pool = route_ref
        .get("kind")
        .and_then(Value::as_str)
        .is_some_and(|kind| matches!(kind, "pool" | "pools"));
    if !names_pool {
        return Ok(());
    }
    let pool = route_ref
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if advertised_pools.contains(pool) {
        Ok(())
    } else {
        Err(SpawnBypass::UnadvertisedPool(pool.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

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
            role: "implementer",
            route,
            adapter_key: "codex",
            dispatch_account_key: "acct",
            remaining_quota_pct: Some(50),
            fallback_only: false,
            standard_primary_model: None,
        }
    }

    #[test]
    fn canonical_effort_trims_and_maps_blank_to_the_sentinel() {
        assert_eq!(canonical_effort(None), NO_REASONING_EFFORT);
        assert_eq!(canonical_effort(Some(" \t")), NO_REASONING_EFFORT);
        assert_eq!(canonical_effort(Some(" high ")), "high");
    }

    #[test]
    fn tuples_refuse_empty_or_zero_fields() {
        let ok = route("m", None);
        assert!(matches!(
            ApprovalTuple::new(&route(" ", None), "codex", "acct", 1, 1),
            Err(GovernanceError::InvalidTuple("selected_model"))
        ));
        assert!(matches!(
            ApprovalTuple::new(&ok, "codex", " ", 1, 1),
            Err(GovernanceError::InvalidTuple("account_id"))
        ));
        assert!(ApprovalTuple::new(&ok, "codex", "acct", 0, 1).is_err());
        assert!(ApprovalTuple::new(&ok, "codex", "acct", 1, 0).is_err());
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
            route_spec(&a, "codex", "acct"),
            route_spec(&b, "codex", "acct")
        );
    }

    #[test]
    fn the_requirement_follows_policy_floor_and_scarce_defaults() {
        let r = route("gpt-6.3-astra", None);
        let scarce = EffectivePolicy::default_for("gpt-6.3-astra");
        assert_eq!(approval_requirement(&input(&r), &scarce), Ok(true));
        let plain = EffectivePolicy::default_for("gpt-6.2");
        assert_eq!(approval_requirement(&input(&r), &plain), Ok(false));
        let floor = EffectivePolicy {
            min_remaining_quota_pct: Some(60),
            ..plain
        };
        assert_eq!(approval_requirement(&input(&r), &floor), Ok(true));
        let mut capped = input(&r);
        capped.remaining_quota_pct = Some(0);
        assert_eq!(
            approval_requirement(&capped, &plain),
            Err(RejectReason::HardCap)
        );
        let mut fallback = input(&r);
        fallback.fallback_only = true;
        assert_eq!(
            approval_requirement(&fallback, &plain),
            Err(RejectReason::FallbackOnly)
        );
        fallback.kind = DispatchKind::Failover;
        assert_eq!(approval_requirement(&fallback, &plain), Ok(false));
    }

    #[test]
    fn override_keys_match_case_insensitively() {
        let args = json!({ "Model": "x" })
            .as_object()
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            check_spawn_args(&args, &BTreeSet::new()),
            Err(SpawnBypass::OverrideKey("Model".into()))
        );
    }

    #[test]
    fn a_pool_route_ref_without_an_id_is_unadvertised() {
        let args = json!({ "route_ref": { "kind": "pool" } })
            .as_object()
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            check_spawn_args(&args, &BTreeSet::new()),
            Err(SpawnBypass::UnadvertisedPool(String::new()))
        );
    }

    #[test]
    fn executed_models_compare_trimmed_and_case_insensitively() {
        let r = route("GPT-6.2", Some("high"));
        assert_eq!(
            verify_executed_model(&input(&r), " gpt-6.2 ", true),
            Ok(None)
        );
        assert!(verify_executed_model(&input(&r), "gpt-6.1", true).is_err());
    }
}
