use akort_accounts::account_health_admits;
use prost::Message;

use super::world::{AccountRec, FallbackState, PendingRouteSwitch, World, bump, ref_id, ts};
use super::{Committed, Outcome, Rejection, Shared, check_revision, issue, revision_conflict};
use crate::v1::event::Change;
use crate::{ClientError, staging, v1};

type R<T> = Result<T, ClientError>;

use v1::AccountLifecycleStatus as Status;

fn status_of(account: &v1::Account) -> Option<Status> {
    account.status.and_then(|s| Status::try_from(s).ok())
}

fn mode_of(route: &v1::RouteTarget) -> Option<v1::RouteExecutionMode> {
    route
        .execution_mode
        .and_then(|m| v1::RouteExecutionMode::try_from(m).ok())
}

/// Mirrors the daemon's `handoff::keeps_pin`: the installed pin already is this full target, so no new generation starts.
fn keeps_pin(pin: &v1::Pin, route: &v1::RouteTarget, account_key: &str) -> bool {
    pin.account_key == account_key && pin.route.as_ref() == Some(route)
}

/// Why a pin moves; drives Tier 1 versus Tier 2 eligibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MoveCause {
    MacroQuota,
    SustainedOutage,
    ModelError,
    ForcedDrain,
}

impl MoveCause {
    fn error_class(self) -> Option<v1::ErrorClass> {
        match self {
            Self::MacroQuota => Some(v1::ErrorClass::MacroQuotaExhausted),
            Self::SustainedOutage => Some(v1::ErrorClass::ProviderOutage),
            Self::ModelError => Some(v1::ErrorClass::FatalConfig),
            Self::ForcedDrain => None,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::MacroQuota => "macro_quota",
            Self::SustainedOutage => "sustained_outage",
            Self::ModelError => "model_error",
            Self::ForcedDrain => "forced_drain",
        }
    }

    fn handoff_reason(self) -> v1::HandoffReason {
        match self {
            Self::MacroQuota | Self::ForcedDrain => v1::HandoffReason::Quota,
            Self::SustainedOutage | Self::ModelError => v1::HandoffReason::Outage,
        }
    }
}

/// The daemon's `outage_threshold_secs`: a stored value no write accepts never fails over.
pub(crate) fn outage_threshold_secs(policy_id: &str, trigger: &v1::FallbackTrigger) -> Option<u64> {
    let secs = trigger.on_provider_outage_after_secs;
    if let Err(error) = akort_proto::validate_outage_failover_secs(secs) {
        tracing::error!(%policy_id, %error, "a fallback policy has an invalid outage threshold; it causes no failover");
        return None;
    }
    secs
}

impl World {
    /// Whether the account can take work now and its harness can use its source.
    fn account_eligible(&self, key: &str) -> bool {
        self.account_admits(key) && self.governance.unsupported_binding(key).is_none()
    }

    fn account_admits(&self, key: &str) -> bool {
        self.accounts.get(key).is_some_and(|a| {
            let slots_ok = match (a.account.slots_used, a.account.slots_total) {
                (Some(used), Some(total)) => used < total,
                _ => true,
            };
            status_of(&a.account) == Some(Status::AccountStatusActive)
                && account_health_admits(&a.account)
                && a.outage_since.is_none()
                && !a.fatal
                && slots_ok
                && self.governance.sign_in_order(key).is_some()
        })
    }

    pub(crate) fn resolve_route_account(
        &self,
        target_route: &v1::RouteTarget,
        target_account_key: Option<&str>,
    ) -> Result<String, Rejection> {
        if self
            .pools
            .get(&target_route.pool_key)
            .is_some_and(|pool| pool.harness_key != target_route.harness_key)
        {
            return Err(issue(v1::IssueCode::InvalidArgument));
        }
        match target_account_key.filter(|k| !k.is_empty()) {
            Some(key) => {
                let acc = self
                    .accounts
                    .get(key)
                    .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                if acc.pool_key != target_route.pool_key
                    || acc.account.harness_key != target_route.harness_key
                {
                    return Err(issue(v1::IssueCode::InvalidArgument));
                }
                let model = &target_route.model_key;
                if !self.governance.has_source(key) {
                    return Err(unregistered_account(&acc.account, key, model));
                }
                if let Some(kind) = self.governance.unsupported_binding(key) {
                    return Err(unsupported_account(self, &acc.account, key, kind));
                }
                if !self.account_eligible(key) {
                    return Err(refused_account(&acc.account, key, model));
                }
                Ok(key.to_owned())
            }
            None => self
                .best_account(&target_route.pool_key, &[])
                .filter(|key| {
                    self.accounts
                        .get(key)
                        .is_some_and(|a| a.account.harness_key == target_route.harness_key)
                })
                .ok_or_else(|| gate(self, "pool_exhausted", &target_route.pool_key)),
        }
    }

    /// The pool's first eligible account in sign-in order: by its source's priority, then id.
    pub(crate) fn best_account(&self, pool: &str, exclude: &[&str]) -> Option<String> {
        self.accounts
            .iter()
            .filter(|(key, rec)| rec.pool_key == pool && !exclude.contains(&key.as_str()))
            .filter(|(key, _)| self.account_admits(key))
            .filter(|(key, _)| {
                let kind = self.governance.unsupported_binding(key);
                if let Some(kind) = kind {
                    tracing::warn!(
                        code = "account_binding_unsupported",
                        account_id = %key,
                        kind,
                        "an account no agent of its harness can use yet is skipped"
                    );
                }
                kind.is_none()
            })
            .min_by_key(|(key, _)| self.governance.sign_in_order(key))
            .map(|(key, _)| key.clone())
    }

    /// Resolves the effective policy: mission override, then role, then harness pool.
    pub(crate) fn policy_for(&self, agent_id: &str) -> Option<String> {
        use v1::fallback_policy::Scope;
        let rec = self.agents.get(agent_id)?;
        let pool = self
            .pins
            .get(agent_id)
            .and_then(|p| p.route.as_ref())
            .map(|r| r.pool_key.clone());
        let find = |pred: &dyn Fn(&Scope) -> bool| {
            self.policies
                .iter()
                .find(|(_, p)| p.scope.as_ref().is_some_and(pred))
                .map(|(id, _)| id.clone())
        };
        find(&|s| matches!(s, Scope::MissionId(m) if *m == rec.mission_id))
            .or_else(|| find(&|s| matches!(s, Scope::RoleKey(r) if *r == rec.agent.role_key)))
            .or_else(|| find(&|s| matches!(s, Scope::PoolKey(p) if Some(p) == pool.as_ref())))
    }

    pub(crate) fn policy_by_role(&self, role: &str) -> Option<String> {
        use v1::fallback_policy::Scope;
        self.policies
            .iter()
            .find(|(_, p)| matches!(&p.scope, Some(Scope::RoleKey(r)) if r == role))
            .map(|(id, _)| id.clone())
    }

    fn chain_entries(&self, policy_id: &str) -> Vec<v1::FallbackEntry> {
        let Some(chain) = self.policies.get(policy_id).and_then(|p| p.chain.as_ref()) else {
            return Vec::new();
        };
        let chain_id = ref_id(&chain.r#ref).to_owned();
        self.fallback_entries
            .iter()
            .filter(|((c, _), _)| *c == chain_id)
            .map(|(_, e)| e.clone())
            .collect()
    }

    pub(crate) fn effective_trigger(
        &self,
        policy_id: &str,
        entry_index: Option<u64>,
    ) -> v1::FallbackTrigger {
        let policy = self.policies.get(policy_id);
        let base = policy.and_then(|p| p.trigger).unwrap_or_default();
        entry_index
            .and_then(|index| {
                self.chain_entries(policy_id)
                    .into_iter()
                    .find(|e| e.ordinal == index)
            })
            .and_then(|e| e.trigger_override)
            .unwrap_or(base)
    }

    /// Validates the origin-host invariant: local routes run on the agent's host, remote routes only infer elsewhere.
    fn route_usable(&self, agent_id: &str, route: &v1::RouteTarget) -> bool {
        let Some(origin) = self
            .agents
            .get(agent_id)
            .map(|a| a.agent.execution_environment_id.clone())
        else {
            return false;
        };
        match mode_of(route) {
            Some(v1::RouteExecutionMode::LocalExecution) => route.environment_id == origin,
            Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution) => {
                route.environment_id != origin
                    && self
                        .capacities
                        .get(&(route.environment_id.clone(), "gpu".to_owned()))
                        .copied()
                        .unwrap_or(0)
                        > self
                            .leases
                            .values()
                            .filter(|l| {
                                l.environment_id == route.environment_id && l.resource_key == "gpu"
                            })
                            .map(|l| l.slots)
                            .sum::<u32>()
            }
            None => false,
        }
    }

    /// Replaces an agent's pin with a new generation; reserves or releases the remote inference slot.
    pub(crate) fn repin(
        &mut self,
        agent_id: &str,
        route: v1::RouteTarget,
        account: &str,
        kind: v1::RouteEventKind,
        cause: Option<v1::ErrorClass>,
        reason: &str,
    ) -> Option<v1::Pin> {
        self.repin_inner(agent_id, route, account, kind, cause, reason, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn repin_with_handoff(
        &mut self,
        agent_id: &str,
        route: v1::RouteTarget,
        account: &str,
        kind: v1::RouteEventKind,
        cause: Option<v1::ErrorClass>,
        reason: &str,
        handoff_reason: v1::HandoffReason,
        context_policy: v1::ContextPolicy,
    ) -> Option<v1::Pin> {
        self.repin_inner(
            agent_id,
            route,
            account,
            kind,
            cause,
            reason,
            Some((handoff_reason, context_policy)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn repin_inner(
        &mut self,
        agent_id: &str,
        route: v1::RouteTarget,
        account: &str,
        kind: v1::RouteEventKind,
        cause: Option<v1::ErrorClass>,
        reason: &str,
        handoff: Option<(v1::HandoffReason, v1::ContextPolicy)>,
    ) -> Option<v1::Pin> {
        let old = self.pins.get(agent_id).cloned();
        let lease =
            if mode_of(&route) == Some(v1::RouteExecutionMode::RemoteInferenceLocalExecution) {
                Some(self.try_acquire(&route.environment_id, "gpu", agent_id, 1)?)
            } else {
                None
            };
        if let Some(old_lease) = old.as_ref().and_then(|p| p.inference_slot_lease_id.clone()) {
            self.release_lease_now(&old_lease);
        }
        let generation = old.as_ref().map_or(0, |p| p.generation) + 1;
        let id = format!("pin-{agent_id}");
        let pin = v1::Pin {
            r#ref: Some(self.r("pin", &id, generation)),
            agent_id: agent_id.to_owned(),
            route: Some(route.clone()),
            account_key: account.to_owned(),
            generation,
            checkpoint_ref: Some(self.r("checkpoint", &format!("ckpt-{agent_id}-{generation}"), 1)),
            inference_slot_lease_id: lease,
        };
        self.pins.insert(agent_id.to_owned(), pin.clone());
        let from_route = old.as_ref().and_then(|p| p.route.clone());
        let from_account_key = old
            .as_ref()
            .map(|p| p.account_key.clone())
            .unwrap_or_default();
        let event_id = self.next_id("route-event");
        let event = v1::RouteEvent {
            r#ref: Some(self.r("route_event", &event_id, 1)),
            agent_id: agent_id.to_owned(),
            pin_generation: generation,
            kind: Some(kind as i32),
            from_route: from_route.clone(),
            to_route: Some(route.clone()),
            from_account_key: from_account_key.clone(),
            to_account_key: account.to_owned(),
            cause: cause.map(|c| c as i32),
            reason_code: reason.to_owned(),
            occurred_at: ts(self.now),
        };
        self.route_history.insert(event_id, event.clone());
        self.emit(Change::Pin(pin.clone()));
        self.emit(Change::RouteEvent(event));
        if let Some((handoff_reason, context_policy)) = handoff {
            self.emit_handoff_transcript(
                agent_id,
                from_route,
                route,
                &from_account_key,
                account,
                handoff_reason,
                context_policy,
                generation,
            );
        }
        let pin_ref = pin.r#ref.clone();
        self.update_agent(agent_id, |rec| {
            rec.agent.pin_ref = pin_ref;
            rec.agent.overlay = None;
        });
        if let Some(old) = old {
            self.settle_account(&old.account_key);
        }
        Some(pin)
    }

    pub(crate) fn release_pin(&mut self, agent_id: &str, kind: v1::RouteEventKind, reason: &str) {
        let Some(pin) = self.pins.remove(agent_id) else {
            return;
        };
        if let Some(lease) = pin.inference_slot_lease_id.clone() {
            self.release_lease_now(&lease);
        }
        let event_id = self.next_id("route-event");
        let event = v1::RouteEvent {
            r#ref: Some(self.r("route_event", &event_id, 1)),
            agent_id: agent_id.to_owned(),
            pin_generation: pin.generation,
            kind: Some(kind as i32),
            from_route: pin.route.clone(),
            to_route: None,
            from_account_key: pin.account_key.clone(),
            to_account_key: String::new(),
            cause: None,
            reason_code: reason.to_owned(),
            occurred_at: ts(self.now),
        };
        self.route_history.insert(event_id, event.clone());
        let deleted = self.r("pin", ref_id(&pin.r#ref), pin.generation + 1);
        self.emit(Change::Deleted(deleted));
        self.emit(Change::RouteEvent(event));
        self.fallback.remove(agent_id);
        if let Some(pending) = self.pending_routes.remove(agent_id) {
            self.settle_pending_route_rejected(
                pending,
                v1::IssueCode::GateBlocked,
                pin.generation,
                None,
            );
        }
        self.settle_account(&pin.account_key);
    }

    /// Adds an account and counts it on its pool, making the pool when it is new.
    pub(crate) fn insert_account(
        &mut self,
        harness_key: &str,
        pool_key: &str,
        account_key: &str,
        label: &str,
    ) {
        let pool_ref = self.r("pool", pool_key, 0);
        let pool = self
            .pools
            .entry(pool_key.to_owned())
            .or_insert_with(|| v1::Pool {
                r#ref: Some(pool_ref),
                pool_key: pool_key.to_owned(),
                harness_key: harness_key.to_owned(),
                label: pool_key.to_owned(),
                account_count: 0,
            });
        pool.account_count += 1;
        bump(&mut pool.r#ref);
        let account = v1::Account {
            r#ref: Some(self.r("account", account_key, 0)),
            harness_key: harness_key.to_owned(),
            label: label.to_owned(),
            quotas_ref: Some(self.r("quotas", account_key, 1)),
            ..Default::default()
        };
        self.accounts.insert(
            account_key.to_owned(),
            AccountRec {
                account,
                pool_key: pool_key.to_owned(),
                outage_since: None,
                fatal: false,
            },
        );
        self.labels.insert(
            format!("account:{account_key}"),
            format!("{label} · {pool_key}"),
        );
    }

    pub(crate) fn activate_account(&mut self, account_key: &str) -> Result<v1::Ref, Rejection> {
        let rec = self
            .accounts
            .get_mut(account_key)
            .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
        rec.account.status = Some(Status::AccountStatusActive as i32);
        rec.account.pending_status = None;
        rec.account.health = Some(v1::AccountHealth::Unknown as i32);
        rec.account.measured_at = None;
        rec.outage_since = None;
        rec.fatal = false;
        bump(&mut rec.account.r#ref);
        let account = rec.account.clone();
        let r = account.r#ref.clone().unwrap_or_default();
        self.emit(Change::Account(account));
        Ok(r)
    }

    fn pin_count(&self, account: &str) -> usize {
        self.pins
            .values()
            .filter(|p| p.account_key == account)
            .count()
    }

    /// Applies a pending lifecycle destination once a draining account has no pins left.
    pub(crate) fn settle_account(&mut self, account: &str) {
        if self.pin_count(account) > 0 {
            return;
        }
        let Some(rec) = self.accounts.get_mut(account) else {
            return;
        };
        let Some(pending) = rec.account.pending_status.take() else {
            return;
        };
        rec.account.status = Some(pending);
        bump(&mut rec.account.r#ref);
        let account = rec.account.clone();
        self.emit(Change::Account(account));
    }

    /// Tier 1 (same pool, sticky until exhaustion or sustained outage) then Tier 2 (ordered chain). Returns whether the pin moved.
    pub(crate) fn fall_back(&mut self, agent_id: &str, cause: MoveCause) -> bool {
        let Some(pin) = self.pins.get(agent_id).cloned() else {
            return false;
        };
        let route = pin.route.clone().unwrap_or_default();
        let policy = self.policy_for(agent_id);
        let state = self.fallback.get(agent_id).cloned();
        if cause != MoveCause::ModelError
            && let Some(account) = self.best_account(&route.pool_key, &[pin.account_key.as_str()])
        {
            self.remember_primary(agent_id, policy.as_deref(), &pin, state.as_ref());
            return self
                .repin_with_handoff(
                    agent_id,
                    route,
                    &account,
                    v1::RouteEventKind::Rollover,
                    cause.error_class(),
                    cause.reason(),
                    cause.handoff_reason(),
                    v1::ContextPolicy::Keep,
                )
                .is_some();
        }
        let Some(policy) = policy else {
            return false;
        };
        let trigger = self.effective_trigger(&policy, state.as_ref().and_then(|s| s.chain_index));
        let allowed = match cause {
            MoveCause::MacroQuota => trigger.on_macro_quota,
            MoveCause::SustainedOutage => outage_threshold_secs(&policy, &trigger).is_some(),
            MoveCause::ModelError => trigger.on_model_error,
            MoveCause::ForcedDrain => true,
        };
        if !allowed {
            return false;
        }
        let start = state
            .as_ref()
            .and_then(|s| s.chain_index)
            .map_or(0, |i| i + 1);
        let entries = self.chain_entries(&policy);
        for entry in entries.into_iter().filter(|e| e.ordinal >= start) {
            let Some(target) = entry.route.clone() else {
                continue;
            };
            if !self.route_usable(agent_id, &target) {
                continue;
            }
            let Some(account) = self.best_account(&target.pool_key, &[pin.account_key.as_str()])
            else {
                continue;
            };
            self.remember_primary(agent_id, Some(&policy), &pin, state.as_ref());
            if self
                .repin_with_handoff(
                    agent_id,
                    target,
                    &account,
                    v1::RouteEventKind::Rollover,
                    cause.error_class(),
                    cause.reason(),
                    cause.handoff_reason(),
                    v1::ContextPolicy::Keep,
                )
                .is_some()
            {
                if let Some(s) = self.fallback.get_mut(agent_id) {
                    s.chain_index = Some(entry.ordinal);
                    s.failback_pending = false;
                }
                return true;
            }
        }
        false
    }

    fn remember_primary(
        &mut self,
        agent_id: &str,
        policy: Option<&str>,
        pin: &v1::Pin,
        state: Option<&FallbackState>,
    ) {
        if state.is_some() {
            return;
        }
        self.fallback.insert(
            agent_id.to_owned(),
            FallbackState {
                policy_id: policy.unwrap_or_default().to_owned(),
                primary_route: pin.route.clone().unwrap_or_default(),
                chain_index: None,
                failback_pending: false,
            },
        );
    }

    /// Returns a fallen-back agent to its primary route, on the first account in sign-in order as the daemon does; execution authority never moves.
    pub(crate) fn fail_back(&mut self, agent_id: &str) -> Option<v1::Pin> {
        let state = self.fallback.get(agent_id).cloned()?;
        let account = self.best_account(&state.primary_route.pool_key, &[])?;
        let pin = self.repin_with_handoff(
            agent_id,
            state.primary_route.clone(),
            &account,
            v1::RouteEventKind::Failback,
            None,
            "failback",
            v1::HandoffReason::Failback,
            v1::ContextPolicy::Keep,
        )?;
        self.fallback.remove(agent_id);
        Some(pin)
    }

    fn supersede_pending_route(&mut self, agent_id: &str, pin: &v1::Pin) {
        if let Some(s) = self.fallback.get_mut(agent_id) {
            s.failback_pending = false;
        }
        if let Some(pending) = self.pending_routes.remove(agent_id) {
            self.settle_pending_route_rejected(
                pending,
                v1::IssueCode::RevisionConflict,
                pin.generation,
                pin.r#ref.clone(),
            );
        }
    }

    fn settle_pending_route_completed(&mut self, pending: PendingRouteSwitch, pin: &v1::Pin) {
        if pending.command_id.is_empty() {
            return;
        }
        self.settle_receipt(
            &pending.device_id,
            v1::Receipt {
                client_request_id: pending.command_id,
                target: Some(pending.target),
                phase: Some(v1::ReceiptPhase::Completed as i32),
                revision: pin.generation,
                result: pin.r#ref.clone(),
                ..Default::default()
            },
        );
    }

    fn settle_pending_route_rejected(
        &mut self,
        pending: PendingRouteSwitch,
        code: v1::IssueCode,
        current_revision: u64,
        winner: Option<v1::Ref>,
    ) {
        if pending.command_id.is_empty() {
            return;
        }
        self.settle_receipt(
            &pending.device_id,
            v1::Receipt {
                client_request_id: pending.command_id,
                target: Some(pending.target),
                phase: Some(v1::ReceiptPhase::Rejected as i32),
                revision: current_revision,
                issue: Some(v1::Issue {
                    code: Some(code as i32),
                    current_revision: (code == v1::IssueCode::RevisionConflict)
                        .then_some(current_revision),
                    winner,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
    }

    /// Whether the boundary was consumed by the pending switch; like the daemon, a switch that resolves to the current pin still skips failback.
    pub(crate) fn apply_pending_route(&mut self, agent_id: &str) -> bool {
        let Some(pending) = self.pending_routes.remove(agent_id) else {
            return false;
        };
        let existing_pin = self.pins.get(agent_id).cloned();
        let cur_gen = existing_pin.as_ref().map_or(0, |p| p.generation);
        let winner = existing_pin.and_then(|p| p.r#ref);
        if cur_gen != pending.requested_generation {
            self.settle_pending_route_rejected(
                pending,
                v1::IssueCode::RevisionConflict,
                cur_gen,
                winner,
            );
            return false;
        }
        if pending.route.model_key.is_empty() {
            self.settle_pending_route_rejected(
                pending,
                v1::IssueCode::GateBlocked,
                cur_gen,
                winner,
            );
            return false;
        }
        let exec_env = self
            .agents
            .get(agent_id)
            .map(|a| a.agent.execution_environment_id.clone())
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| self.env_id.clone());
        if validate_route(&pending.route, &exec_env).is_err() {
            self.settle_pending_route_rejected(
                pending,
                v1::IssueCode::GateBlocked,
                cur_gen,
                winner,
            );
            return false;
        }
        let Ok(account) =
            self.resolve_route_account(&pending.route, pending.account_key.as_deref())
        else {
            self.settle_pending_route_rejected(
                pending,
                v1::IssueCode::GateBlocked,
                cur_gen,
                winner,
            );
            return false;
        };
        if let Some(pin) = self
            .pins
            .get(agent_id)
            .filter(|pin| keeps_pin(pin, &pending.route, &account))
            .cloned()
        {
            self.settle_pending_route_completed(pending, &pin);
            return true;
        }
        let context_policy =
            v1::ContextPolicy::try_from(pending.context_policy).unwrap_or(v1::ContextPolicy::Keep);
        let Some(pin) = self.repin_with_handoff(
            agent_id,
            pending.route.clone(),
            &account,
            v1::RouteEventKind::ManualSwitch,
            None,
            "manual_switch_next_turn",
            v1::HandoffReason::Manual,
            context_policy,
        ) else {
            self.settle_pending_route_rejected(
                pending,
                v1::IssueCode::GateBlocked,
                cur_gen,
                winner,
            );
            return false;
        };
        self.fallback.remove(agent_id);
        self.settle_pending_route_completed(pending, &pin);
        true
    }

    /// The daemon's `report_green`: an account that takes work again arms the next-turn failback of agents down the chain of every policy whose primary it serves.
    pub(crate) fn account_green(&mut self, account: &str) {
        let Some(rec) = self.accounts.get(account) else {
            return;
        };
        if status_of(&rec.account) != Some(Status::AccountStatusActive) {
            return;
        }
        let next_turn = Some(v1::FailbackPolicy::FailbackNextTurn as i32);
        for state in self.fallback.values_mut() {
            let policy = self.policies.get(&state.policy_id);
            let serves_primary = policy.and_then(|p| p.primary.as_ref()).is_some_and(|p| {
                p.pool_key == rec.pool_key && p.harness_key == rec.account.harness_key
            });
            if serves_primary
                && state.chain_index.is_some()
                && policy.is_some_and(|p| p.failback == next_turn)
            {
                state.failback_pending = true;
            }
        }
    }

    fn spawn_route(
        &self,
        parent_id: &str,
        role: &str,
        route_ref: &Option<v1::Ref>,
    ) -> Result<(v1::RouteTarget, String), Rejection> {
        let policy = self
            .policy_by_role(role)
            .and_then(|id| self.policies.get(&id).cloned());
        let primary = policy.as_ref().and_then(|p| p.primary.clone());
        match route_ref {
            Some(r) if matches!(r.kind.as_str(), "account" | "accounts") => {
                let rec = self
                    .accounts
                    .get(&r.id)
                    .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                if rec.fatal {
                    return Err(fatal_route(self, &r.id));
                }
                if let Some(kind) = self.governance.unsupported_binding(&r.id) {
                    return Err(unsupported_account(self, &rec.account, &r.id, kind));
                }
                if !self.account_eligible(&r.id) {
                    return Err(gate(self, "account_not_admitting", &r.id));
                }
                let route = primary
                    .filter(|p| p.pool_key == rec.pool_key)
                    .or_else(|| self.default_route(&rec.pool_key))
                    .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
                Ok((route, r.id.clone()))
            }
            Some(r) if matches!(r.kind.as_str(), "pool" | "pools") => {
                let account = self
                    .best_account(&r.id, &[])
                    .ok_or_else(|| gate(self, "pool_exhausted", &r.id))?;
                let route = self
                    .default_route(&r.id)
                    .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                Ok((route, account))
            }
            _ => {
                let route = primary
                    .or_else(|| self.pins.get(parent_id).and_then(|p| p.route.clone()))
                    .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
                let account = self
                    .best_account(&route.pool_key, &[])
                    .ok_or_else(|| gate(self, "pool_exhausted", &route.pool_key))?;
                Ok((route, account))
            }
        }
    }

    fn default_route(&self, pool: &str) -> Option<v1::RouteTarget> {
        let harness = self.pools.get(pool)?.harness_key.clone();
        let model = self.models.values().find(|m| m.harness_key == harness)?;
        let local = model.host_environment_id == self.env_id;
        Some(v1::RouteTarget {
            environment_id: model.host_environment_id.clone(),
            harness_key: harness,
            model_key: model.model_key.clone(),
            pool_key: pool.to_owned(),
            effort_key: None,
            execution_mode: Some(if local {
                v1::RouteExecutionMode::LocalExecution
            } else {
                v1::RouteExecutionMode::RemoteInferenceLocalExecution
            } as i32),
        })
    }
}

fn gate(world: &World, kind: &str, id: &str) -> Rejection {
    Box::new(v1::Issue {
        code: Some(v1::IssueCode::GateBlocked as i32),
        blockers: Some(world.r(kind, id, 0)),
        blocker_count: Some(1),
        ..Default::default()
    })
}

/// `code` with the owner-facing text where the daemon's `with_reason` puts it.
fn issue_with_reason(code: v1::IssueCode, reason: String) -> Rejection {
    let mut rejection = issue(code);
    rejection.provider.get_or_insert_default().reason_code = reason;
    rejection
}

/// The account's label, or its key when it has none.
fn account_label<'a>(account: &'a v1::Account, key: &'a str) -> &'a str {
    match account.label.as_str() {
        "" => key,
        label => label,
    }
}

/// The daemon's refusal of a named account whose harness cannot use its source; `kind` is what it is reached through.
fn unsupported_account(world: &World, account: &v1::Account, key: &str, kind: &str) -> Rejection {
    let label = account_label(account, key);
    let harness = match world.harnesses.get(&account.harness_key) {
        Some(harness) if !harness.label.is_empty() => &harness.label,
        _ => &account.harness_key,
    };
    let reason = format!(
        "account {label} is reached through {kind}, which {harness} agents cannot use yet. Choose another account for this agent."
    );
    issue_with_reason(v1::IssueCode::GateBlocked, reason)
}

/// The daemon's `account_wait_reason`.
fn account_wait_reason(account: &v1::Account, key: &str, model: &str, state: &str) -> String {
    let label = account_label(account, key);
    format!(
        "account {label} {state}. When it is available again, choose {model} on {label} for this agent to start it."
    )
}

/// The daemon's refusal of a named account that takes no work now.
fn refused_account(account: &v1::Account, key: &str, model: &str) -> Rejection {
    let state = "is disabled, busy or rate limited";
    let reason = account_wait_reason(account, key, model, state);
    issue_with_reason(v1::IssueCode::GateBlocked, reason)
}

/// The daemon's refusal of a named account without a source.
fn unregistered_account(account: &v1::Account, key: &str, model: &str) -> Rejection {
    let reason = account_wait_reason(account, key, model, "is not available");
    issue_with_reason(v1::IssueCode::NotFound, reason)
}

/// The only class that may surface as "not accepted".
fn fatal_route(world: &World, account: &str) -> Rejection {
    Box::new(v1::Issue {
        code: Some(v1::IssueCode::ProviderFailure as i32),
        provider: Some(v1::ProviderError {
            class: Some(v1::ErrorClass::FatalConfig as i32),
            retry_after_ms: None,
            resets_at: None,
            route_ref: Some(world.r("account", account, 0)),
            diagnostic_ref: None,
            reason_code: "invalid_credentials".to_owned(),
        }),
        ..Default::default()
    })
}

pub(crate) fn validate_route(
    route: &v1::RouteTarget,
    origin: &str,
) -> Result<v1::RouteExecutionMode, Rejection> {
    let mode = mode_of(route).ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
    if route.harness_key.is_empty() || route.pool_key.is_empty() {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    let same_host = route.environment_id.is_empty() || route.environment_id == origin;
    match (mode, same_host) {
        (v1::RouteExecutionMode::LocalExecution, true) => Ok(mode),
        (v1::RouteExecutionMode::RemoteInferenceLocalExecution, false) => Ok(mode),
        _ => Err(issue(v1::IssueCode::InvalidArgument)),
    }
}

impl Shared {
    /// Observed-only, like the daemon's `roi_summary`: the shadow keeps no review or guardrail telemetry, so those fields stay zero.
    pub(crate) fn get_mission_roi_summary(&self, req: v1::Target) -> R<v1::MissionRoiSummary> {
        let mission_id = req
            .mission_id
            .clone()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| ClientError::InvalidArgument("mission_id is required".into()))?;
        let w = self.world.lock();
        let mut summary = v1::MissionRoiSummary {
            target: Some(req),
            ..Default::default()
        };
        let in_mission = |sample: &&v1::UsageSample| {
            w.agent_mission(&sample.agent_id).as_deref() == Some(mission_id.as_str())
        };
        for sample in w.usage.values().filter(in_mission) {
            let cost = sample.cost_micros.unwrap_or(0);
            summary.observed_cost_micros = summary.observed_cost_micros.saturating_add(cost);
            if sample.is_coordinator {
                summary.coordinator_cost_micros =
                    summary.coordinator_cost_micros.saturating_add(cost);
            }
            if let (Some(actual), Some(root)) = (sample.cost_micros, sample.root_model_cost_micros)
            {
                let saved = i64::try_from(root).unwrap_or(i64::MAX)
                    - i64::try_from(actual).unwrap_or(i64::MAX);
                summary.routing_savings_micros =
                    summary.routing_savings_micros.saturating_add(saved);
                summary.paired_cost_micros = summary.paired_cost_micros.saturating_add(actual);
            }
            summary.compactions_observed += u64::from(sample.compaction_occurred);
        }
        Ok(summary)
    }

    pub(crate) fn spawn(&self, req: v1::SpawnRequest) -> R<v1::Receipt> {
        self.command("spawn", &req, req.meta.as_ref(), |w, _| {
            let parent = w
                .agents
                .get(&req.parent_id)
                .cloned()
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            if req.role_key.is_empty() {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let (route, account) = w.spawn_route(&req.parent_id, &req.role_key, &req.route_ref)?;
            validate_route(&route, &parent.agent.execution_environment_id)?;
            let has_task = req.task_ref.as_ref().is_some_and(|r| !r.id.is_empty())
                || req
                    .task_text
                    .as_deref()
                    .is_some_and(|text| !text.is_empty());
            // As in the daemon: a child without a task has nothing to run yet, so it waits with its turn settled.
            let state = match has_task {
                true => v1::AgentState::Running,
                false => v1::AgentState::Waiting,
            };
            let id = w.next_id("agent");
            let ordinal = w.seq;
            let agent = v1::Agent {
                r#ref: Some(w.r("agent", &id, 0)),
                parent_id: Some(req.parent_id.clone()),
                thread_id: format!("thread-{id}"),
                title: format!("{} {}", req.role_key, ordinal),
                role_key: req.role_key.clone(),
                state: Some(state as i32),
                overlay: None,
                pin_ref: None,
                stage_ref: req.stages_ref.clone(),
                child_count: 0,
                wave_id: req.wave_id.clone(),
                execution_environment_id: parent.agent.execution_environment_id.clone(),
            };
            w.agents.insert(
                id.clone(),
                super::world::AgentRec {
                    agent,
                    mission_id: parent.mission_id.clone(),
                    depth: parent.depth + 1,
                    ordinal,
                    current_turn: format!("turn-{id}-01"),
                    recovery_paused: false,
                    explicit_stop: false,
                    turn_generation: 1,
                    turn_settled: !has_task,
                    context_generation: 0,
                },
            );
            w.plan_w4.record_owned_files(&id, &req.owned_files);
            w.update_agent(&req.parent_id, |rec| rec.agent.child_count += 1);
            w.repin(
                &id,
                route,
                &account,
                v1::RouteEventKind::Pinned,
                None,
                "spawn",
            )
            .ok_or_else(|| gate(w, "inference_slots_full", &id))?;
            Ok(Committed::completed(
                w.agents[&id].agent.r#ref.clone().unwrap_or_default(),
            ))
        })
    }

    /// Stores a policy and its ordered chain; every route must carry an execution mode consistent with its host.
    pub(crate) fn set_fallback_policy(&self, req: v1::SetFallbackPolicyRequest) -> R<v1::Receipt> {
        self.command("set_fallback_policy", &req, req.meta.as_ref(), |w, ctx| {
            let mut policy = req
                .policy
                .clone()
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            if policy.scope.is_none() {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            if let Some(f) = policy.failback {
                v1::FailbackPolicy::try_from(f)
                    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            } else {
                policy.failback = Some(v1::FailbackPolicy::FailbackNewAgentsImmediately as i32);
            }
            if let Some(trigger) = &policy.trigger {
                akort_proto::validate_outage_failover_secs(trigger.on_provider_outage_after_secs)
                    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            }
            let origin = ctx.target.environment_id.clone();
            let primary = policy
                .primary
                .clone()
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            validate_route(&primary, &origin)?;
            let entries = match &req.entries_ref {
                Some(_) => {
                    let body = w.body_of_scoped(
                        &req.entries_ref,
                        v1::StagePurpose::FallbackChain,
                        &ctx.target,
                    )?;
                    staging::decode_rows::<v1::FallbackEntry>(&body)
                        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?
                }
                None => Vec::new(),
            };
            for entry in &entries {
                if let Some(trigger) = &entry.trigger_override {
                    akort_proto::validate_outage_failover_secs(
                        trigger.on_provider_outage_after_secs,
                    )
                    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
                }
                validate_route(
                    entry
                        .route
                        .as_ref()
                        .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?,
                    &origin,
                )?;
            }
            let id = policy
                .r#ref
                .as_ref()
                .map(|r| r.id.clone())
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| w.next_id("policy"));
            let current = w
                .policies
                .get(&id)
                .map_or(0, |p| p.r#ref.as_ref().map_or(0, |r| r.revision));
            check_revision(ctx.expected_revision, current)?;
            let chain_id = format!("chain-{id}");
            w.fallback_entries
                .retain(|(chain, _), _| *chain != chain_id);
            for (ordinal, mut entry) in entries.into_iter().enumerate() {
                let entry_id = format!("{chain_id}-{ordinal:03}");
                entry.r#ref = Some(w.r("fallback_entry", &entry_id, current + 1));
                entry.ordinal = ordinal as u64;
                w.fallback_entries
                    .insert((chain_id.clone(), ordinal as u64), entry);
            }
            let count = w
                .fallback_entries
                .keys()
                .filter(|(c, _)| *c == chain_id)
                .count() as u64;
            policy.r#ref = Some(w.r("policy", &id, current + 1));
            policy.chain = Some(v1::FallbackChain {
                r#ref: Some(w.r("fallback_chain", &chain_id, current + 1)),
                entry_count: count,
            });
            let r = policy.r#ref.clone().unwrap_or_default();
            w.policies.insert(id, policy);
            w.emit(Change::Invalidated(r.clone()));
            Ok(Committed::completed(r))
        })
    }

    /// Explicit failback for the pin generation the caller saw.
    pub(crate) fn failback(&self, req: v1::FailbackRequest) -> R<v1::Receipt> {
        self.command("failback", &req, req.meta.as_ref(), |w, ctx| {
            let agent = ctx.target.entity_id.clone().unwrap_or_default();
            let pin = w
                .pins
                .get(&agent)
                .cloned()
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            if pin.generation != req.pin_generation {
                return Err(revision_conflict(pin.generation));
            }
            if !w.fallback.contains_key(&agent) {
                return Err(gate(w, "not_fallen_back", &agent));
            }
            let pin = w
                .fail_back(&agent)
                .ok_or_else(|| gate(w, "primary_unavailable", &agent))?;
            Ok(Committed::completed(pin.r#ref.unwrap_or_default()))
        })
    }

    pub(crate) fn register_harness(&self, req: v1::RegisterHarnessRequest) -> R<v1::Receipt> {
        self.command("register_harness", &req, req.meta.as_ref(), |w, ctx| {
            let body = w.body_of_scoped(&req.config_ref, v1::StagePurpose::Config, &ctx.target)?;
            let mut harness = v1::Harness::decode(body.as_slice())
                .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            if harness.harness_key.is_empty()
                || harness.label.is_empty()
                || w.harnesses.contains_key(&harness.harness_key)
            {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            let key = harness.harness_key.clone();
            harness.r#ref = Some(w.r("harness", &key, 1));
            harness.connection = Some(v1::HarnessConnection::Available as i32);
            harness.handshake_verified = false;
            harness.permission_reviewed = false;
            for column in super::atlas::CAPABILITY_COLUMNS {
                w.capabilities.insert(
                    (key.clone(), column.to_owned()),
                    v1::Capability {
                        key: column.to_owned(),
                        support: Some(v1::CapabilitySupport::Unknown as i32),
                        reason: "handshake pending".to_owned(),
                        effective_at: ts(w.now),
                        revision: 1,
                    },
                );
            }
            w.labels
                .insert(format!("harness:{key}"), harness.label.clone());
            let r = harness.r#ref.clone().unwrap_or_default();
            w.harnesses.insert(key, harness);
            w.emit(Change::Invalidated(r.clone()));
            Ok(Committed::completed(r))
        })
    }

    /// Mirrors the daemon: `meta.target.entity_id` names the server; the shadow hosts none to add or update.
    pub(crate) fn set_mcp_server(&self, req: v1::SetMcpServerRequest) -> R<v1::Receipt> {
        use v1::McpServerAction as A;
        let action = req.action.and_then(|a| A::try_from(a).ok());
        match (req.config.is_some(), action) {
            (false, Some(A::Add | A::Update)) => {
                return Err(ClientError::InvalidArgument(
                    "config: is required for ADD and UPDATE".into(),
                ));
            }
            (true, Some(A::Enable | A::Disable | A::Remove)) => {
                return Err(ClientError::InvalidArgument(
                    "config: is only accepted with ADD and UPDATE".into(),
                ));
            }
            _ => {}
        }
        self.command("set_mcp_server", &req, req.meta.as_ref(), |w, ctx| {
            let action = action.ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            let key = super::commands::non_empty(&ctx.target.entity_id)
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?
                .to_owned();
            if action == A::Add || action == A::Update {
                return Err(issue(v1::IssueCode::Unsupported));
            }
            if action == A::Remove {
                w.mcp_servers
                    .remove(&key)
                    .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                let r = w.r("mcp_server", &key, 0);
                w.emit(Change::Deleted(r.clone()));
                return Ok(Committed::completed(r));
            }
            let server = w
                .mcp_servers
                .get_mut(&key)
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            server.state = Some(if action == A::Enable {
                v1::McpServerState::Enabled
            } else {
                v1::McpServerState::Disabled
            } as i32);
            bump(&mut server.r#ref);
            let r = server.r#ref.clone().unwrap_or_default();
            w.emit(Change::Invalidated(r.clone()));
            Ok(Committed::completed(r))
        })
    }

    /// DRAINING keeps pins; a KEEP_PINS disconnect waits in DRAINING until zero pins, FORCE_MIGRATE reconciles each pin.
    pub(crate) fn set_account_status(&self, req: v1::SetAccountStatusRequest) -> R<v1::Receipt> {
        let key = req.idempotency_key.clone();
        self.keyed("set_account_status", &req, &key, |w, _| set_status(w, &req))
    }

    pub(crate) fn set_agent_route(&self, req: v1::SetAgentRouteRequest) -> R<v1::Receipt> {
        self.command("set_agent_route", &req, req.meta.as_ref(), |w, ctx| {
            let rec = w
                .agents
                .get(&req.agent_id)
                .cloned()
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            let target_route = req
                .target_route
                .clone()
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            let exec_env = if rec.agent.execution_environment_id.is_empty() {
                w.env_id.clone()
            } else {
                rec.agent.execution_environment_id.clone()
            };
            if target_route.model_key.is_empty() {
                return Err(issue(v1::IssueCode::InvalidArgument));
            }
            validate_route(&target_route, &exec_env)?;
            let context_policy = req
                .context_policy
                .and_then(|raw| v1::ContextPolicy::try_from(raw).ok())
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            let apply_timing = req
                .apply_timing
                .and_then(|raw| v1::RouteApplyTiming::try_from(raw).ok())
                .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
            let cur_gen = w.pins.get(&req.agent_id).map_or(0, |p| p.generation);
            if req.expected_generation != cur_gen {
                return Err(revision_conflict(cur_gen));
            }
            let account_key =
                w.resolve_route_account(&target_route, req.target_account_key.as_deref())?;
            if let Some(pin) = w
                .pins
                .get(&req.agent_id)
                .filter(|pin| keeps_pin(pin, &target_route, &account_key))
                .cloned()
            {
                w.supersede_pending_route(&req.agent_id, &pin);
                return Ok(Committed::completed(pin.r#ref.unwrap_or_default()));
            }
            let mid_turn = match super::commands::state_of(&rec.agent) {
                Some(v1::AgentState::Running) => true,
                Some(v1::AgentState::NeedsYou | v1::AgentState::Waiting) => !rec.turn_settled,
                _ => false,
            };
            if apply_timing == v1::RouteApplyTiming::NextTurn && mid_turn {
                let pin_ref = w
                    .pins
                    .get(&req.agent_id)
                    .and_then(|p| p.r#ref.clone())
                    .unwrap_or_else(|| w.r("pin", &format!("pin-{}", req.agent_id), cur_gen));
                if let Some(previous) = w.pending_routes.insert(
                    req.agent_id.clone(),
                    PendingRouteSwitch {
                        command_id: ctx.request_id.clone(),
                        device_id: ctx.device_id.clone(),
                        target: ctx.target.clone(),
                        route: target_route,
                        account_key: req.target_account_key.clone().filter(|k| !k.is_empty()),
                        context_policy: context_policy as i32,
                        requested_generation: cur_gen,
                    },
                ) {
                    w.settle_pending_route_rejected(
                        previous,
                        v1::IssueCode::RevisionConflict,
                        cur_gen,
                        Some(pin_ref.clone()),
                    );
                }
                return Ok(Committed::accepted(pin_ref));
            }
            if apply_timing == v1::RouteApplyTiming::Immediate && rec.agent.overlay.is_some() {
                return Err(issue(v1::IssueCode::OwnershipUncertain));
            }
            let pin = w
                .repin_with_handoff(
                    &req.agent_id,
                    target_route,
                    &account_key,
                    v1::RouteEventKind::ManualSwitch,
                    None,
                    "manual_switch",
                    v1::HandoffReason::Manual,
                    context_policy,
                )
                .ok_or_else(|| gate(w, "inference_slots_full", &req.agent_id))?;
            if let Some(superseded) = w.pending_routes.remove(&req.agent_id) {
                w.settle_pending_route_rejected(
                    superseded,
                    v1::IssueCode::RevisionConflict,
                    pin.generation,
                    pin.r#ref.clone(),
                );
            }
            w.fallback.remove(&req.agent_id);
            Ok(Committed::completed(pin.r#ref.unwrap_or_default()))
        })
    }
}

/// The daemon's reconnect: the owner's decision ends a disconnect, but only for an account whose source is on.
/// The demo host holds no login files, so unlike the daemon it asks for no evidence of a login.
fn reconnect(w: &mut World, account_id: &str) -> Outcome {
    if !w.reconnect_source_enabled(account_id)? {
        return Err(issue_with_reason(
            v1::IssueCode::GateBlocked,
            "turn this account on first".to_owned(),
        ));
    }
    Ok(Committed::completed(w.activate_account(account_id)?))
}

fn set_status(w: &mut World, req: &v1::SetAccountStatusRequest) -> Outcome {
    let status = req
        .status
        .and_then(|s| Status::try_from(s).ok())
        .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
    let drain = req
        .drain_policy
        .and_then(|d| v1::AccountDrainPolicy::try_from(d).ok())
        .ok_or_else(|| issue(v1::IssueCode::InvalidArgument))?;
    let rec = w
        .accounts
        .get(&req.account_id)
        .cloned()
        .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
    if rec.account.harness_key != req.harness_id {
        return Err(issue(v1::IssueCode::NotFound));
    }
    let current = status_of(&rec.account);
    if current == Some(Status::AccountStatusDisconnected) {
        return match status {
            Status::AccountStatusActive => reconnect(w, &req.account_id),
            _ => Err(gate(w, "reconnect_required", &req.account_id)),
        };
    }
    match status {
        Status::AccountStatusCooldown => return Err(issue(v1::IssueCode::Unsupported)),
        Status::AccountStatusActive => {
            let resets = rec
                .account
                .resets_at
                .as_ref()
                .map(|t| t.seconds)
                .unwrap_or(0);
            if current == Some(Status::AccountStatusCooldown) && w.now.timestamp() < resets {
                return Err(gate(w, "cooldown", &req.account_id));
            }
            if matches!(
                current,
                Some(Status::AccountStatusDraining | Status::AccountStatusDisabled)
            ) && !account_health_admits(&rec.account)
            {
                return Err(gate(w, "account_unhealthy", &req.account_id));
            }
        }
        Status::AccountStatusDraining => {
            if !matches!(
                current,
                Some(
                    Status::AccountStatusActive
                        | Status::AccountStatusCooldown
                        | Status::AccountStatusDraining
                )
            ) {
                return Err(gate(w, "drain_blocked", &req.account_id));
            }
            if drain == v1::AccountDrainPolicy::AccountDrainKeepPins
                && current == Some(Status::AccountStatusDraining)
            {
                return Err(gate(w, "already_draining", &req.account_id));
            }
        }
        Status::AccountStatusDisabled | Status::AccountStatusDisconnected => {}
    }
    if status == Status::AccountStatusDraining
        && drain == v1::AccountDrainPolicy::AccountDrainForceMigratePins
    {
        let mut pinned: Vec<String> = w
            .pins
            .values()
            .filter(|p| p.account_key == req.account_id)
            .map(|p| p.agent_id.clone())
            .collect();
        pinned.sort();
        let mut uncertain = 0u64;
        let mut first_uncertain = None;
        for agent_id in &pinned {
            let safe = w
                .agents
                .get(agent_id)
                .is_some_and(|a| a.turn_settled && a.agent.overlay.is_none());
            if !safe {
                uncertain += 1;
                if first_uncertain.is_none() {
                    first_uncertain = w.agents.get(agent_id).and_then(|a| a.agent.r#ref.clone());
                }
            }
        }
        if uncertain > 0 {
            return Err(Box::new(v1::Issue {
                code: Some(v1::IssueCode::OwnershipUncertain as i32),
                blocker_count: Some(uncertain),
                winner: first_uncertain,
                ..Default::default()
            }));
        }
        let rec = w
            .accounts
            .get_mut(&req.account_id)
            .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
        rec.account.status = Some(Status::AccountStatusDraining as i32);
        rec.account.pending_status = None;
        bump(&mut rec.account.r#ref);
        let account = rec.account.clone();
        let r = account.r#ref.clone().unwrap_or_default();
        w.emit(Change::Account(account));
        for agent in pinned {
            if !w.fall_back(&agent, MoveCause::ForcedDrain) {
                w.stop_agent_now(&agent);
            }
        }
        return Ok(Committed::completed(r));
    }
    let terminal = matches!(
        status,
        Status::AccountStatusDisabled | Status::AccountStatusDisconnected
    );
    if terminal && drain == v1::AccountDrainPolicy::AccountDrainForceMigratePins {
        let mut pinned: Vec<String> = w
            .pins
            .values()
            .filter(|p| p.account_key == req.account_id)
            .map(|p| p.agent_id.clone())
            .collect();
        pinned.sort();
        let mut uncertain = 0u64;
        let mut first_uncertain = None;
        for agent_id in &pinned {
            if w.agents
                .get(agent_id)
                .is_some_and(|a| a.agent.overlay.is_some())
            {
                uncertain += 1;
                if first_uncertain.is_none() {
                    first_uncertain = w.agents.get(agent_id).and_then(|a| a.agent.r#ref.clone());
                }
            }
        }
        if uncertain > 0 {
            return Err(Box::new(v1::Issue {
                code: Some(v1::IssueCode::OwnershipUncertain as i32),
                blocker_count: Some(uncertain),
                winner: first_uncertain,
                ..Default::default()
            }));
        }
        if let Some(rec) = w.accounts.get_mut(&req.account_id) {
            rec.account.status = Some(Status::AccountStatusDraining as i32);
        }
        for agent in pinned {
            if !w.fall_back(&agent, MoveCause::ForcedDrain) {
                w.stop_agent_now(&agent);
            }
        }
    }
    let pins = w
        .pins
        .values()
        .filter(|p| p.account_key == req.account_id)
        .count();
    let rec = w
        .accounts
        .get_mut(&req.account_id)
        .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
    let pending = terminal && pins > 0;
    if pending {
        rec.account.status = Some(Status::AccountStatusDraining as i32);
        rec.account.pending_status = Some(status as i32);
    } else {
        rec.account.status = Some(status as i32);
        rec.account.pending_status = None;
        if status == Status::AccountStatusActive {
            rec.account.resets_at = None;
        }
    }
    bump(&mut rec.account.r#ref);
    let account = rec.account.clone();
    let r = account.r#ref.clone().unwrap_or_default();
    w.emit(Change::Account(account));
    Ok(if pending {
        Committed::accepted(r)
    } else {
        Committed::completed(r)
    })
}

#[cfg(test)]
mod tests {
    use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};

    use super::Status;
    use crate::atlas::{
        ACCOUNT_CLAUDE_MAX, ACCOUNT_CODEX_STUDIO, ACCOUNT_CODEX_TEAM, AGENT_COORDINATOR,
        AGENT_EVENTS, AGENT_QUALITY, ENV_LOCAL, HARNESS_CLAUDE, MISSION_LIVE, MODEL_CLAUDE_OPUS,
        POLICY_CODEX_POOL, claude_route, codex_route,
    };
    use crate::world::FallbackState;
    use crate::{AkortClient, ShadowBackend, v1};

    async fn set_max(backend: &ShadowBackend, status: Status) -> v1::Receipt {
        let request = v1::SetAccountStatusRequest {
            harness_id: HARNESS_CLAUDE.to_owned(),
            account_id: ACCOUNT_CLAUDE_MAX.to_owned(),
            status: Some(status as i32),
            drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
            idempotency_key: akort_proto::new_request_id(),
        };
        backend.set_account_status(request).await.expect("answered")
    }

    /// The issue code and owner-facing reason of a refusal.
    fn refusal(issue: &v1::Issue) -> (v1::IssueCode, &str) {
        let reason = issue.provider.as_ref().map(|p| p.reason_code.as_str());
        (issue.code(), reason.unwrap_or_default())
    }

    #[tokio::test]
    async fn activating_a_disconnected_account_reconnects_it() {
        let (backend, _controls) = ShadowBackend::atlas();
        let left = set_max(&backend, Status::AccountStatusDisconnected).await;
        assert_eq!(left.phase(), v1::ReceiptPhase::Completed);
        {
            let mut world = backend.shared.world.lock();
            let now = world.now;
            let rec = world.accounts.get_mut(ACCOUNT_CLAUDE_MAX).expect("max");
            rec.outage_since = Some(now);
            rec.account.pending_status = Some(Status::AccountStatusDisabled as i32);
        }
        for other in [
            Status::AccountStatusDraining,
            Status::AccountStatusDisabled,
            Status::AccountStatusCooldown,
        ] {
            let refused = set_max(&backend, other).await.issue.expect("refused");
            assert_eq!(refused.code(), v1::IssueCode::GateBlocked, "{other:?}");
        }
        let back = set_max(&backend, Status::AccountStatusActive).await;
        assert_eq!(back.phase(), v1::ReceiptPhase::Completed);
        let world = backend.shared.world.lock();
        let rec = &world.accounts[ACCOUNT_CLAUDE_MAX];
        assert_eq!(back.result, rec.account.r#ref);
        assert_eq!(rec.account.status(), Status::AccountStatusActive);
        assert_eq!(rec.account.health(), v1::AccountHealth::Unknown);
        assert_eq!(
            (rec.account.pending_status, rec.account.measured_at),
            (None, None)
        );
        assert_eq!(rec.outage_since, None);
    }

    #[tokio::test]
    async fn a_reconnect_needs_a_source_of_the_same_harness_that_is_on() {
        let (backend, controls) = ShadowBackend::atlas();
        backend
            .shared
            .world
            .lock()
            .accounts
            .get_mut(ACCOUNT_CLAUDE_MAX)
            .expect("max")
            .account
            .status = Some(Status::AccountStatusDisconnected as i32);
        let edit = |change: fn(&mut v1::AccountSource)| {
            let mut world = backend.shared.world.lock();
            world.edit_source(ACCOUNT_CLAUDE_MAX, change);
        };
        edit(|source| source.enabled = false);
        let off = set_max(&backend, Status::AccountStatusActive).await;
        let off = off.issue.expect("refused");
        let expected = (v1::IssueCode::GateBlocked, "turn this account on first");
        assert_eq!(refusal(&off), expected);
        edit(|source| source.harness_key = "codex".to_owned());
        let foreign = set_max(&backend, Status::AccountStatusActive).await;
        let foreign = foreign.issue.expect("refused");
        assert_eq!(foreign.code(), v1::IssueCode::InvalidArgument);
        assert!(controls.drop_account_source(ACCOUNT_CLAUDE_MAX));
        let gone = set_max(&backend, Status::AccountStatusActive).await;
        assert_eq!(gone.issue.expect("refused").code(), v1::IssueCode::NotFound);
        let world = backend.shared.world.lock();
        let account = &world.accounts[ACCOUNT_CLAUDE_MAX].account;
        assert_eq!(account.status(), Status::AccountStatusDisconnected);
    }

    #[test]
    fn a_source_the_cli_cannot_use_is_skipped_and_refused_by_name() {
        let (backend, controls) = ShadowBackend::atlas();
        let source = |id: &str, harness: &str, kind: v1::AccountSourceKind| v1::AccountSource {
            r#ref: Some(v1::Ref {
                id: id.to_owned(),
                ..Default::default()
            }),
            kind: Some(kind as i32),
            harness_key: harness.to_owned(),
            label: "Office".to_owned(),
            enabled: true,
            base_url: Some("https://proxy.example".to_owned()),
            secret_ref: Some("keychain:office".to_owned()),
            upstream_identity: id.to_owned(),
            ..Default::default()
        };
        use v1::AccountSourceKind::{Cliproxy, Custom};
        for (id, route, kind, named) in [
            ("custom", codex_route(), Custom, "a custom endpoint"),
            ("proxied", codex_route(), Cliproxy, "CLIProxy"),
            ("usable", claude_route(), Cliproxy, ""),
        ] {
            assert!(controls.put_account_source(source(id, &route.harness_key, kind)));
            let world = backend.shared.world.lock();
            let picked = world.resolve_route_account(&route, None).expect("one");
            assert_eq!(picked == id, id == "usable", "{picked}");
            let answer = world.resolve_route_account(&route, Some(id));
            let text = format!(
                "account Office is reached through {named}, which Codex agents cannot use yet. Choose another account for this agent."
            );
            let refused = Err((v1::IssueCode::GateBlocked, text.as_str()));
            let expected = if id == "usable" { Ok(id) } else { refused };
            assert_eq!(answer.as_deref().map_err(|issue| refusal(issue)), expected);
        }
    }

    #[test]
    fn a_refused_named_account_says_why() {
        let (backend, controls) = ShadowBackend::atlas();
        let mut world = backend.shared.world.lock();
        let rec = world.accounts.get_mut(ACCOUNT_CLAUDE_MAX).expect("max");
        rec.account.status = Some(Status::AccountStatusDisabled as i32);
        let refused = world
            .resolve_route_account(&claude_route(), Some(ACCOUNT_CLAUDE_MAX))
            .expect_err("refused");
        let text = format!(
            "account Max is disabled, busy or rate limited. When it is available again, choose {MODEL_CLAUDE_OPUS} on Max for this agent to start it."
        );
        assert_eq!(
            refusal(&refused),
            (v1::IssueCode::GateBlocked, text.as_str())
        );
        drop(world);
        assert!(controls.drop_account_source(ACCOUNT_CLAUDE_MAX));
        let world = backend.shared.world.lock();
        let refused = world
            .resolve_route_account(&claude_route(), Some(ACCOUNT_CLAUDE_MAX))
            .expect_err("refused");
        let text = text.replace("is disabled, busy or rate limited", "is not available");
        assert_eq!(refusal(&refused), (v1::IssueCode::NotFound, text.as_str()));
    }

    #[test]
    fn any_usable_account_of_the_primarys_pool_arms_the_failback_of_a_chain_fallback() {
        let (backend, _controls) = ShadowBackend::atlas();
        let mut world = backend.shared.world.lock();
        let policy = world.policies.get_mut(POLICY_CODEX_POOL).expect("policy");
        policy.failback = Some(v1::FailbackPolicy::FailbackNextTurn as i32);
        for (green, chain_index, armed) in [
            (ACCOUNT_CODEX_TEAM, Some(1), true),
            (ACCOUNT_CODEX_TEAM, None, false),
            (ACCOUNT_CODEX_STUDIO, Some(1), false),
            (ACCOUNT_CLAUDE_MAX, Some(1), false),
        ] {
            let state = FallbackState {
                policy_id: POLICY_CODEX_POOL.to_owned(),
                primary_route: codex_route(),
                chain_index,
                failback_pending: false,
            };
            world.fallback.insert(AGENT_EVENTS.to_owned(), state);
            world.account_green(green);
            let pending = world.fallback[AGENT_EVENTS].failback_pending;
            assert_eq!(pending, armed, "{green} {chain_index:?}");
        }
    }

    fn call(
        event: &str,
        agent: &str,
        is_coordinator: bool,
        cost: Option<u64>,
        root: Option<u64>,
        compaction: bool,
    ) -> v1::UsageSample {
        v1::UsageSample {
            event_id: event.to_owned(),
            agent_id: agent.to_owned(),
            cost_micros: cost,
            root_model_cost_micros: root,
            is_coordinator,
            compaction_occurred: compaction,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn shadow_roi_summary_equals_the_daemon_over_coordinator_savings_and_compaction_rows() {
        let samples = [
            call("evt-coord", AGENT_COORDINATOR, true, Some(300), None, false),
            call(
                "evt-worker",
                AGENT_QUALITY,
                false,
                Some(100),
                Some(400),
                true,
            ),
            call("evt-unpriced", AGENT_EVENTS, false, None, Some(50), false),
        ];
        let (backend, _) = ShadowBackend::atlas();
        {
            let mut world = backend.shared.world.lock();
            world.usage = samples
                .iter()
                .map(|s| (s.event_id.clone(), s.clone()))
                .collect();
        }
        let target = v1::Target {
            environment_id: ENV_LOCAL.to_owned(),
            mission_id: Some(MISSION_LIVE.to_owned()),
            ..Default::default()
        };
        let shadow = backend
            .get_mission_roi_summary(target.clone())
            .await
            .expect("shadow roi");

        let dir = std::env::temp_dir().join(format!("akort-roi-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
        let mut sql = String::new();
        for (ordinal, s) in samples.iter().enumerate() {
            let opt = |v: Option<u64>| v.map_or("NULL".to_owned(), |v| v.to_string());
            sql.push_str(&format!(
                "INSERT INTO usage_calls (event_id, mission_id, agent_id, role_key, is_coordinator, account_key, harness_key, model_key, call_ordinal, uncached_in_tokens, cached_read_tokens, output_tokens, context_window_tokens, compaction_occurred, cost_micros, root_model_cost_micros, occurred_at) VALUES ('{}', '{MISSION_LIVE}', '{}', '', {}, 'a', 'h', 'm', {ordinal}, 0, 0, 0, 0, {}, {}, {}, '2026-01-01T00:00:00Z');",
                s.event_id,
                s.agent_id,
                u8::from(s.is_coordinator),
                u8::from(s.compaction_occurred),
                opt(s.cost_micros),
                opt(s.root_model_cost_micros),
            ));
        }
        let daemon_summary = daemon
            .host(move |tx| {
                tx.sql.execute_batch(&sql).expect("seed usage_calls");
                Ok(akort_daemon_kernel::telemetry::roi_summary(tx.sql, &target))
            })
            .await
            .expect("host")
            .expect("decide")
            .expect("daemon roi");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(shadow, daemon_summary);
        assert_eq!(
            (
                shadow.observed_cost_micros,
                shadow.coordinator_cost_micros,
                shadow.routing_savings_micros,
                shadow.paired_cost_micros,
                shadow.compactions_observed,
            ),
            (400, 300, 300, 100, 1)
        );
    }
}
