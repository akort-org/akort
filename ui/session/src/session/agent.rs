//! Shared agent-session contracts, independent interest lifecycles, receipt handling and action helpers.

use akort_client::{
    AkortStore, Collection, Command, InterestPhase, InterestSpec, Rpc, StoreSnapshot,
};

use crate::session::{PanelTab, PopoutSurface, WindowKey};
use crate::v1;
use akort_ui_kit::theme::AgentState;

pub const MAX_GRID_PINS: usize = 4;
pub const GRID_PIN_LIMIT_ERROR: &str = "Grid already has 4 pinned agents — unpin one first";

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AgentTarget {
    pub mission_id: String,
    pub agent_id: String,
    pub thread_id: String,
}

impl AgentTarget {
    pub fn canonical_thread_link(&self) -> String {
        format!(
            "akort://mission/{}/agent/{}/thread/{}",
            self.mission_id, self.agent_id, self.thread_id
        )
    }

    pub fn popout_key(&self) -> WindowKey {
        WindowKey {
            mission_id: self.mission_id.clone(),
            surface: PopoutSurface::Agent,
            target_id: self.agent_id.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentAction {
    OpenInline,
    PopOutWindow,
    PinToGrid,
    SteerNow,
    SwitchModel,
    FocusSubtree,
    ViewDetailsAndLogs,
    CopyThreadLink,
    RestartFresh,
    StopAgentOrSubtree,
}

impl AgentAction {
    pub const ALL: [AgentAction; 10] = [
        Self::OpenInline,
        Self::PopOutWindow,
        Self::PinToGrid,
        Self::SteerNow,
        Self::SwitchModel,
        Self::FocusSubtree,
        Self::ViewDetailsAndLogs,
        Self::CopyThreadLink,
        Self::RestartFresh,
        Self::StopAgentOrSubtree,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::OpenInline => "Open inline",
            Self::PopOutWindow => "Pop out window",
            Self::PinToGrid => "Pin to Grid",
            Self::SteerNow => "Steer now",
            Self::SwitchModel => "Switch model / hand off…",
            Self::FocusSubtree => "Focus subtree",
            Self::ViewDetailsAndLogs => "View details & logs",
            Self::CopyThreadLink => "Copy thread link",
            Self::RestartFresh => "Restart (fresh context)",
            Self::StopAgentOrSubtree => "Stop agent",
        }
    }

    pub const fn is_destructive(self) -> bool {
        matches!(self, Self::RestartFresh | Self::StopAgentOrSubtree)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HandoffTiming {
    #[default]
    AfterCurrentTurn,
    Immediate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum HandoffContextMode {
    #[default]
    SmartSummary,
    FullContext,
    FreshStart,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedHandoff {
    pub target_route: v1::RouteTarget,
    pub account_key: String,
    pub display_label: String,
    pub context_mode: HandoffContextMode,
    pub timing: HandoffTiming,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRouteView {
    pub agent_id: String,
    pub harness_key: String,
    pub model_key: String,
    pub account_key: String,
    pub display_pill: String,
    pub display_full: String,
    pub pin_generation: u64,
    pub latest_handoff: Option<v1::RouteEvent>,
    pub can_switch_back: bool,
    pub quota_remaining_pct: Option<u8>,
    pub quota_reset_hint: Option<String>,
}

pub fn default_context_mode(from_harness: &str, to_harness: &str) -> HandoffContextMode {
    if !from_harness.is_empty() && from_harness == to_harness {
        HandoffContextMode::FullContext
    } else {
        HandoffContextMode::SmartSummary
    }
}

pub fn to_proto_context_policy(mode: HandoffContextMode) -> v1::ContextPolicy {
    match mode {
        HandoffContextMode::FullContext => v1::ContextPolicy::Keep,
        HandoffContextMode::SmartSummary => v1::ContextPolicy::Compact,
        HandoffContextMode::FreshStart => v1::ContextPolicy::Fresh,
    }
}

pub fn to_proto_apply_timing(timing: HandoffTiming) -> v1::RouteApplyTiming {
    match timing {
        HandoffTiming::AfterCurrentTurn => v1::RouteApplyTiming::NextTurn,
        HandoffTiming::Immediate => v1::RouteApplyTiming::Immediate,
    }
}

pub fn resolve_agent_route_view(snapshot: &StoreSnapshot, agent_id: &str) -> AgentRouteView {
    let state = snapshot.agent_route_state(agent_id);
    let pin = state.pin;
    let route = pin.and_then(|p| p.route.as_ref());
    let harness_key = route.map(|r| r.harness_key.clone()).unwrap_or_default();
    let model_key = route.map(|r| r.model_key.clone()).unwrap_or_default();
    let account_key = pin.map(|p| p.account_key.clone()).unwrap_or_default();
    let pin_generation = pin.map_or(0, |p| p.generation);

    let model_id = format!("{harness_key}/{model_key}");
    let model_label = snapshot
        .models
        .get(&model_id)
        .or_else(|| {
            snapshot
                .models
                .values()
                .find(|m| m.harness_key == harness_key && m.model_key == model_key)
        })
        .map(|m| m.label.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| (!model_key.is_empty()).then_some(model_key.as_str()));

    let account_label = state
        .account
        .map(|a| a.label.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| (!account_key.is_empty()).then_some(account_key.as_str()));

    let display_pill = model_label.unwrap_or("Default route").to_owned();
    let display_full = match (model_label, account_label) {
        (Some(model), Some(account)) => format!("{model} · {account}"),
        (Some(model), None) => model.to_owned(),
        (None, Some(account)) => account.to_owned(),
        (None, None) => "Unpinned".to_owned(),
    };

    let most_used_quota = state
        .quotas
        .iter()
        .copied()
        .max_by(|a, b| a.used_fraction.total_cmp(&b.used_fraction));
    let quota_remaining_pct =
        most_used_quota.map(|q| ((1.0 - q.used_fraction).clamp(0.0, 1.0) * 100.0).round() as u8);
    let quota_reset_hint = most_used_quota
        .and_then(|q| q.resets_at.as_ref())
        .or_else(|| state.account.and_then(|a| a.resets_at.as_ref()))
        .and_then(|ts| chrono::DateTime::from_timestamp(ts.seconds, ts.nanos.max(0) as u32))
        .map(|dt| format!("Resets {}", dt.format("%H:%M UTC")));

    AgentRouteView {
        agent_id: agent_id.to_owned(),
        harness_key,
        model_key,
        account_key,
        display_pill,
        display_full,
        pin_generation,
        latest_handoff: state.latest_event.cloned(),
        can_switch_back: state.can_failback,
        quota_remaining_pct,
        quota_reset_hint,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MenuAnchor {
    pub x: f32,
    pub y: f32,
}

impl MenuAnchor {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub const fn as_tuple(self) -> (f32, f32) {
        (self.x, self.y)
    }
}

impl From<(f32, f32)> for MenuAnchor {
    fn from((x, y): (f32, f32)) -> Self {
        Self { x, y }
    }
}

impl From<MenuAnchor> for (f32, f32) {
    fn from(anchor: MenuAnchor) -> Self {
        (anchor.x, anchor.y)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentPresentation {
    Inline,
    Detached,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinGridOutcome {
    Pinned,
    Unpinned,
    AtLimit,
}

pub fn pin_or_toggle_grid_agent(
    pinned_grid_ids: &mut Vec<String>,
    agent_id: &str,
) -> PinGridOutcome {
    if let Some(index) = pinned_grid_ids.iter().position(|id| id == agent_id) {
        pinned_grid_ids.remove(index);
        return PinGridOutcome::Unpinned;
    }
    if pinned_grid_ids.len() >= MAX_GRID_PINS {
        return PinGridOutcome::AtLimit;
    }
    pinned_grid_ids.push(agent_id.to_owned());
    PinGridOutcome::Pinned
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationalStopKind {
    Watcher,
    Subtree,
    SingleAgent,
}

pub fn operational_stop_kind(agent: Option<&v1::Agent>) -> OperationalStopKind {
    let Some(agent) = agent else {
        return OperationalStopKind::SingleAgent;
    };
    if agent.role_key == "watcher" {
        OperationalStopKind::Watcher
    } else if agent.role_key == "lead" || agent.role_key == "coordinator" || agent.child_count > 0 {
        OperationalStopKind::Subtree
    } else {
        OperationalStopKind::SingleAgent
    }
}

pub fn is_watcher_paused(agent: &v1::Agent) -> bool {
    matches!(
        AgentState::from_wire(agent.state),
        Some(AgentState::Queued | AgentState::Stopped)
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReceiptOutcome {
    Accepted,
    Completed,
    Rejected(String),
    Failed(String),
}

pub fn classify_receipt(label: &str, receipt: &v1::Receipt) -> ReceiptOutcome {
    match receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok())
    {
        Some(v1::ReceiptPhase::Accepted) => ReceiptOutcome::Accepted,
        Some(v1::ReceiptPhase::Completed) => ReceiptOutcome::Completed,
        Some(v1::ReceiptPhase::Rejected) => {
            ReceiptOutcome::Rejected(format_receipt_issue(label, receipt))
        }
        Some(v1::ReceiptPhase::Failed) => {
            ReceiptOutcome::Failed(format_receipt_issue(label, receipt))
        }
        None => ReceiptOutcome::Failed(format!("{label}: missing receipt phase")),
    }
}

/// The daemon writes what the owner should read as a sentence; everything else is a code such as `quota_exhausted`.
fn is_sentence(reason: &str) -> bool {
    reason.contains(' ') && reason.ends_with(['.', '!', '?'])
}

pub fn format_receipt_issue(label: &str, receipt: &v1::Receipt) -> String {
    let fallback = match receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok())
    {
        Some(v1::ReceiptPhase::Failed) => "failed",
        _ => "rejected",
    };
    let Some(issue) = receipt.issue.as_ref() else {
        return format!("{label}: {fallback}");
    };
    let code_text = match issue.code.and_then(|raw| v1::IssueCode::try_from(raw).ok()) {
        Some(v1::IssueCode::InvalidArgument) => "invalid argument",
        Some(v1::IssueCode::RevisionConflict) => "revision conflict",
        Some(v1::IssueCode::IdempotencyConflict) => "idempotency conflict",
        Some(v1::IssueCode::GateBlocked) => "blocked",
        Some(v1::IssueCode::PermissionDenied) => "permission denied",
        Some(v1::IssueCode::StaleTurn) => "stale turn — turn already advanced",
        Some(v1::IssueCode::Unsupported) => "unsupported by backend",
        Some(v1::IssueCode::SnapshotExpired) => "snapshot expired",
        Some(v1::IssueCode::NotFound) => "target not found",
        Some(v1::IssueCode::OwnershipUncertain) => "ownership uncertain",
        Some(v1::IssueCode::ProviderFailure) => "provider failure",
        Some(v1::IssueCode::SliceTooLarge) => "slice too large — split into 1-4 file lanes",
        Some(v1::IssueCode::PlanUnreviewed) => "plan not reviewed",
        None => fallback,
    };
    if let Some(reason) = issue
        .provider
        .as_ref()
        .map(|p| p.reason_code.as_str())
        .filter(|r| !r.is_empty())
    {
        if is_sentence(reason) {
            return reason.to_owned();
        }
        return format!("{label}: {code_text} ({reason})");
    }
    if let Some(count) = issue.blocker_count.filter(|&n| n > 0) {
        if let Some(kind) = issue
            .blockers
            .as_ref()
            .map(|r| r.kind.as_str())
            .filter(|k| !k.is_empty())
        {
            return format!("{label}: {code_text} ({kind}, {count})");
        }
        return format!("{label}: {code_text} ({count} blockers)");
    }
    if let Some(rev) = issue.current_revision {
        return format!("{label}: {code_text} (current rev {rev})");
    }
    format!("{label}: {code_text}")
}

/// Clears `thread_id`'s draft only if it still matches `submitted`, preserving newer edits and other threads.
pub fn clear_thread_draft_if_unchanged(
    store: &AkortStore,
    thread_id: &str,
    submitted: &str,
    coordinator_thread: Option<&str>,
    composer_draft: &mut String,
) -> bool {
    let is_coordinator = coordinator_thread == Some(thread_id);
    let current = if is_coordinator {
        composer_draft.clone()
    } else {
        store
            .snapshot()
            .drafts
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    };
    if current != submitted {
        return false;
    }
    store.set_draft(thread_id, "");
    if is_coordinator {
        composer_draft.clear();
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub fn apply_receipt_outcome(
    store: &AkortStore,
    label: &str,
    receipt: &v1::Receipt,
    submitted: Option<(&str, &str)>,
    coordinator_thread: Option<&str>,
    composer_draft: &mut String,
    last_error: &mut Option<String>,
    status_notice: &mut Option<String>,
) -> bool {
    match classify_receipt(label, receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
            *last_error = None;
            if let Some((thread_id, expected_draft)) = submitted {
                clear_thread_draft_if_unchanged(
                    store,
                    thread_id,
                    expected_draft,
                    coordinator_thread,
                    composer_draft,
                );
            }
            true
        }
        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
            *status_notice = None;
            *last_error = Some(message);
            false
        }
    }
}

fn open_named_thread_interests(
    store: &AkortStore,
    transcript_id: &str,
    queue_id: &str,
    mission_id: &str,
    thread_id: &str,
) {
    let target = v1::Target {
        mission_id: (!mission_id.is_empty()).then(|| mission_id.to_owned()),
        thread_id: Some(thread_id.to_owned()),
        ..Default::default()
    };
    for (interest_id, collection) in [
        (transcript_id, Collection::Transcript),
        (queue_id, Collection::Queue),
    ] {
        store.open_interest(InterestSpec {
            interest_id: interest_id.to_owned(),
            collection,
            target: target.clone(),
            filter: String::new(),
            page_size: 200,
        });
    }
}

pub fn open_thread_interest_pair(
    store: &AkortStore,
    prefix: &str,
    mission_id: &str,
    thread_id: &str,
) -> (String, String) {
    let transcript_id = format!("{prefix}-transcript");
    let queue_id = format!("{prefix}-queue");
    open_named_thread_interests(store, &transcript_id, &queue_id, mission_id, thread_id);
    (transcript_id, queue_id)
}

pub fn close_thread_interest_pair(store: &AkortStore, transcript_id: &str, queue_id: &str) {
    store.close_interest(transcript_id);
    store.close_interest(queue_id);
}

pub fn close_inline_interest_pair(
    store: &AkortStore,
    transcript_slot: &mut Option<String>,
    queue_slot: &mut Option<String>,
) {
    if let Some(id) = transcript_slot.take() {
        store.close_interest(&id);
    }
    if let Some(id) = queue_slot.take() {
        store.close_interest(&id);
    }
}

pub fn open_inline_interest_pair(
    store: &AkortStore,
    gen_counter: &mut u64,
    transcript_slot: &mut Option<String>,
    queue_slot: &mut Option<String>,
    mission_id: &str,
    thread_id: &str,
) -> (String, String) {
    close_inline_interest_pair(store, transcript_slot, queue_slot);
    *gen_counter += 1;
    let generation = *gen_counter;
    let transcript_id = format!("inline-transcript-{generation}");
    let queue_id = format!("inline-queue-{generation}");
    open_named_thread_interests(store, &transcript_id, &queue_id, mission_id, thread_id);
    *transcript_slot = Some(transcript_id.clone());
    *queue_slot = Some(queue_id.clone());
    (transcript_id, queue_id)
}

pub fn thread_interests_live(
    snapshot: &StoreSnapshot,
    transcript_id: &str,
    queue_id: &str,
) -> bool {
    let live = |id: &str| {
        snapshot
            .interest(id)
            .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
    };
    live(transcript_id) && live(queue_id)
}

pub fn build_command_meta(
    store: &AkortStore,
    target: v1::Target,
    expected_revision: u64,
) -> v1::CommandMeta {
    v1::CommandMeta {
        client_request_id: String::new(),
        target: Some(target),
        expected_revision,
        device_id: store.scope().device_id.clone(),
    }
}

pub fn build_agent_target(store: &AkortStore, target: &AgentTarget) -> v1::Target {
    v1::Target {
        environment_id: store.scope().environment_id.clone(),
        mission_id: (!target.mission_id.is_empty()).then(|| target.mission_id.clone()),
        thread_id: (!target.thread_id.is_empty()).then(|| target.thread_id.clone()),
        entity_id: Some(target.agent_id.clone()),
        ..Default::default()
    }
}

pub fn build_stop_subtree_request(
    store: &AkortStore,
    target: &AgentTarget,
    agent_ref: Option<v1::Ref>,
) -> v1::StopSubtreeRequest {
    let scope_ref = agent_ref.unwrap_or_else(|| v1::Ref {
        kind: "agent".to_owned(),
        id: target.agent_id.clone(),
        revision: 0,
        environment_id: store.scope().environment_id.clone(),
    });
    v1::StopSubtreeRequest {
        meta: Some(build_command_meta(
            store,
            build_agent_target(store, target),
            0,
        )),
        scope_ref: Some(scope_ref),
    }
}

pub fn build_restart_agent_request(
    store: &AkortStore,
    target: &AgentTarget,
) -> v1::RestartAgentRequest {
    v1::RestartAgentRequest {
        meta: Some(build_command_meta(
            store,
            build_agent_target(store, target),
            0,
        )),
        context_policy: Some(v1::ContextPolicy::Fresh as i32),
    }
}

pub fn set_watcher_enabled_rpc(
    store: &AkortStore,
    target: &AgentTarget,
    enabled: bool,
) -> Rpc<v1::Receipt> {
    let store = store.clone();
    let target = target.clone();
    let action = if enabled {
        v1::WatcherAction::Enable
    } else {
        v1::WatcherAction::Disable
    };
    Box::pin(async move {
        let env_id = store.scope().environment_id.clone();
        let list_target = v1::Target {
            environment_id: env_id.clone(),
            mission_id: (!target.mission_id.is_empty()).then(|| target.mission_id.clone()),
            ..Default::default()
        };
        let watchers = store
            .client()
            .list_watchers(v1::ListWatchersRequest {
                window: Some(v1::Window {
                    target: Some(list_target),
                    ..Default::default()
                }),
            })
            .await?;
        let rule_ref = watchers
            .rows
            .into_iter()
            .find(|w| w.root_id == target.agent_id)
            .and_then(|w| w.rule_ref)
            .unwrap_or_else(|| v1::Ref {
                kind: "watch_rule".to_owned(),
                id: target.agent_id.clone(),
                revision: 0,
                environment_id: env_id,
            });
        let request = v1::SetWatcherRequest {
            meta: Some(build_command_meta(
                &store,
                build_agent_target(&store, &target),
                0,
            )),
            rule_ref: Some(rule_ref),
            action: Some(action as i32),
        };
        store.submit(Command::SetWatcher(request)).await
    })
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_active_popout_key(
    settings_open: bool,
    management_open: bool,
    inline_agent: Option<&AgentTarget>,
    active_tab: PanelTab,
    active_mission_id: &str,
    selected_agent_id: Option<&str>,
    selected_agent_mission_id: Option<&str>,
    selected_pr_id: &str,
) -> Option<WindowKey> {
    if settings_open || management_open {
        return None;
    }
    if let Some(target) = inline_agent {
        return Some(target.popout_key());
    }
    match active_tab {
        PanelTab::Tree => {
            if let Some(agent_id) = selected_agent_id {
                let mission_id = selected_agent_mission_id.unwrap_or(active_mission_id);
                Some(WindowKey::agent(mission_id, agent_id))
            } else {
                Some(WindowKey::tree(active_mission_id))
            }
        }
        PanelTab::Grid => Some(WindowKey::grid(active_mission_id)),
        PanelTab::Plan => Some(WindowKey::plan(active_mission_id)),
        PanelTab::Prs => Some(WindowKey::prs(active_mission_id, selected_pr_id)),
        PanelTab::NeedsYou | PanelTab::Details => None,
    }
}

fn ref_id(r: &Option<v1::Ref>) -> &str {
    r.as_ref().map_or("", |r| r.id.as_str())
}

pub fn sorted_account_sources(snapshot: &StoreSnapshot) -> Vec<&v1::AccountSource> {
    let mut sources: Vec<&v1::AccountSource> = snapshot.account_sources.values().collect();
    sources.sort_by(|a, b| {
        (a.harness_key.as_str(), a.priority, ref_id(&a.r#ref)).cmp(&(
            b.harness_key.as_str(),
            b.priority,
            ref_id(&b.r#ref),
        ))
    });
    sources
}

pub fn sorted_model_approval_policies(snapshot: &StoreSnapshot) -> Vec<&v1::ModelApprovalPolicy> {
    let mut policies: Vec<&v1::ModelApprovalPolicy> =
        snapshot.model_approval_policies.values().collect();
    policies.sort_by(|a, b| (&a.role_key, &a.model_key).cmp(&(&b.role_key, &b.model_key)));
    policies
}

pub fn sorted_thread_read_grants(snapshot: &StoreSnapshot) -> Vec<&v1::ThreadReadGrant> {
    let mut grants: Vec<&v1::ThreadReadGrant> = snapshot.thread_read_grants.values().collect();
    grants.sort_by(|a, b| (&a.thread_id, ref_id(&a.r#ref)).cmp(&(&b.thread_id, ref_id(&b.r#ref))));
    grants
}

pub fn sorted_import_manifests(snapshot: &StoreSnapshot) -> Vec<&v1::ImportManifest> {
    let mut manifests: Vec<&v1::ImportManifest> = snapshot.import_manifests.values().collect();
    manifests.sort_by(|a, b| ref_id(&a.r#ref).cmp(ref_id(&b.r#ref)));
    manifests
}

pub fn transcript_attachments_for_thread<'a>(
    snapshot: &'a StoreSnapshot,
    thread_id: &str,
) -> Vec<(&'a v1::TranscriptItem, &'a v1::Attachment)> {
    snapshot
        .thread_transcript(thread_id)
        .into_iter()
        .flat_map(|item| item.attachments.iter().map(move |a| (item, a)))
        .collect()
}

/// Mission owning `node_id`: its design gate, lane gate, owner agent, design artifact plan, else `fallback_mission_id`.
pub fn design_node_mission_id(
    snapshot: &StoreSnapshot,
    node_id: &str,
    fallback_mission_id: &str,
) -> Option<String> {
    let gate_mission = |target: Option<&v1::Target>| {
        target
            .and_then(|t| t.mission_id.clone())
            .filter(|m| !m.is_empty())
    };
    gate_mission(
        snapshot
            .design_gate(node_id)
            .and_then(|g| g.target.as_ref()),
    )
    .or_else(|| {
        gate_mission(
            snapshot
                .lane_gates
                .get(node_id)
                .and_then(|g| g.target.as_ref()),
        )
    })
    .or_else(|| {
        snapshot
            .plan_nodes
            .get(node_id)
            .filter(|n| !n.owner.is_empty())
            .and_then(|n| snapshot.agent_mission(&n.owner))
    })
    .or_else(|| {
        snapshot
            .design_artifacts_for_node(node_id)
            .last()
            .map(|a| a.plan_id.clone())
            .filter(|m| !m.is_empty())
    })
    .or_else(|| (!fallback_mission_id.is_empty()).then(|| fallback_mission_id.to_owned()))
}

pub fn build_design_artifact_target(
    snapshot: &StoreSnapshot,
    environment_id: &str,
    fallback_mission_id: &str,
    node_id: &str,
) -> v1::Target {
    v1::Target {
        environment_id: environment_id.to_owned(),
        mission_id: design_node_mission_id(snapshot, node_id, fallback_mission_id),
        node_id: Some(node_id.to_owned()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests;
