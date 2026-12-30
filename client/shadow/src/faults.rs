use chrono::Duration;

use super::Shared;
use super::atlas::{BEACON_FAILING_CHECK, PR_92, REQUEST_BEACON_CI};
use super::routing::{MoveCause, outage_threshold_secs};
use super::world::{World, bump, ts};
use crate::v1::AccountLifecycleStatus as Status;
use crate::v1::event::Change;
use crate::{ClientError, v1};

/// Explicit, reversible fixture inputs; each produces the same typed transitions the daemon would.
#[derive(Debug, Clone, PartialEq)]
pub enum ScenarioInput {
    /// Provider link drops for these agents: Reconnecting overlay, same pin and session.
    LinkDown {
        agent_ids: Vec<String>,
    },
    /// Connectivity returns: overlays clear at once, queued child completions deliver once, listed leads stay recovery-paused.
    LinkUp {
        recovery_paused: Vec<String>,
    },
    /// Advances the virtual clock, running jittered zero-token probes and outage thresholds.
    AdvanceClock {
        seconds: i64,
    },
    MicroRateLimit {
        account_key: String,
        retry_after_ms: u64,
    },
    MacroQuotaExhausted {
        account_key: String,
    },
    QuotaReset {
        account_key: String,
    },
    ProviderOutage {
        account_key: String,
    },
    ProviderRecovered {
        account_key: String,
    },
    SessionLost {
        agent_id: String,
    },
    FatalConfig {
        agent_id: String,
    },
    CompleteChild {
        agent_id: String,
    },
    TurnBoundary {
        agent_id: String,
    },
    ToolProposal {
        agent_id: String,
        call_id: String,
    },
    BeaconCiFailed,
    SeedActionPrompt(Box<v1::OwnerRequest>),
    CiCheck {
        pr_id: String,
        check_name: String,
        status: v1::CheckStatus,
    },
    PushHead {
        pr_id: String,
        head_sha: String,
    },
    HostUnreachable {
        environment_id: String,
    },
    HostReachable {
        environment_id: String,
    },
    /// Inserts one plan node scoped to `mission_id` for multi-mission plan scenarios.
    AddPlanNode {
        mission_id: String,
        node: Box<v1::PlanNode>,
    },
    /// The next command commits but its reply is lost.
    LoseNextReply,
    /// Every client stream ends with a transport error.
    DisconnectClients,
    SeedModelApprovalPending {
        request_id: String,
        agent_id: String,
        mission_id: String,
        role_key: String,
        model_key: String,
        account_id: String,
        account_generation: u64,
        policy_revision: u64,
    },
    ApproveModelWithScope {
        request_id: String,
        scope: String,
    },
    CheckModelDispatch {
        mission_id: String,
        role_key: String,
        model_key: String,
        account_id: String,
    },
    SetAccountGeneration {
        account_id: String,
        generation: u64,
    },
    SeedDesignFile {
        path: String,
        content_digest: String,
        valid_json: bool,
    },
    SeedImportSource {
        kind: String,
        path: String,
        fingerprint: String,
        title: String,
        item_ids: Vec<String>,
    },
    SetProjectRoot {
        project_id: String,
        root_path: String,
    },
}

fn overlay_legal(rec: &super::world::AgentRec) -> bool {
    matches!(
        rec.agent
            .state
            .and_then(|s| v1::AgentState::try_from(s).ok()),
        Some(v1::AgentState::Running | v1::AgentState::Waiting | v1::AgentState::Queued)
    )
}

fn overlay_class(rec: &super::world::AgentRec) -> Option<v1::ErrorClass> {
    rec.agent
        .overlay
        .as_ref()
        .and_then(|o| o.error.as_ref())
        .and_then(|e| e.class)
        .and_then(|c| v1::ErrorClass::try_from(c).ok())
}

impl World {
    fn pinned_to(&self, account: &str) -> Vec<String> {
        let mut agents: Vec<String> = self
            .pins
            .values()
            .filter(|p| p.account_key == account)
            .map(|p| p.agent_id.clone())
            .collect();
        agents.sort();
        agents
    }

    fn set_overlay(
        &mut self,
        agent_id: &str,
        class: v1::ErrorClass,
        retry_after_ms: Option<u64>,
        reason: &str,
    ) {
        let now = self.now;
        let route = self.pins.get(agent_id).and_then(|p| p.r#ref.clone());
        let Some(rec) = self.agents.get(agent_id) else {
            return;
        };
        if !overlay_legal(rec) {
            return;
        }
        let attempt = rec.agent.overlay.as_ref().map_or(1, |o| o.attempt);
        let since = rec
            .agent
            .overlay
            .as_ref()
            .and_then(|o| o.since)
            .or_else(|| ts(now));
        let overlay = v1::ReconnectingOverlay {
            error: Some(v1::ProviderError {
                class: Some(class as i32),
                retry_after_ms,
                resets_at: None,
                route_ref: route,
                diagnostic_ref: None,
                reason_code: reason.to_owned(),
            }),
            attempt,
            since,
            next_probe_at: ts(now + Duration::seconds(probe_delay(agent_id, attempt))),
            last_ok: ts(now),
            recovery_id: String::new(),
        };
        self.update_agent(agent_id, |rec| rec.agent.overlay = Some(overlay));
    }

    fn clear_overlay(&mut self, agent_id: &str, when: impl Fn(v1::ErrorClass) -> bool) {
        let clear = self
            .agents
            .get(agent_id)
            .and_then(overlay_class)
            .is_some_and(when);
        if clear {
            self.update_agent(agent_id, |rec| rec.agent.overlay = None);
        }
    }

    fn set_account(&mut self, key: &str, f: impl FnOnce(&mut super::world::AccountRec)) {
        if let Some(rec) = self.accounts.get_mut(key) {
            f(rec);
            bump(&mut rec.account.r#ref);
            let account = rec.account.clone();
            self.emit(Change::Account(account));
        }
    }

    /// Delivers one child completion to its wave exactly once and wakes the parent once when the barrier fills.
    fn deliver_completion(&mut self, agent_id: &str) {
        if !self.delivered_children.insert(agent_id.to_owned()) {
            return;
        }
        let members: Vec<String> = self
            .wave_members
            .iter()
            .filter(|(_, m)| m.agent_id == agent_id && !m.finished)
            .map(|(id, _)| id.clone())
            .collect();
        for member_id in members {
            let Some(member) = self.wave_members.get_mut(&member_id) else {
                continue;
            };
            member.finished = true;
            member.state = Some(v1::AgentState::Done as i32);
            bump(&mut member.r#ref);
            let wave_id = member.wave_id.clone();
            let Some(wave) = self.waves.get_mut(&wave_id) else {
                continue;
            };
            wave.finished_count += 1;
            let wake = wave.finished_count >= wave.required_count && wave.wake_receipt.is_none();
            if wake {
                wave.wake_receipt = Some(v1::Receipt {
                    client_request_id: format!("wake-{wave_id}"),
                    phase: Some(v1::ReceiptPhase::Completed as i32),
                    revision: 1,
                    ..Default::default()
                });
            }
            bump(&mut wave.r#ref);
            let wave = wave.clone();
            let parent = wave.parent_id.clone();
            self.emit(Change::Wave(wave));
            if wake {
                self.wake_count += 1;
                self.update_agent(&parent, |rec| {
                    if rec.agent.state == Some(v1::AgentState::Waiting as i32) {
                        rec.agent.state = Some(v1::AgentState::Running as i32);
                    }
                });
            }
        }
    }

    fn require_agent(&self, agent_id: &str) -> Result<(), ClientError> {
        if self.agents.contains_key(agent_id) {
            Ok(())
        } else {
            Err(ClientError::NotFound(format!("agent {agent_id}")))
        }
    }

    fn require_account(&self, key: &str) -> Result<(), ClientError> {
        if self.accounts.contains_key(key) {
            Ok(())
        } else {
            Err(ClientError::NotFound(format!("account {key}")))
        }
    }

    fn advance(&mut self, seconds: i64) {
        self.now += Duration::seconds(seconds);
        let now = self.now;
        let overlays: Vec<(String, v1::ErrorClass)> = self
            .agents
            .iter()
            .filter_map(|(id, rec)| overlay_class(rec).map(|c| (id.clone(), c)))
            .collect();
        for (id, class) in overlays {
            match class {
                v1::ErrorClass::SessionLost => self.clear_overlay(&id, |_| true),
                v1::ErrorClass::MicroRateLimit => {
                    let expired = self.agents[&id]
                        .agent
                        .overlay
                        .as_ref()
                        .and_then(|o| Some((o.since?, o.error.as_ref()?.retry_after_ms?)))
                        .is_some_and(|(since, ms)| {
                            now.timestamp_millis() >= since.seconds * 1000 + ms as i64
                        });
                    if expired {
                        self.clear_overlay(&id, |_| true);
                    }
                }
                _ => {
                    self.update_agent(&id, |rec| {
                        if let Some(o) = rec.agent.overlay.as_mut() {
                            o.attempt += 1;
                            o.next_probe_at =
                                ts(now + Duration::seconds(probe_delay(&id, o.attempt)));
                        }
                    });
                }
            }
        }
        let outages: Vec<(String, chrono::DateTime<chrono::Utc>)> = self
            .accounts
            .iter()
            .filter_map(|(k, a)| a.outage_since.map(|s| (k.clone(), s)))
            .collect();
        for (account, since) in outages {
            for agent in self.pinned_to(&account) {
                let threshold = self.policy_for(&agent).and_then(|p| {
                    let index = self.fallback.get(&agent).and_then(|s| s.chain_index);
                    outage_threshold_secs(&p, &self.effective_trigger(&p, index))
                });
                if let Some(secs) = threshold {
                    let threshold_secs = i64::try_from(secs).unwrap_or(i64::MAX);
                    if (now - since).num_seconds() >= threshold_secs {
                        self.fall_back(&agent, MoveCause::SustainedOutage);
                    }
                }
            }
        }
        let cooled: Vec<String> = self
            .accounts
            .iter()
            .filter(|(_, a)| a.account.status() == Status::AccountStatusCooldown)
            .filter(|(_, a)| {
                a.account
                    .resets_at
                    .as_ref()
                    .is_some_and(|r| r.seconds <= now.timestamp())
            })
            .map(|(k, _)| k.clone())
            .collect();
        for account in cooled {
            self.reset_quota(&account);
        }
    }

    /// As in the daemon's `report_green`, only a cooldown ends; an account that is off, draining or disconnected stays so.
    fn reset_quota(&mut self, account: &str) {
        self.set_account(account, |rec| {
            if rec.account.status() == Status::AccountStatusCooldown {
                rec.account.status = Some(Status::AccountStatusActive as i32);
                rec.account.resets_at = None;
            }
        });
        for quota in self
            .quotas
            .values_mut()
            .filter(|q| q.account_key == account)
        {
            quota.used_fraction = 0.0;
        }
        self.account_green(account);
    }
}

/// Deterministic jittered capped backoff for zero-token probes.
fn probe_delay(agent_id: &str, attempt: u32) -> i64 {
    let base = 2i64.saturating_pow(attempt.min(6)).min(60);
    let jitter = agent_id
        .bytes()
        .fold(0i64, |acc, b| (acc + i64::from(b)) % 7);
    base + jitter
}

impl Shared {
    pub(crate) fn inject(&self, input: ScenarioInput) -> Result<(), ClientError> {
        let mut w = self.world.lock();
        let w = &mut *w;
        match input {
            ScenarioInput::LinkDown { agent_ids } => {
                for id in &agent_ids {
                    w.require_agent(id)?;
                }
                for id in agent_ids {
                    w.link_down.insert(id.clone());
                    w.set_overlay(&id, v1::ErrorClass::TransientNetwork, None, "link_down");
                }
            }
            ScenarioInput::LinkUp { recovery_paused } => {
                for id in &recovery_paused {
                    w.require_agent(id)?;
                }
                let down: Vec<String> = std::mem::take(&mut w.link_down).into_iter().collect();
                for id in down {
                    w.clear_overlay(&id, |c| c == v1::ErrorClass::TransientNetwork);
                }
                let pending: Vec<String> = std::mem::take(&mut w.pending_completions)
                    .into_iter()
                    .collect();
                for id in pending {
                    w.deliver_completion(&id);
                }
                w.open_recovery(&recovery_paused);
            }
            ScenarioInput::AdvanceClock { seconds } => w.advance(seconds),
            ScenarioInput::MicroRateLimit {
                account_key,
                retry_after_ms,
            } => {
                w.require_account(&account_key)?;
                w.set_account(&account_key, |rec| {
                    rec.account.health = Some(v1::AccountHealth::Degraded as i32)
                });
                for agent in w.pinned_to(&account_key) {
                    w.set_overlay(
                        &agent,
                        v1::ErrorClass::MicroRateLimit,
                        Some(retry_after_ms),
                        "burst_429",
                    );
                }
            }
            ScenarioInput::MacroQuotaExhausted { account_key } => {
                w.require_account(&account_key)?;
                let resets = w
                    .quotas
                    .values()
                    .filter(|q| q.account_key == account_key)
                    .find_map(|q| q.resets_at)
                    .or_else(|| ts(w.now + Duration::hours(5)));
                w.set_account(&account_key, |rec| {
                    // As in the daemon's `cool_account`, only an active account cools down.
                    if rec.account.status() == Status::AccountStatusActive {
                        rec.account.status = Some(Status::AccountStatusCooldown as i32);
                    }
                    rec.account.resets_at = resets;
                });
                for quota in w
                    .quotas
                    .values_mut()
                    .filter(|q| q.account_key == account_key)
                {
                    quota.used_fraction = 1.0;
                }
                for agent in w.pinned_to(&account_key) {
                    if !w.fall_back(&agent, MoveCause::MacroQuota) {
                        w.set_overlay(
                            &agent,
                            v1::ErrorClass::MacroQuotaExhausted,
                            None,
                            "five_hour_cap",
                        );
                    }
                }
            }
            ScenarioInput::QuotaReset { account_key } => {
                w.require_account(&account_key)?;
                w.reset_quota(&account_key);
            }
            ScenarioInput::ProviderOutage { account_key } => {
                w.require_account(&account_key)?;
                let now = w.now;
                w.set_account(&account_key, |rec| {
                    rec.outage_since.get_or_insert(now);
                    rec.account.health = Some(v1::AccountHealth::Unhealthy as i32);
                });
                for agent in w.pinned_to(&account_key) {
                    w.set_overlay(&agent, v1::ErrorClass::ProviderOutage, None, "provider_5xx");
                }
            }
            ScenarioInput::ProviderRecovered { account_key } => {
                w.require_account(&account_key)?;
                w.set_account(&account_key, |rec| {
                    rec.outage_since = None;
                    rec.fatal = false;
                    rec.account.health = Some(v1::AccountHealth::Healthy as i32);
                });
                for agent in w.pinned_to(&account_key) {
                    w.clear_overlay(&agent, |c| {
                        matches!(
                            c,
                            v1::ErrorClass::ProviderOutage | v1::ErrorClass::MicroRateLimit
                        )
                    });
                }
                w.account_green(&account_key);
            }
            ScenarioInput::SessionLost { agent_id } => {
                w.require_agent(&agent_id)?;
                w.set_overlay(&agent_id, v1::ErrorClass::SessionLost, None, "session_lost");
            }
            ScenarioInput::FatalConfig { agent_id } => {
                w.require_agent(&agent_id)?;
                if !w.fall_back(&agent_id, MoveCause::ModelError) {
                    w.update_agent(&agent_id, |rec| {
                        rec.agent.state = Some(v1::AgentState::Failed as i32);
                        rec.agent.overlay = None;
                    });
                }
            }
            ScenarioInput::CompleteChild { agent_id } => {
                w.require_agent(&agent_id)?;
                if w.delivered_children.contains(&agent_id)
                    || w.pending_completions.contains(&agent_id)
                {
                    return Ok(());
                }
                w.update_agent(&agent_id, |rec| {
                    rec.agent.state = Some(v1::AgentState::Done as i32);
                    rec.agent.overlay = None;
                });
                w.release_pin(&agent_id, v1::RouteEventKind::Released, "completed");
                let parent = w.agents[&agent_id]
                    .agent
                    .parent_id
                    .clone()
                    .unwrap_or_default();
                if w.link_down.contains(&parent) {
                    w.pending_completions.insert(agent_id);
                } else {
                    w.deliver_completion(&agent_id);
                }
            }
            ScenarioInput::TurnBoundary { agent_id } => {
                w.require_agent(&agent_id)?;
                let turn = w.next_id("turn");
                w.update_agent(&agent_id, |rec| {
                    rec.current_turn = turn;
                    rec.turn_settled = true;
                });
                if !w.apply_pending_route(&agent_id)
                    && w.fallback
                        .get(&agent_id)
                        .is_some_and(|s| s.failback_pending)
                {
                    w.fail_back(&agent_id);
                }
                super::chat_ux::promote_next_queued_send(w, &agent_id, true);
            }
            ScenarioInput::ToolProposal { agent_id, call_id } => {
                w.require_agent(&agent_id)?;
                let origin = w.agents[&agent_id].agent.execution_environment_id.clone();
                w.tool_executions.entry(call_id).or_insert(origin);
            }
            ScenarioInput::BeaconCiFailed => {
                if w.requests.contains_key(REQUEST_BEACON_CI) {
                    return Ok(());
                }
                let head = w
                    .prs
                    .get(PR_92)
                    .map(|p| p.head_sha.clone())
                    .unwrap_or_default();
                w.add_check(
                    PR_92,
                    BEACON_FAILING_CHECK,
                    &head,
                    v1::CheckStatus::Failure,
                    "src/export.rs:216",
                );
                let source_agent = w.agents.get("agent-ue-root");
                let source_mission_id = source_agent.map(|a| a.mission_id.clone());
                let source_mission_title = source_mission_id
                    .as_deref()
                    .and_then(|mid| w.missions.get(mid))
                    .map(|m| m.mission.title.clone());
                let source_agent_title = source_agent.map(|a| a.agent.title.clone());
                let source_agent_role = source_agent.map(|a| a.agent.role_key.clone());
                let request = v1::OwnerRequest {
                    r#ref: Some(w.r("owner_request", REQUEST_BEACON_CI, 1)),
                    source_id: "agent-ue-root".to_owned(),
                    origin: Some(v1::RequestOrigin::FailedCi as i32),
                    route_ref: Some(w.r("pull_request", PR_92, 1)),
                    blocking: false,
                    created_at: ts(w.now),
                    body: Some(v1::owner_request::Body::FailedCi(v1::FailedCiBody {
                        pr_id: PR_92.to_owned(),
                        check_name: BEACON_FAILING_CHECK.to_owned(),
                        head_sha: head,
                        log_ref: Some(w.r(super::world::LOG_KIND, "src/export.rs:216", 1)),
                        location: Some("src/export.rs:216".to_owned()),
                        excerpt: Some(
                            "assertion `left == right` failed: local day boundary crossed UTC midnight\n  left: \"2026-12-04\"\n right: \"2026-12-05\""
                                .to_owned(),
                        ),
                    })),
                    resolution: None,
                    source_mission_id,
                    source_mission_title,
                    source_agent_title,
                    source_agent_role,
                };
                w.labels.insert(
                    REQUEST_BEACON_CI.to_owned(),
                    format!("#92 CI failed · {BEACON_FAILING_CHECK}"),
                );
                w.requests
                    .insert(REQUEST_BEACON_CI.to_owned(), request.clone());
                w.emit(Change::OwnerRequest(request));
                w.refresh_mission(super::atlas::MISSION_USAGE);
            }
            ScenarioInput::SeedActionPrompt(request) => {
                let mut request = *request;
                let Some(v1::owner_request::Body::ActionPrompt(prompt)) = request.body.as_ref()
                else {
                    return Err(ClientError::InvalidArgument(
                        "owner_request.body must be action_prompt".into(),
                    ));
                };
                akort_proto::validate_action_prompt_body(prompt)?;
                let request_id = request
                    .r#ref
                    .as_ref()
                    .map(|r| r.id.clone())
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| {
                        ClientError::InvalidArgument("owner_request.ref.id is required".into())
                    })?;
                if w.requests.contains_key(&request_id) {
                    return Err(ClientError::Conflict(format!(
                        "request {request_id} exists"
                    )));
                }
                let revision = request.r#ref.as_ref().map_or(1, |r| r.revision.max(1));
                request.r#ref = Some(w.r("owner_request", &request_id, revision));
                if request.origin.is_none() {
                    request.origin = Some(v1::RequestOrigin::OwnerEscalation as i32);
                }
                if request.route_ref.is_none() {
                    request.route_ref = Some(w.r("environments", &w.env_id, 1));
                }
                if request.created_at.is_none() {
                    request.created_at = ts(w.now);
                }
                akort_proto::validate_action_prompt_owner_request_budget(&request)?;
                let source_id = request.source_id.clone();
                let source_mission = request
                    .source_mission_id
                    .clone()
                    .or_else(|| w.agent_mission(&source_id));
                w.requests.insert(request_id, request.clone());
                w.emit(Change::OwnerRequest(request.clone()));
                let can_park = request.blocking
                    && request.resolution.is_none()
                    && w.agents.get(&source_id).is_some_and(|rec| {
                        !matches!(
                            rec.agent
                                .state
                                .and_then(|s| v1::AgentState::try_from(s).ok()),
                            Some(
                                v1::AgentState::Done
                                    | v1::AgentState::Failed
                                    | v1::AgentState::Stopped
                            )
                        )
                    });
                if can_park {
                    w.update_agent(&source_id, |rec| {
                        rec.agent.state = Some(v1::AgentState::NeedsYou as i32)
                    });
                } else if let Some(mission_id) = source_mission {
                    w.refresh_mission(&mission_id);
                }
            }
            ScenarioInput::CiCheck {
                pr_id,
                check_name,
                status,
            } => {
                let head = w
                    .prs
                    .get(&pr_id)
                    .map(|p| p.head_sha.clone())
                    .ok_or_else(|| ClientError::NotFound(format!("pr {pr_id}")))?;
                w.add_check(&pr_id, &check_name, &head, status, "");
                let r = w.r("pull_request", &pr_id, 0);
                w.emit(Change::Invalidated(r));
            }
            ScenarioInput::PushHead { pr_id, head_sha } => {
                let pr = w
                    .prs
                    .get_mut(&pr_id)
                    .ok_or_else(|| ClientError::NotFound(format!("pr {pr_id}")))?;
                pr.head_sha = head_sha;
                bump(&mut pr.r#ref);
                let r = pr.r#ref.clone().unwrap_or_default();
                w.emit(Change::Invalidated(r));
            }
            ScenarioInput::HostUnreachable { environment_id } => {
                let now = w.now;
                let env = w.environments.get_mut(&environment_id).ok_or_else(|| {
                    ClientError::NotFound(format!("environment {environment_id}"))
                })?;
                env.stale_since = ts(now);
                bump(&mut env.r#ref);
                let env = env.clone();
                w.host_unreachable.insert(environment_id);
                w.emit(Change::Environment(env));
            }
            ScenarioInput::HostReachable { environment_id } => {
                let now = w.now;
                let env = w.environments.get_mut(&environment_id).ok_or_else(|| {
                    ClientError::NotFound(format!("environment {environment_id}"))
                })?;
                env.stale_since = None;
                env.last_contact = ts(now);
                bump(&mut env.r#ref);
                let env = env.clone();
                w.host_unreachable.remove(&environment_id);
                w.emit(Change::Environment(env));
                let pending: Vec<String> = w
                    .missions
                    .iter()
                    .filter(|(id, m)| {
                        if m.mission.pause_phase != Some(v1::PausePhase::PausePending as i32) {
                            return false;
                        }
                        let mut any_unresolved = false;
                        for agent in w.agents.values().filter(|a| {
                            a.mission_id == **id
                                && !matches!(
                                    a.agent.state.and_then(|s| v1::AgentState::try_from(s).ok()),
                                    Some(
                                        v1::AgentState::Done
                                            | v1::AgentState::Failed
                                            | v1::AgentState::Stopped
                                    )
                                )
                        }) {
                            let host = &agent.agent.execution_environment_id;
                            let host_stale = host != &w.env_id
                                && w.environments
                                    .get(host)
                                    .is_some_and(|e| e.stale_since.is_some());
                            if w.host_unreachable.contains(host) || host_stale {
                                any_unresolved = true;
                                break;
                            }
                        }
                        !any_unresolved
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in pending {
                    if let Some(rec) = w.missions.get_mut(&id) {
                        rec.mission.pause_phase = Some(v1::PausePhase::Paused as i32);
                        let rev = bump(&mut rec.mission.r#ref);
                        rec.checkpoint = Some(super::world::MissionCheckpoint {
                            checkpoint_id: format!("ckpt-{id}-{rev}"),
                            mission_revision: rev,
                            owner_epoch: rec.owner_epoch,
                        });
                        let mission = rec.mission.clone();
                        w.emit(Change::Mission(mission));
                    }
                }
            }
            ScenarioInput::AddPlanNode { mission_id, node } => {
                let mut node = *node;
                if !w.missions.contains_key(&mission_id) {
                    return Err(ClientError::NotFound(format!("mission {mission_id}")));
                }
                if node.id.is_empty() {
                    return Err(ClientError::InvalidArgument("node.id is required".into()));
                }
                if node.revision == 0 {
                    node.revision = 1;
                }
                let ordinal = w.nodes.values().map(|rec| rec.ordinal).max().unwrap_or(0) + 1;
                let title = node.title.clone().unwrap_or_else(|| node.id.clone());
                let id = node.id.clone();
                w.labels.insert(id.clone(), title.clone());
                w.nodes.insert(
                    id,
                    super::world::NodeRec {
                        node: node.clone(),
                        mission_id,
                        repo_id: "atlas-app".to_owned(),
                        ordinal,
                        title,
                        done: false,
                        launched: false,
                        lease_holder: false,
                        unsettled_effect: false,
                    },
                );
                w.emit(Change::PlanNode(node));
            }
            ScenarioInput::LoseNextReply => w.lose_next_reply = true,
            ScenarioInput::DisconnectClients => w.disconnect_clients(),
            ScenarioInput::SeedModelApprovalPending {
                request_id,
                agent_id,
                mission_id,
                role_key,
                model_key,
                account_id,
                account_generation,
                policy_revision,
            } => super::wave4_governance::inject_seed_model_approval_pending(
                w,
                request_id,
                agent_id,
                mission_id,
                role_key,
                model_key,
                account_id,
                account_generation,
                policy_revision,
            )?,
            ScenarioInput::ApproveModelWithScope { request_id, scope } => {
                super::wave4_governance::inject_approve_model_with_scope(w, request_id, scope)?
            }
            ScenarioInput::CheckModelDispatch {
                mission_id,
                role_key,
                model_key,
                account_id,
            } => super::wave4_governance::inject_check_model_dispatch(
                w, mission_id, role_key, model_key, account_id,
            )?,
            ScenarioInput::SetAccountGeneration {
                account_id,
                generation,
            } => super::wave4_governance::inject_set_account_generation(w, account_id, generation)?,
            ScenarioInput::SeedDesignFile {
                path,
                content_digest,
                valid_json,
            } => super::wave4_plan::inject_seed_design_file(w, path, content_digest, valid_json)?,
            ScenarioInput::SeedImportSource {
                kind,
                path,
                fingerprint,
                title,
                item_ids,
            } => super::wave4_plan::inject_seed_import_source(
                w,
                kind,
                path,
                fingerprint,
                title,
                item_ids,
            )?,
            ScenarioInput::SetProjectRoot {
                project_id,
                root_path,
            } => super::wave4_plan::inject_set_project_root(w, project_id, root_path)?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ScenarioInput, Status};
    use crate::ShadowBackend;
    use crate::atlas::{ACCOUNT_CLAUDE_MAX, AGENT_EVENTS, POLICY_CODEX_POOL};

    #[tokio::test]
    async fn no_scenario_brings_an_account_back_that_the_owner_took_away() {
        let (backend, controls) = ShadowBackend::atlas();
        let account_key = || ACCOUNT_CLAUDE_MAX.to_owned();
        for (before, after) in [
            (
                Status::AccountStatusDisconnected,
                Status::AccountStatusDisconnected,
            ),
            (Status::AccountStatusDisabled, Status::AccountStatusDisabled),
            (Status::AccountStatusDraining, Status::AccountStatusDraining),
            (Status::AccountStatusActive, Status::AccountStatusCooldown),
        ] {
            let set = |status: Status| {
                let mut world = backend.shared.world.lock();
                world.set_account(ACCOUNT_CLAUDE_MAX, |rec| {
                    rec.account.status = Some(status as i32);
                });
            };
            let status = || {
                let world = backend.shared.world.lock();
                world.accounts[ACCOUNT_CLAUDE_MAX].account.status()
            };
            let ends = match after {
                Status::AccountStatusCooldown => Status::AccountStatusActive,
                kept => kept,
            };
            for ending in [
                ScenarioInput::QuotaReset {
                    account_key: account_key(),
                },
                ScenarioInput::AdvanceClock { seconds: 86_400 },
            ] {
                set(before);
                let exhausted = ScenarioInput::MacroQuotaExhausted {
                    account_key: account_key(),
                };
                controls.inject(exhausted).await.expect("exhausted");
                assert_eq!(status(), after, "{before:?} out of quota");
                controls.inject(ending).await.expect("quota is back");
                assert_eq!(status(), ends, "{before:?} with quota again");
            }
            for input in [
                ScenarioInput::ProviderOutage {
                    account_key: account_key(),
                },
                ScenarioInput::ProviderRecovered {
                    account_key: account_key(),
                },
            ] {
                controls.inject(input).await.expect("injected");
                assert_eq!(status(), ends, "{before:?} after an outage");
            }
        }
    }

    #[tokio::test]
    async fn an_outage_threshold_out_of_range_never_fails_over() {
        let (backend, _) = ShadowBackend::atlas();
        let mut world = backend.shared.world.lock();
        let first = world.pins[AGENT_EVENTS].account_key.clone();
        let now = world.now;
        world.set_account(&first, |rec| rec.outage_since = Some(now));
        let above = akort_proto::MAX_OUTAGE_FAILOVER_SECS + 1;
        for (secs, moves) in [(0, false), (44, false), (above, false), (45, true)] {
            let policy = world.policies.get_mut(POLICY_CODEX_POOL).expect("policy");
            let trigger = policy.trigger.get_or_insert_default();
            trigger.on_provider_outage_after_secs = Some(secs);
            world.advance(60);
            let moved = world.pins[AGENT_EVENTS].account_key != first;
            assert_eq!(moved, moves, "{secs}s");
        }
    }
}
