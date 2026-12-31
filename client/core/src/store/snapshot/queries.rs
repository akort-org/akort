use std::collections::{BTreeMap, BTreeSet};

use crate::store::bounded::{rid, rrev};
use crate::store::{
    AgentRouteState, NeedsYouSource, PendingPreview, QueueEntry, RecoveryBanner, StoreSnapshot,
};
use crate::sync::InterestStatus;
use crate::v1;

impl StoreSnapshot {
    /// The banner, driven solely by the confirmed `RecoveryBatch.unresolved_count`.
    pub fn recovery_banner(&self) -> Option<RecoveryBanner> {
        self.recovery_banner_except(&BTreeSet::new())
    }

    /// The newest unresolved batch that is neither dismissed nor in `seen`.
    pub fn recovery_banner_except(&self, seen: &BTreeSet<String>) -> Option<RecoveryBanner> {
        self.recovery_batches
            .values()
            .filter(|b| {
                b.unresolved_count > 0
                    && !self.dismissed_recoveries.contains(&b.recovery_id)
                    && !seen.contains(&b.recovery_id)
            })
            .max_by(|a, b| {
                let at = |x: &v1::RecoveryBatch| x.created_at.as_ref().map_or(0, |t| t.seconds);
                at(a)
                    .cmp(&at(b))
                    .then_with(|| a.recovery_id.cmp(&b.recovery_id))
            })
            .map(|b| RecoveryBanner {
                recovery_id: b.recovery_id.clone(),
                unresolved_count: b.unresolved_count,
                total_leads: b.total_leads,
            })
    }

    pub fn interest(&self, interest_id: &str) -> Option<&InterestStatus> {
        self.interests.iter().find(|i| i.interest_id == interest_id)
    }

    /// Unresolved owner requests ordered by blocking priority, age and stable source ID.
    pub fn open_requests(&self) -> Vec<&v1::OwnerRequest> {
        let mut open: Vec<&v1::OwnerRequest> = self
            .requests
            .values()
            .filter(|r| r.resolution.is_none())
            .collect();
        open.sort_by(|a, b| {
            let at = |r: &v1::OwnerRequest| r.created_at.as_ref().map_or(0, |t| t.seconds);
            b.blocking
                .cmp(&a.blocking)
                .then_with(|| at(a).cmp(&at(b)))
                .then_with(|| a.source_id.cmp(&b.source_id))
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        open
    }

    pub fn agent_by_thread(&self, thread_id: &str) -> Option<&v1::Agent> {
        self.agents.values().find(|a| a.thread_id == thread_id)
    }

    /// The mission whose tree holds this thread's agent, if both are loaded.
    pub fn thread_mission(&self, thread_id: &str) -> Option<&v1::Mission> {
        let agent = self.agent_by_thread(thread_id)?;
        let agent_id = agent.r#ref.as_ref()?.id.as_str();
        self.agent_mission_entry(agent_id)
            .map(|(_, mission)| mission)
    }

    pub(super) fn agent_mission_entry(&self, agent_id: &str) -> Option<(&str, &v1::Mission)> {
        let mut cursor = agent_id;
        for _ in 0..=self.agents.len() {
            let agent = self.agents.get(cursor)?;
            match agent.parent_id.as_deref().filter(|p| !p.is_empty()) {
                Some(parent) => cursor = parent,
                None => {
                    return self
                        .missions
                        .iter()
                        .find(|(_, m)| m.root_id == cursor)
                        .map(|(id, m)| (id.as_str(), m));
                }
            }
        }
        None
    }

    pub fn agent_mission(&self, agent_id: &str) -> Option<String> {
        self.agent_mission_entry(agent_id)
            .map(|(id, _)| id.to_owned())
    }

    pub fn thread_transcript(&self, thread_id: &str) -> Vec<&v1::TranscriptItem> {
        let window = self.transcript.thread(thread_id);
        window.map_or_else(Vec::new, |window| window.rows().map(|row| &**row).collect())
    }

    pub fn latest_handoff(&self, thread_id: &str) -> Option<&v1::HandoffNotice> {
        let (_, item) = self.transcript.thread(thread_id)?.latest_handoff()?;
        match &item.body {
            Some(v1::transcript_item::Body::Handoff(notice)) => Some(notice),
            _ => None,
        }
    }

    pub fn agent_route_state(&self, agent_id: &str) -> AgentRouteState<'_> {
        use v1::fallback_policy::Scope;
        let pin = self.pins.get(agent_id);
        let latest_event = self
            .route_events
            .values()
            .filter(|e| e.agent_id == agent_id)
            .max_by(|a, b| {
                let ts = |e: &v1::RouteEvent| {
                    e.occurred_at
                        .as_ref()
                        .map_or((0, 0), |t| (t.seconds, t.nanos))
                };
                ts(a)
                    .cmp(&ts(b))
                    .then_with(|| a.pin_generation.cmp(&b.pin_generation))
                    .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
            });
        let account_key = pin
            .map(|p| p.account_key.as_str())
            .filter(|k| !k.is_empty());
        let account = account_key.and_then(|k| self.accounts.get(k));
        let mut quotas: Vec<&v1::QuotaWindow> = match account_key {
            Some(key) => self
                .quotas
                .values()
                .filter(|q| q.account_key == key)
                .collect(),
            None => Vec::new(),
        };
        quotas.sort_by(|a, b| {
            a.window_key
                .cmp(&b.window_key)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        let mission_id = self.agent_mission_entry(agent_id).map(|(id, _)| id);
        let role_key = self
            .agents
            .get(agent_id)
            .map(|a| a.role_key.as_str())
            .filter(|k| !k.is_empty());
        let pool_key = pin
            .and_then(|p| p.route.as_ref())
            .map(|r| r.pool_key.as_str())
            .filter(|k| !k.is_empty());
        let find_policy = |pred: &dyn Fn(&Scope) -> bool| {
            self.policies
                .values()
                .find(|p| p.scope.as_ref().is_some_and(pred))
        };
        let effective_policy = mission_id
            .and_then(|id| find_policy(&|s| matches!(s, Scope::MissionId(m) if m == id)))
            .or_else(|| {
                role_key
                    .and_then(|key| find_policy(&|s| matches!(s, Scope::RoleKey(r) if r == key)))
            })
            .or_else(|| {
                pool_key
                    .and_then(|key| find_policy(&|s| matches!(s, Scope::PoolKey(p) if p == key)))
            });
        let on_non_primary = pin
            .and_then(|p| p.route.as_ref())
            .zip(effective_policy.and_then(|pol| pol.primary.as_ref()))
            .is_some_and(|(cur, primary)| {
                cur.harness_key != primary.harness_key
                    || cur.model_key != primary.model_key
                    || cur.pool_key != primary.pool_key
                    || (!primary.environment_id.is_empty()
                        && cur.environment_id != primary.environment_id)
            });
        let rolled_over = pin.zip(latest_event).is_some_and(|(p, e)| {
            e.pin_generation == p.generation && e.kind == Some(v1::RouteEventKind::Rollover as i32)
        });
        AgentRouteState {
            pin,
            latest_event,
            account,
            quotas,
            effective_policy,
            can_failback: pin.is_some() && (on_non_primary || rolled_over),
        }
    }

    pub fn environment_routes(&self, env_id: &str) -> Vec<&v1::ConnectionRoute> {
        let mut routes: Vec<&v1::ConnectionRoute> = self
            .connection_routes
            .values()
            .filter(|r| r.environment_id == env_id)
            .collect();
        routes.sort_by(|a, b| {
            b.preferred
                .cmp(&a.preferred)
                .then_with(|| rid(&a.r#ref).cmp(rid(&b.r#ref)))
        });
        routes
    }

    pub fn preferred_route(&self, env_id: &str) -> Option<&v1::ConnectionRoute> {
        let env_route_id = self
            .environments
            .get(env_id)
            .and_then(|e| e.route_ref.as_ref())
            .map(|r| r.id.as_str())
            .filter(|id| !id.is_empty());
        let routes = self.environment_routes(env_id);
        routes
            .iter()
            .copied()
            .find(|r| r.preferred)
            .or_else(|| {
                env_route_id.and_then(|id| routes.iter().copied().find(|r| rid(&r.r#ref) == id))
            })
            .or_else(|| routes.into_iter().next())
    }

    /// The peer host an agent runs on, named for its badge; `None` when it runs on the connected environment.
    pub fn host_badge(&self, agent_id: &str) -> Option<&str> {
        let env_id = self.agents.get(agent_id)?.execution_environment_id.as_str();
        if env_id.is_empty() || env_id == self.environment_id {
            return None;
        }
        Some(
            self.environments
                .get(env_id)
                .map(|env| env.name.as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(env_id),
        )
    }

    /// Agents per peer environment whose host is stale (`stale_since` set), for the reconnecting overlay.
    pub fn stale_agent_counts(&self) -> BTreeMap<&str, usize> {
        let mut counts = BTreeMap::new();
        for agent in self.agents.values() {
            let env_id = agent.execution_environment_id.as_str();
            if self
                .environments
                .get(env_id)
                .is_some_and(|env| env.stale_since.is_some())
            {
                *counts.entry(env_id).or_insert(0) += 1;
            }
        }
        counts
    }

    pub fn needs_you_source<'a>(&'a self, req: &'a v1::OwnerRequest) -> NeedsYouSource<'a> {
        let non_empty = |s: Option<&'a str>| s.filter(|v| !v.is_empty());
        let agent = self.agents.get(&req.source_id);
        let mission_entry = self.agent_mission_entry(&req.source_id);
        let mission_id =
            non_empty(req.source_mission_id.as_deref()).or_else(|| mission_entry.map(|(id, _)| id));
        let mission_title = non_empty(req.source_mission_title.as_deref()).or_else(|| {
            mission_id
                .and_then(|id| self.missions.get(id))
                .or_else(|| mission_entry.map(|(_, m)| m))
                .map(|m| m.title.as_str())
                .filter(|t| !t.is_empty())
        });
        let agent_title = non_empty(req.source_agent_title.as_deref())
            .or_else(|| agent.map(|a| a.title.as_str()).filter(|t| !t.is_empty()));
        let agent_role = non_empty(req.source_agent_role.as_deref())
            .or_else(|| agent.map(|a| a.role_key.as_str()).filter(|r| !r.is_empty()));
        NeedsYouSource {
            mission_id,
            mission_title,
            agent_title,
            agent_role,
        }
    }

    /// Confirmed queue items with tentative edits applied, followed by tentative appends in submit order.
    pub fn queue_view(&self, thread_id: &str) -> Vec<QueueEntry> {
        let mut confirmed: Vec<&v1::QueueItem> = self
            .queue
            .values()
            .filter(|q| q.thread_id == thread_id)
            .collect();
        confirmed.sort_by(|a, b| a.order_key.cmp(&b.order_key));
        let mut out: Vec<QueueEntry> = Vec::new();
        for item in confirmed {
            let id = rid(&item.r#ref).to_owned();
            let mut held = item.held;
            let mut removed = false;
            let mut text = (!item.text_preview.is_empty()).then(|| item.text_preview.clone());
            for pending in self.pending.values() {
                if let PendingPreview::QueueEdit {
                    item_id,
                    held: h,
                    removed: r,
                    text: t,
                    ..
                } = &pending.preview
                    && item_id == &id
                {
                    held = h.unwrap_or(held);
                    removed |= *r;
                    if let Some(replacement) = t {
                        text = Some(replacement.clone());
                    }
                }
            }
            if !removed {
                out.push(QueueEntry {
                    item_id: id,
                    order_key: item.order_key.clone(),
                    held,
                    tentative: false,
                    text,
                    revision: rrev(&item.r#ref),
                });
            }
        }
        for pending in self.pending.values() {
            if let PendingPreview::QueueEdit {
                item_id,
                before_id: Some(before),
                ..
            } = &pending.preview
                && let Some(from) = out.iter().position(|e| e.item_id == *item_id)
            {
                let entry = out.remove(from);
                let to = match before.as_deref() {
                    Some(target_id) => out
                        .iter()
                        .position(|e| e.item_id == target_id)
                        .unwrap_or(out.len()),
                    None => out.len(),
                };
                out.insert(to, entry);
            }
        }
        for pending in self.pending.values() {
            if let PendingPreview::Queue { thread_id: t, text } = &pending.preview
                && t == thread_id
            {
                out.push(QueueEntry {
                    item_id: pending.client_request_id.clone(),
                    order_key: String::new(),
                    held: false,
                    tentative: true,
                    text: Some(text.clone()),
                    revision: 0,
                });
            }
        }
        out
    }

    /// Findings on a lane without a disposition; each one blocks MarkDone and LandLane.
    pub fn untriaged(&self, lane_id: &str) -> Vec<&v1::Finding> {
        self.findings
            .values()
            .filter(|f| f.lane_id == lane_id && f.disposition.is_none())
            .filter(|f| f.state != Some(v1::FindingState::Resolved as i32))
            .collect()
    }

    pub fn pending_triage(&self, finding_id: &str) -> Option<v1::TriageDisposition> {
        self.pending.values().find_map(|p| match &p.preview {
            PendingPreview::Triage {
                finding_id: f,
                disposition,
            } if f == finding_id => Some(*disposition),
            _ => None,
        })
    }

    pub fn pins_on(&self, account_key: &str) -> usize {
        self.pins
            .values()
            .filter(|p| p.account_key == account_key)
            .count()
    }
}
