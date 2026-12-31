use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chrono::{DateTime, Utc};
use prost::Message;
use tokio::sync::mpsc;

use crate::sync::Collection;
use crate::v1::event::Change;
use crate::v1::server_frame::Frame;
use crate::{ClientError, staging, v1};

pub(crate) const LOG_RETENTION: usize = 50_000;
pub(crate) const DEFAULT_PAGE: u32 = 50;
pub(crate) const MAX_PAGE: u32 = 500;
pub(crate) const PAGE_BYTES: usize = 1024 * 1024;

pub(crate) type FrameTx = mpsc::Sender<Result<v1::ServerFrame, ClientError>>;

#[derive(Debug, Clone)]
pub(crate) struct EventScope {
    pub collection: Collection,
    pub project_id: Option<String>,
    pub mission_id: Option<String>,
    pub thread_id: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Logged {
    pub cursor: u64,
    pub event: v1::Event,
    pub scope: EventScope,
}

#[derive(Debug)]
pub(crate) struct SessionInterest {
    pub generation: u64,
    pub collection: Collection,
    pub project_id: Option<String>,
    pub mission_id: Option<String>,
    pub thread_id: Option<String>,
    pub overflow_from: Option<u64>,
    pub last_sent: u64,
}

impl SessionInterest {
    fn matches(&self, scope: &EventScope) -> bool {
        if scope.collection == Collection::Activity {
            return self.collection == Collection::Activity
                && activity::is_in_target(
                    [&self.project_id, &self.mission_id, &self.thread_id],
                    scope,
                );
        }
        let collection = match self.collection {
            Collection::All => true,
            other => other == scope.collection,
        };
        let project = self
            .project_id
            .as_deref()
            .filter(|want| !want.is_empty())
            .is_none_or(|want| scope.project_id.as_deref() == Some(want));
        let mission = match (&self.mission_id, &scope.mission_id) {
            (Some(want), Some(have)) => want == have,
            _ => true,
        };
        let thread = match (&self.thread_id, &scope.thread_id) {
            (Some(want), Some(have)) => want == have,
            _ => true,
        };
        collection && project && mission && thread
    }
}

#[derive(Debug)]
pub(crate) struct Session {
    pub id: u64,
    pub tx: FrameTx,
    pub interests: BTreeMap<String, SessionInterest>,
    pub closed: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct StoredReceipt {
    pub method: &'static str,
    pub digest: String,
    pub device_id: String,
    pub receipt: v1::Receipt,
}

#[derive(Debug, Clone)]
pub(crate) struct UnackedSend {
    /// The turn the Send starts once acked.
    pub turn: String,
    /// Its stored receipt, failed if Stop or Restart cancels the Send; none for a goal, whose create is complete.
    pub receipt_key: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct QueuedSendRec {
    pub body: String,
    pub citations: Vec<v1::MessageCitation>,
    pub attachments: Vec<v1::Attachment>,
    pub fresh_context: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct StagedBatch {
    pub purpose: Option<i32>,
    pub environment_id: String,
    pub target_key: String,
    pub chunks: BTreeMap<u64, Vec<u8>>,
    pub sealed: Option<v1::Ref>,
}

pub(crate) fn target_key(target: &v1::Target) -> String {
    [
        ("project", &target.project_id),
        ("mission", &target.mission_id),
        ("node", &target.node_id),
        ("thread", &target.thread_id),
        ("turn", &target.turn_id),
        ("entity", &target.entity_id),
    ]
    .into_iter()
    .filter_map(|(name, value)| {
        value
            .as_deref()
            .filter(|v| !v.is_empty())
            .map(|v| format!("{name}={v}"))
    })
    .collect::<Vec<_>>()
    .join(";")
}

#[derive(Debug, Clone)]
pub(crate) struct ResumeAttempt {
    pub lead_ids: Vec<String>,
    pub outcomes: Vec<v1::RecoveryLeadOutcome>,
    pub remaining: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct PendingRouteSwitch {
    pub command_id: String,
    pub device_id: String,
    pub target: v1::Target,
    pub route: v1::RouteTarget,
    pub account_key: Option<String>,
    pub context_policy: i32,
    pub requested_generation: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct AgentRec {
    pub agent: v1::Agent,
    pub mission_id: String,
    pub depth: u32,
    pub ordinal: u64,
    pub current_turn: String,
    pub recovery_paused: bool,
    pub explicit_stop: bool,
    pub turn_generation: u64,
    pub turn_settled: bool,
    pub context_generation: u64,
}

pub(crate) const CHECKPOINT_KIND: &str = "checkpoints";
pub(crate) const PR_CHECK_KIND: &str = "pr_checks";
pub(crate) const LOG_KIND: &str = "logs";

/// The daemon's canonical `PrCheck` key (`pr_sync::check_id`); length-prefixed so distinct `(pr_id, name)` pairs never collide.
pub(crate) fn pr_check_id(pr_id: &str, name: &str) -> String {
    format!("check:v2:{}:{pr_id}:{name}", pr_id.len())
}
pub(crate) const TRANSFER_ACK_KIND: &str = "transfer_acknowledgment";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MissionCheckpoint {
    pub checkpoint_id: String,
    pub mission_revision: u64,
    pub owner_epoch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransferAck {
    pub destination_environment_id: String,
    pub preparation_revision: u64,
    pub checkpoint_id: String,
    pub handoff_fence: u64,
}

#[derive(Debug, Clone)]
pub(crate) struct MissionRec {
    pub mission: v1::Mission,
    pub owner_epoch: u64,
    pub execution_environment_id: String,
    pub checkpoint: Option<MissionCheckpoint>,
}

#[derive(Debug, Clone)]
pub(crate) struct NodeRec {
    pub node: v1::PlanNode,
    pub mission_id: String,
    pub repo_id: String,
    pub ordinal: u64,
    pub title: String,
    pub done: bool,
    pub launched: bool,
    pub lease_holder: bool,
    pub unsettled_effect: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct AccountRec {
    pub account: v1::Account,
    pub pool_key: String,
    pub outage_since: Option<DateTime<Utc>>,
    pub fatal: bool,
}

/// Where a fallen-back agent came from, so failback can restore its primary route.
#[derive(Debug, Clone)]
pub(crate) struct FallbackState {
    pub policy_id: String,
    pub primary_route: v1::RouteTarget,
    pub chain_index: Option<u64>,
    pub failback_pending: bool,
}

#[derive(Debug, Default)]
pub(crate) struct World {
    pub env_id: String,
    pub epoch: String,
    pub head: u64,
    pub now: DateTime<Utc>,
    pub seq: u64,
    pub log: VecDeque<Logged>,
    pub log_floor: u64,
    pub sessions: Vec<Session>,
    pub next_session: u64,
    pub acks: Vec<v1::AckFrame>,
    pub receipts: BTreeMap<String, StoredReceipt>,
    pub lose_next_reply: bool,
    pub request_id: Option<String>,
    pub dispatch_count: BTreeMap<&'static str, u64>,

    pub projects: BTreeMap<String, v1::Project>,
    pub missions: BTreeMap<String, MissionRec>,
    pub agents: BTreeMap<String, AgentRec>,
    /// Agent → its accepted Send awaiting dispatch authorization and the runtime ack.
    pub unacked_sends: BTreeMap<String, UnackedSend>,
    /// Key, revision and own result, if any, of accepted receipts to complete once they are stored.
    pub acked_receipts: Vec<(String, u64, Option<v1::Ref>)>,
    pub waves: BTreeMap<String, v1::Wave>,
    pub wave_members: BTreeMap<String, v1::Member>,
    pub transcript: BTreeMap<String, v1::TranscriptItem>,
    pub markers: BTreeMap<String, v1::Marker>,
    pub queue: BTreeMap<String, v1::QueueItem>,
    pub queued_send_meta: BTreeMap<String, QueuedSendRec>,
    pub stages: BTreeMap<String, v1::Stage>,
    pub checks: BTreeMap<String, v1::StageCheck>,
    pub todos: BTreeMap<String, v1::Todo>,
    pub requests: BTreeMap<String, v1::OwnerRequest>,
    pub artifacts: BTreeMap<String, v1::Artifact>,
    pub bodies: BTreeMap<String, Vec<u8>>,
    pub staged: BTreeMap<String, StagedBatch>,
    pub watchers: BTreeMap<String, v1::Watcher>,
    pub watcher_runs: BTreeMap<String, v1::WatcherRun>,
    pub processes: BTreeMap<String, v1::OwnedProcess>,
    pub logs: BTreeMap<String, v1::LogChunk>,
    pub recovery_batches: BTreeMap<String, v1::RecoveryBatch>,
    pub recovery_leads: BTreeMap<(String, String), v1::RecoveryLeadEntry>,
    pub resume_attempts: BTreeMap<(String, String), ResumeAttempt>,

    pub nodes: BTreeMap<String, NodeRec>,
    pub edges: BTreeMap<String, v1::Edge>,
    pub findings: BTreeMap<String, v1::Finding>,
    pub plan_milestones: BTreeMap<String, v1::MilestoneSummary>,
    pub archived: BTreeMap<String, v1::ArchivedNode>,
    pub file_locks: BTreeMap<String, v1::FileLock>,
    pub contracts: BTreeMap<String, v1::Contract>,
    pub landing_stages: BTreeMap<String, v1::LandingStage>,
    pub pipelining: BTreeMap<String, v1::NodePipelining>,

    pub prs: BTreeMap<String, v1::PullRequest>,
    pub pr_checks: BTreeMap<String, v1::PrCheck>,
    pub guide: BTreeMap<String, v1::GuideEntry>,
    pub threads: BTreeMap<String, v1::ReviewThread>,
    pub changes: BTreeMap<String, v1::ChangedFile>,
    pub hunks: BTreeMap<String, v1::Hunk>,

    pub harnesses: BTreeMap<String, v1::Harness>,
    pub models: BTreeMap<String, v1::Model>,
    pub pools: BTreeMap<String, v1::Pool>,
    pub accounts: BTreeMap<String, AccountRec>,
    pub pins: BTreeMap<String, v1::Pin>,
    pub quotas: BTreeMap<String, v1::QuotaWindow>,
    pub usage: BTreeMap<String, v1::UsageSample>,
    pub capabilities: BTreeMap<(String, String), v1::Capability>,
    pub policies: BTreeMap<String, v1::FallbackPolicy>,
    pub fallback_entries: BTreeMap<(String, u64), v1::FallbackEntry>,
    pub route_history: BTreeMap<String, v1::RouteEvent>,
    pub roles: BTreeMap<String, v1::Role>,
    pub mcp_servers: BTreeMap<String, v1::McpServer>,
    pub fallback: BTreeMap<String, FallbackState>,
    pub pending_routes: BTreeMap<String, PendingRouteSwitch>,

    pub environments: BTreeMap<String, v1::Environment>,
    pub routes: BTreeMap<String, v1::ConnectionRoute>,
    pub devices: BTreeMap<String, v1::Device>,
    pub leases: BTreeMap<String, v1::Lease>,
    pub capacities: BTreeMap<(String, String), u32>,
    pub waiters: BTreeMap<String, v1::Waiter>,
    pub host_receipts: BTreeMap<String, v1::HostReceipt>,
    pub handoffs: BTreeMap<String, v1::Handoff>,
    pub transfer_acknowledgments: BTreeMap<String, TransferAck>,

    pub link_down: BTreeSet<String>,
    pub host_unreachable: BTreeSet<String>,
    pub delivered_children: BTreeSet<String>,
    pub pending_completions: BTreeSet<String>,
    pub wake_count: u64,
    pub tool_executions: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
    pub blocker_sets: BTreeMap<String, Vec<v1::Blocker>>,
    pub governance: super::wave4_governance::GovernanceState,
    /// Key of a provider this simulated machine cannot use.
    pub held_provider: Option<String>,
    pub sign_ins: super::wave4_governance::account_login::SignIns,
    pub plan_w4: super::wave4_plan::PlanWave4State,
    pub scheduled_tasks: BTreeMap<String, v1::ScheduledTask>,
    pub journal: activity::Journal,
}

/// One row of a keyset-ordered collection: `key` sorts, `id` is the immutable tie-break and anchor.
pub(crate) struct Row<T> {
    pub key: String,
    pub id: String,
    pub item: T,
}

impl<T> Row<T> {
    pub fn new(key: impl Into<String>, id: impl Into<String>, item: T) -> Self {
        Self {
            key: key.into(),
            id: id.into(),
            item,
        }
    }
}

pub(crate) struct Paged<T> {
    pub rows: Vec<T>,
    pub page: v1::PageInfo,
    pub at: v1::Cursor,
}

pub(crate) fn rref(kind: &str, id: &str, revision: u64, environment_id: &str) -> v1::Ref {
    v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision,
        environment_id: environment_id.to_owned(),
    }
}

pub(crate) fn ref_id(r: &Option<v1::Ref>) -> &str {
    r.as_ref().map_or("", |r| r.id.as_str())
}

pub(crate) fn ref_rev(r: &Option<v1::Ref>) -> u64 {
    r.as_ref().map_or(0, |r| r.revision)
}

pub(crate) fn bump(r: &mut Option<v1::Ref>) -> u64 {
    let r = r.get_or_insert_with(Default::default);
    r.revision += 1;
    r.revision
}

pub(crate) fn ts(time: DateTime<Utc>) -> Option<prost_types::Timestamp> {
    Some(akort_proto::utc_to_timestamp(time))
}

impl World {
    pub fn next_id(&mut self, prefix: &str) -> String {
        self.seq += 1;
        format!("{prefix}-{:06}", self.seq)
    }

    pub fn next_project_id(&mut self) -> String {
        let limit = self.projects.len().saturating_add(1);
        for _ in 0..limit {
            let id = self.next_id("project");
            if !self.projects.contains_key(&id) {
                return id;
            }
        }
        unreachable!(
            "strictly increasing sequence must find a free project id within projects.len() + 1"
        )
    }

    pub fn cursor(&self, cursor: u64) -> v1::Cursor {
        v1::Cursor {
            environment_id: self.env_id.clone(),
            stream_epoch: self.epoch.clone(),
            cursor,
        }
    }

    pub fn r(&self, kind: &str, id: &str, revision: u64) -> v1::Ref {
        rref(kind, id, revision, &self.env_id)
    }

    /// Recomputes a mission's agent counts and unresolved request count from records; true when changed.
    pub fn recount_mission(&mut self, mission_id: &str) -> bool {
        let mut counts = v1::AgentCounts::default();
        for rec in self.agents.values().filter(|a| a.mission_id == mission_id) {
            match rec
                .agent
                .state
                .and_then(|s| v1::AgentState::try_from(s).ok())
            {
                Some(v1::AgentState::Running) => counts.running += 1,
                Some(v1::AgentState::Waiting) => counts.waiting += 1,
                Some(v1::AgentState::NeedsYou) => counts.needs_you += 1,
                Some(v1::AgentState::Queued) => counts.queued += 1,
                Some(v1::AgentState::Done) => counts.done += 1,
                Some(v1::AgentState::Failed) => counts.failed += 1,
                Some(v1::AgentState::Stopped) => counts.stopped += 1,
                None => {}
            }
        }
        let requests = self
            .requests
            .values()
            .filter(|r| r.resolution.is_none())
            .filter(|r| self.agent_mission(&r.source_id).as_deref() == Some(mission_id))
            .count() as u64;
        let Some(rec) = self.missions.get_mut(mission_id) else {
            return false;
        };
        let changed =
            rec.mission.counts.as_ref() != Some(&counts) || rec.mission.request_count != requests;
        rec.mission.counts = Some(counts);
        rec.mission.request_count = requests;
        changed
    }

    /// Recounts and emits the mission when its derived counts changed.
    pub fn refresh_mission(&mut self, mission_id: &str) {
        if self.recount_mission(mission_id)
            && let Some(rec) = self.missions.get_mut(mission_id)
        {
            bump(&mut rec.mission.r#ref);
            let mission = rec.mission.clone();
            self.emit(Change::Mission(mission));
        }
    }

    /// Mutates an agent, bumps its revision and emits it, then refreshes its mission counts.
    pub fn update_agent(&mut self, agent_id: &str, f: impl FnOnce(&mut AgentRec)) -> Option<u64> {
        let rec = self.agents.get_mut(agent_id)?;
        f(rec);
        let revision = bump(&mut rec.agent.r#ref);
        let agent = rec.agent.clone();
        let mission = rec.mission_id.clone();
        self.emit(Change::Agent(agent));
        self.refresh_mission(&mission);
        Some(revision)
    }

    /// A live forge observation like the daemon's `observe_check`: only terminal statuses stamp `completed_at`.
    pub fn add_check(
        &mut self,
        pr_id: &str,
        name: &str,
        head: &str,
        status: v1::CheckStatus,
        log: &str,
    ) {
        let terminal = matches!(
            status,
            v1::CheckStatus::Success
                | v1::CheckStatus::Failure
                | v1::CheckStatus::Skipped
                | v1::CheckStatus::Cancelled
        );
        let completed_at = terminal.then(|| ts(self.now)).flatten();
        self.observe_check_with(pr_id, name, head, status, log, completed_at);
    }

    /// Upserts a PR check like the daemon's `observe_check_with`: bumps the revision and keeps the prior log when `log` is empty.
    pub fn observe_check_with(
        &mut self,
        pr_id: &str,
        name: &str,
        head: &str,
        status: v1::CheckStatus,
        log: &str,
        completed_at: Option<prost_types::Timestamp>,
    ) {
        let id = pr_check_id(pr_id, name);
        let env_id = self.env_id.clone();
        let check = self
            .pr_checks
            .entry(id.clone())
            .or_insert_with(|| v1::PrCheck {
                r#ref: Some(rref(PR_CHECK_KIND, &id, 0, &env_id)),
                pr_id: pr_id.to_owned(),
                name: name.to_owned(),
                ..Default::default()
            });
        let settled = check.status == Some(status as i32)
            && check.head_sha == head
            && check.completed_at.is_some()
            && completed_at.is_some();
        check.status = Some(status as i32);
        check.head_sha = head.to_owned();
        if !log.is_empty() {
            check.log_ref = Some(rref(LOG_KIND, log, 1, &env_id));
        }
        if !settled {
            check.completed_at = completed_at;
        }
        bump(&mut check.r#ref);
    }

    pub fn seed_pin(
        &mut self,
        agent_id: &str,
        route: v1::RouteTarget,
        account_key: &str,
        generation: u64,
    ) {
        let id = format!("pin-{agent_id}");
        let pin = v1::Pin {
            r#ref: Some(rref("pin", &id, generation, &self.env_id)),
            agent_id: agent_id.to_owned(),
            route: Some(route),
            account_key: account_key.to_owned(),
            generation,
            checkpoint_ref: None,
            inference_slot_lease_id: None,
        };
        if let Some(rec) = self.agents.get_mut(agent_id) {
            rec.agent.pin_ref = pin.r#ref.clone();
        }
        self.pins.insert(agent_id.to_owned(), pin);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_handoff_transcript(
        &mut self,
        agent_id: &str,
        from_route: Option<v1::RouteTarget>,
        to_route: v1::RouteTarget,
        from_account_key: &str,
        to_account_key: &str,
        reason: v1::HandoffReason,
        context_policy: v1::ContextPolicy,
        pin_generation: u64,
    ) {
        let Some(rec) = self.agents.get(agent_id) else {
            return;
        };
        let thread_id = rec.agent.thread_id.clone();
        let turn_id = rec.current_turn.clone();
        let wave_id = rec.agent.wave_id.clone().unwrap_or_default();
        let same_model = from_route.as_ref().is_some_and(|from| {
            from.harness_key == to_route.harness_key && from.model_key == to_route.model_key
        });
        let same_account = !from_account_key.is_empty() && from_account_key == to_account_key;
        let cache_impact =
            if same_model && same_account && context_policy == v1::ContextPolicy::Keep {
                v1::CacheImpact::Warm
            } else if same_model && context_policy != v1::ContextPolicy::Fresh {
                v1::CacheImpact::Partial
            } else {
                v1::CacheImpact::Cold
            };
        let max_ordinal = self
            .transcript
            .values()
            .filter(|i| i.thread_id == thread_id)
            .map(|i| i.ordinal)
            .max()
            .unwrap_or(0);
        let id = self.next_id("ti");
        let item = v1::TranscriptItem {
            r#ref: Some(self.r("transcript_item", &id, 1)),
            thread_id,
            turn_id,
            wave_id,
            ordinal: max_ordinal + 1,
            occurred_at: ts(self.now),
            body: Some(v1::transcript_item::Body::Handoff(v1::HandoffNotice {
                from_route,
                to_route: Some(to_route),
                reason: Some(reason as i32),
                summary_stats: None,
                cache_impact: Some(cache_impact as i32),
                from_account_key: from_account_key.to_owned(),
                to_account_key: to_account_key.to_owned(),
                context_policy: Some(context_policy as i32),
                pin_generation,
                artifact_ref: None,
            })),
            attachments: Vec::new(),
            citations: Vec::new(),
        };
        self.transcript.insert(id, item.clone());
        self.emit(Change::TranscriptItem(item));
    }

    pub fn agent_mission(&self, agent_id: &str) -> Option<String> {
        self.agents.get(agent_id).map(|a| a.mission_id.clone())
    }

    pub fn mission_checkpoint(&self, mission_id: &str) -> Option<v1::Ref> {
        let rec = self.missions.get(mission_id)?;
        let checkpoint = rec.checkpoint.as_ref()?;
        Some(v1::Ref {
            kind: CHECKPOINT_KIND.to_owned(),
            id: checkpoint.checkpoint_id.clone(),
            revision: checkpoint.mission_revision,
            environment_id: rec.execution_environment_id.clone(),
        })
    }

    pub(crate) fn thread_mission(&self, thread_id: &str) -> Option<String> {
        self.agents
            .values()
            .find(|a| a.agent.thread_id == thread_id)
            .map(|a| a.mission_id.clone())
    }

    pub(crate) fn mission_project(&self, mission_id: &str) -> Option<String> {
        self.missions
            .get(mission_id)
            .map(|m| m.mission.project_id.clone())
            .filter(|id| !id.is_empty())
    }

    pub(crate) fn node_mission(&self, node_id: &str) -> Option<String> {
        self.nodes.get(node_id).map(|n| n.mission_id.clone())
    }
}

mod activity;
mod events;
mod sessions;

pub(crate) fn frame_gap(
    interest_id: &str,
    generation: u64,
    from: u64,
    to: u64,
    reason: &str,
) -> v1::ServerFrame {
    v1::ServerFrame {
        frame: Some(Frame::Gap(v1::GapFrame {
            interest_id: interest_id.to_owned(),
            generation,
            from_cursor: from,
            to_cursor: to,
            reason: reason.to_owned(),
        })),
    }
}

pub(crate) fn collection_of_kind(kind: &str) -> Collection {
    match kind {
        "projects" => Collection::Projects,
        "agent" => Collection::Agents,
        "mission" => Collection::Missions,
        "wave" => Collection::Waves,
        "queue_item" => Collection::Queue,
        "transcript_item" => Collection::Transcript,
        "owner_request" => Collection::Requests,
        "plan_node" | "finding" | "edge" => Collection::Plan,
        "pin" | "account" | "route_event" | "harness" | "policy" => Collection::Routing,
        "environment" | "lease" => Collection::Environments,
        "recovery_batch" | "recovery_lead" => Collection::Recovery,
        "pull_request" => Collection::Prs,
        "scheduled_tasks" => Collection::ScheduledTasks,
        activity::ACTIVITY_KIND => Collection::Activity,
        _ => Collection::All,
    }
}

#[cfg(test)]
mod tests;
