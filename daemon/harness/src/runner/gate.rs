use super::*;
pub(super) const GOVERNANCE_REFUSAL_PREFIX: &str = "model governance gate refused dispatch: ";

fn plan_node_id_of(state: &crate::state::DaemonState, agent_id: &str) -> Option<String> {
    if let Some(binding) = state
        .internal
        .agents
        .get(agent_id)
        .and_then(|meta| meta.review_binding.as_ref())
        && !binding.lane_id.is_empty()
    {
        return Some(binding.lane_id.clone());
    }
    state
        .rows::<v1::PlanNode>()
        .values()
        .find(|node| node.owner == agent_id)
        .map(|node| node.id.clone())
}

fn existing_approval(
    sql: &rusqlite::Connection,
    input: &GovernanceInput<'_>,
    tuple: &ApprovalTuple,
) -> Result<Option<ApprovedDispatch>, GovernanceError> {
    let generation = i64::try_from(tuple.account_generation()).unwrap_or(i64::MAX);
    let revision = i64::try_from(tuple.policy_revision()).unwrap_or(i64::MAX);
    let grant = sql
        .prepare_cached(
            "SELECT grant_id, scope FROM model_approval_grants
             WHERE revoked_at_ms IS NULL
               AND role = ?1 AND route_spec = ?2 AND selected_model = ?3 AND reasoning_effort = ?4
               AND account_id = ?5 AND account_generation = ?6 AND policy_revision = ?7
               AND ((scope = 'mission' AND mission_id = ?8) OR (scope = 'role' AND mission_id IS NULL))
             ORDER BY scope = 'role', grant_id LIMIT 1",
        )?
        .query_row(
            params![
                input.role,
                tuple.route_spec(),
                tuple.selected_model(),
                tuple.reasoning_effort(),
                tuple.account_id(),
                generation,
                revision,
                input.requester.mission_id,
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    if let Some((approval_id, scope)) = grant {
        let scope = match scope.as_str() {
            "mission" => ApprovalScope::Mission,
            "role" => ApprovalScope::Role,
            _ => return Ok(None),
        };
        return Ok(Some(ApprovedDispatch {
            approval_id,
            scope,
            tuple: tuple.clone(),
        }));
    }
    let binding = sql
        .prepare_cached(
            "SELECT approval_id FROM model_approval_bindings
             WHERE state = 'approved' AND scope = 'once'
               AND role = ?1 AND route_spec = ?2 AND selected_model = ?3 AND reasoning_effort = ?4
               AND account_id = ?5 AND account_generation = ?6 AND policy_revision = ?7
               AND requester_mission_id = ?8 AND requester_agent_id = ?9
             LIMIT 1",
        )?
        .query_row(
            params![
                input.role,
                tuple.route_spec(),
                tuple.selected_model(),
                tuple.reasoning_effort(),
                tuple.account_id(),
                generation,
                revision,
                input.requester.mission_id,
                input.requester.agent_id,
            ],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    Ok(binding.map(|approval_id| ApprovedDispatch {
        approval_id,
        scope: ApprovalScope::Once,
        tuple: tuple.clone(),
    }))
}

/// Marks the refusal of an agent's own account: the Owner reads its reason alone.
const ACCOUNT_REFUSAL_PREFIX: &str = "the account takes no turn: ";

/// Marks a turn whose process was started under an older login: the turn is requeued, and its next delivery relaunches the process.
const OUTDATED_LOGIN_PREFIX: &str = "outdated login: ";

pub(super) fn refused(reason: impl std::fmt::Display) -> StoreError {
    StoreError::Writer(format!("{GOVERNANCE_REFUSAL_PREFIX}{reason}"))
}

pub(crate) fn gate_error(error: StoreError) -> DispatchError {
    match error {
        StoreError::Blocked(block) => block_error(block),
        StoreError::Writer(message) if message.starts_with(OUTDATED_LOGIN_PREFIX) => {
            DispatchError::Transient(format!(
                "this agent has to be restarted because {}",
                &message[OUTDATED_LOGIN_PREFIX.len()..]
            ))
        }
        StoreError::Writer(message) if message.starts_with(ACCOUNT_REFUSAL_PREFIX) => {
            DispatchError::NotExecuted(message[ACCOUNT_REFUSAL_PREFIX.len()..].to_owned())
        }
        StoreError::Writer(message) if message.starts_with(GOVERNANCE_REFUSAL_PREFIX) => {
            // No pin is not a governance verdict: the Owner reads that text without the gate's prefix.
            if message.ends_with(NO_ROUTE_REASON) {
                return DispatchError::NotExecuted(NO_ROUTE_REASON.into());
            }
            DispatchError::NotExecuted(message)
        }
        error => DispatchError::NotExecuted(format!("{GOVERNANCE_REFUSAL_PREFIX}{error}")),
    }
}

fn present(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

/// The consuming pre-dispatch gate, run in the writer tx right before `deliver_turn`: the delivery fence first, so a
/// stale claim, moved pin or Stop fails before any once approval is spent, then the live governance gate.
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit_in_tx(
    tx: &mut Tx,
    intent: &AgentDispatch,
    auth: &store::DispatchAuthorization,
    key: &SessionKey,
    session_gen: i64,
    launch: &SessionLaunch,
    serving: ServingLogin,
    kind: DispatchKind,
) -> Result<DispatchedGovernance, StoreError> {
    store::revalidate_delivery(tx, auth, key, session_gen, launch).map_err(StoreError::Blocked)?;
    gate_in_tx(tx, &intent.agent_id, serving, kind).map_err(GateRefusal::into_store)
}

/// Why the live gate refused a pin.
enum GateRefusal {
    /// The account is closed: another account may take the turn.
    Closed(StoreError),
    Other(StoreError),
}

impl GateRefusal {
    fn of(tx: &Tx, account_key: &str, error: GovernanceError) -> Self {
        let closed = match &error {
            GovernanceError::Rejected(reason) => {
                crate::scheduler::refused_as_closed(tx, account_key, reason)
            }
            _ => Ok(None),
        };
        let closed = match closed {
            Ok(Some(closed)) => closed,
            Ok(None) => return Self::Other(refused(error)),
            Err(rejection) => {
                tracing::error!(account_id = %account_key, ?rejection, %error, "the refused account cannot be judged");
                return Self::Other(refused(error));
            }
        };
        Self::Closed(match closed.refusal(tx, account_key) {
            Some(why) => {
                tracing::warn!(code = "closed_account_refused", account_id = %account_key, ?closed, %error, "dispatch refused: the agent's account is closed");
                StoreError::Writer(format!("{ACCOUNT_REFUSAL_PREFIX}{why}"))
            }
            None => refused(error),
        })
    }

    fn into_store(self) -> StoreError {
        match self {
            Self::Closed(error) | Self::Other(error) => error,
        }
    }
}

impl From<StoreError> for GateRefusal {
    fn from(error: StoreError) -> Self {
        Self::Other(error)
    }
}

/// How [`reserve_admitted_in_tx`] left a claimed turn.
pub(super) enum Reserved {
    Admitted(Box<DispatchedGovernance>),
    /// A fence moved; the claim is pending again.
    Blocked(DispatchBlock),
    /// Its account is closed: the agent is on another one, and the claim is pending again there.
    Moved(StoreError),
    /// The gate refused it: no reservation exists, and the claim is as it was.
    Refused(StoreError),
}

/// Why the reservation's savepoint unwound.
enum Unreserved {
    Gate(Box<GateRefusal>),
    Store(StoreError),
}

impl From<crate::error::DaemonError> for Unreserved {
    fn from(error: crate::error::DaemonError) -> Self {
        Self::Store(error.into())
    }
}

/// Reserves the delivery and runs the live governance gate as one decision, so a crash never finds a reservation for a
/// turn the gate refused. A closed account is left in this same transaction, when another one admits the agent.
pub(super) fn reserve_admitted_in_tx(
    tx: &mut Tx,
    reservation: &Reservation,
    serving: ServingLogin,
    kind: DispatchKind,
) -> Result<Reserved, StoreError> {
    let agent_id = reservation.auth().agent_id.as_str();
    let decided = tx.savepoint(|tx| -> Result<_, Unreserved> {
        if let Err(block) = reservation.commit(tx).map_err(Unreserved::Store)? {
            return Ok(Reserved::Blocked(block));
        }
        let governance = gate_in_tx(tx, agent_id, serving, kind)
            .map_err(|refusal| Unreserved::Gate(Box::new(refusal)))?;
        Ok(Reserved::Admitted(Box::new(governance)))
    })?;
    let refusal = match decided {
        Ok(reserved) => return Ok(reserved),
        Err(Unreserved::Store(error)) => return Err(error),
        Err(Unreserved::Gate(refusal)) => *refusal,
    };
    settle_refusal(tx, reservation.auth(), reservation.claim(), refusal)
}

/// Every refused turn ends here, with no reservation left: a closed account is left when another one admits the agent,
/// under the fences of `auth` and `claim`.
fn settle_refusal(
    tx: &mut Tx,
    auth: &store::DispatchAuthorization,
    claim: &OutboxClaim,
    refusal: GateRefusal,
) -> Result<Reserved, StoreError> {
    let error = match refusal {
        GateRefusal::Closed(error) => error,
        GateRefusal::Other(error) => return Ok(Reserved::Refused(error)),
    };
    let (agent_id, pin_gen) = (auth.agent_id.as_str(), auth.pin_gen);
    let moved = crate::scheduler::requeue_off_closed_in_tx(tx, agent_id, claim, pin_gen)
        .map_err(|rejection| StoreError::Corrupt(format!("account failover: {rejection:?}")))?;
    Ok(match moved {
        true => Reserved::Moved(error),
        false => Reserved::Refused(error),
    })
}

/// Judges the account of a claimed turn that has no reservation: before its session is prepared, and again when that
/// preparation was refused. `None` while the account is open, a fence moved or a session is held.
pub(super) fn leave_closed_in_tx(
    tx: &mut Tx,
    auth: &store::DispatchAuthorization,
    claim: &OutboxClaim,
) -> Result<Option<Reserved>, StoreError> {
    let agent_id = auth.agent_id.as_str();
    let claimed_on = TurnFence {
        turn_gen: auth.turn_gen,
        pin_gen: auth.pin_gen,
    };
    if store::resume_fence(tx, agent_id).is_some()
        || store::turn_fence(tx, agent_id) != claimed_on
        || store::agent_has_recovery_hold(tx, agent_id)?
    {
        return Ok(None);
    }
    match probed_refusal(tx, agent_id, DispatchKind::FreshLaunch)? {
        Some(closed @ GateRefusal::Closed(_)) => settle_refusal(tx, auth, claim, closed).map(Some),
        // The gate refuses it by its own reason once the session is ready.
        Some(GateRefusal::Other(_)) | None => Ok(None),
    }
}

/// Why a probe's savepoint unwound: every outcome rolls back, so the probe never writes.
enum Probe {
    Admitted,
    Refused(Box<GateRefusal>),
    Storage(crate::error::DaemonError),
}

impl From<crate::error::DaemonError> for Probe {
    fn from(error: crate::error::DaemonError) -> Self {
        Self::Storage(error)
    }
}

/// The same live gate as `admit_in_tx`, run in a savepoint that always rolls back: refuses an ineligible, unapproved
/// or unenforceable dispatch without consuming a once approval or recording a pending binding.
pub(crate) fn probe_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    kind: DispatchKind,
) -> Result<Result<(), DispatchError>, StoreError> {
    let refusal = probed_refusal(tx, agent_id, kind)?;
    Ok(refusal.map_or(Ok(()), |refusal| Err(gate_error(refusal.into_store()))))
}

/// What the gate refuses now, with everything it wrote rolled back; `None` when it admits the turn.
fn probed_refusal(
    tx: &mut Tx,
    agent_id: &str,
    kind: DispatchKind,
) -> Result<Option<GateRefusal>, StoreError> {
    let unwound = tx
        .savepoint(|tx| -> Result<std::convert::Infallible, Probe> {
            // Nothing is launched yet, and its admission is thrown away.
            match gate_in_tx(tx, agent_id, ServingLogin::Unrecorded, kind) {
                Ok(_) => Err(Probe::Admitted),
                Err(refusal) => Err(Probe::Refused(Box::new(refusal))),
            }
        })
        .map_err(|error| StoreError::Writer(error.to_string()))?;
    match unwound {
        Err(Probe::Admitted) => Ok(None),
        Err(Probe::Refused(refusal)) => Ok(Some(*refusal)),
        Err(Probe::Storage(error)) => Err(StoreError::Writer(error.to_string())),
        Ok(never) => match never {},
    }
}

/// The live governance gate for `agent_id`'s pin: exact route identity, honored effort, account source,
/// live eligibility, the policy recheck (consuming a once approval) and the login of the process that runs the turn;
/// fails closed on anything missing. A refusal must unwind, which gives a consumed approval back.
fn gate_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    serving: ServingLogin,
    kind: DispatchKind,
) -> Result<DispatchedGovernance, GateRefusal> {
    let agent = tx
        .get::<v1::Agent>(agent_id)
        .cloned()
        .ok_or_else(|| refused(format_args!("agent {agent_id} has no row")))?;
    let pin = tx
        .get::<v1::Pin>(agent_id)
        .cloned()
        .ok_or_else(|| refused(NO_ROUTE_REASON))?;
    let route = pin
        .route
        .clone()
        .ok_or_else(|| refused(format_args!("agent {agent_id} has no route")))?;
    let meta = tx.internal_ref().agents.get(agent_id);
    let mission_id = meta.map(|meta| meta.mission_id.clone()).unwrap_or_default();
    let route_ordinal = meta.map_or(0, |meta| meta.route_ordinal);
    let (Some(_), Some(_), Some(_), Some(_)) = (
        present(&route.model_key),
        present(&agent.role_key),
        present(&mission_id),
        present(&pin.account_key),
    ) else {
        return Err(refused(format_args!(
            "agent {agent_id} has no complete route identity (model, role, mission, account)"
        ))
        .into());
    };
    let execution_env = match agent.execution_environment_id.as_str() {
        "" => tx.env,
        env => env,
    };
    if governance::effort_refusal(tx.state(), &route, execution_env).is_some() {
        return Err(refused("reasoning effort cannot be enforced by the runtime adapter").into());
    }
    let chain_entry = if route_ordinal == 0 {
        ChainEntry::Standard
    } else {
        ChainEntry::FallbackOnly {
            failover_eligible: true,
        }
    };
    let adapter_key = route.harness_key.clone();
    let endpoint_fingerprint = (adapter_key == governance::LOCAL_V1_ADAPTER)
        .then(|| {
            let meta = tx.internal_ref().accounts.get(&pin.account_key)?;
            meta.endpoint.as_ref()
        })
        .flatten()
        .map(governance::endpoint_fingerprint);
    let plan_node_id = plan_node_id_of(tx.state(), agent_id);
    let now_ms = tx.now.timestamp_millis();
    let input = GovernanceInput {
        kind,
        requester: ApprovalRequester {
            mission_id: &mission_id,
            agent_id,
        },
        role: &agent.role_key,
        route: &route,
        adapter_key: &adapter_key,
        dispatch_account_key: &pin.account_key,
        endpoint_fingerprint: endpoint_fingerprint.as_deref(),
        chain_entry,
        standard_primary_model: None,
    };
    let live = governance::DispatchLiveState {
        state: tx.state(),
        now_ms,
    };
    let policy = match governance::recheck_before_dispatch(tx.sql, &input, &live, None, now_ms) {
        Ok(policy) => policy,
        Err(GovernanceError::Stale) => {
            let current_policy = governance::load_policy(tx.sql, &agent.role_key, &route.model_key)
                .map_err(refused)?;
            let generation = governance::account_generation(tx.sql, &pin.account_key)
                .map_err(refused)?
                .ok_or_else(|| refused(GovernanceError::Stale))?;
            let tuple = ApprovalTuple::new(
                &route,
                &adapter_key,
                &pin.account_key,
                endpoint_fingerprint.as_deref(),
                generation,
                current_policy.policy_revision,
            )
            .map_err(refused)?;
            let approval = existing_approval(tx.sql, &input, &tuple).map_err(refused)?;
            governance::recheck_before_dispatch(tx.sql, &input, &live, approval.as_ref(), now_ms)
                .map_err(|error| GateRefusal::of(tx, &pin.account_key, error))?
        }
        Err(error) => return Err(GateRefusal::of(tx, &pin.account_key, error)),
    };
    let current = accounts::credential_state(tx.sql, &pin.account_key).map_err(refused)?;
    let credential_epoch = match serving.admitted_epoch(&pin.account_key, current) {
        Ok(epoch) => epoch,
        Err(why) => {
            tracing::warn!(code = "login_changed_before_delivery", %agent_id, account_id = %pin.account_key, %why, "the turn is requeued and its process relaunched");
            return Err(StoreError::Writer(format!("{OUTDATED_LOGIN_PREFIX}{why}")).into());
        }
    };
    Ok(DispatchedGovernance {
        policy,
        mission_id,
        agent_id: agent_id.to_owned(),
        plan_node_id,
        role: agent.role_key,
        route,
        adapter_key,
        account_id: pin.account_key,
        credential_epoch,
        endpoint_fingerprint,
        chain_entry,
    })
}
