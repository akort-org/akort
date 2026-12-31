use super::*;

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
    /// The account has no `account_sources` row, so nothing says what it reaches.
    AccountNotRegistered,
    /// No CLI agent of `harness` can run on the account's binding, not even one that was started on it before.
    UnsupportedBinding {
        kind: &'static str,
        harness: &'static str,
    },
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedBinding { kind, harness } => write!(
                f,
                "the account is reached through {kind}, which {harness} agents cannot use yet. Choose another account for this agent."
            ),
            other => write!(f, "{other:?}"),
        }
    }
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
pub(super) enum BindingState {
    Pending,
    Approved,
}

/// What the ledger says about a dispatch, without writing.
pub(super) enum Assessment {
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
