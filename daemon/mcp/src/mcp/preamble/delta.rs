use super::*;

pub(super) enum ClassifiedDelta {
    Critical(String),
    Normal(String),
}

fn format_line(cursor: u64, tag: &str, detail: &str) -> String {
    format_line_capped(cursor, tag, detail, MAX_EVENT_LINE_BYTES)
}

fn format_line_capped(cursor: u64, tag: &str, detail: &str, max_bytes: usize) -> String {
    let prefix = format!("- #{cursor} [{tag}] ");
    let avail = max_bytes.saturating_sub(prefix.len());
    let clipped = truncate_utf8(detail, avail);
    format!("{prefix}{clipped}")
}

fn scope_matches_mission(scope: &EventScope, mission_id: &str) -> bool {
    scope.mission_id.as_deref() == Some(mission_id)
}

fn file_lock_relevant(
    state: &DaemonState,
    ctx: &AgentDeltaContext,
    scope: &EventScope,
    lock_key: &str,
) -> bool {
    if scope_matches_mission(scope, &ctx.mission_id) {
        return true;
    }
    if let Some(lock) = state.get::<v1::FileLock>(lock_key) {
        return authz::canonical_node_mission(state, &lock.holder_lane_id)
            == Some(ctx.mission_id.as_str());
    }
    if let Some((repo_id, _)) = lock_key.split_once(':') {
        return ctx.mission_repos.is_empty() || ctx.mission_repos.contains(repo_id);
    }
    false
}

pub(super) fn classify_event(
    state: &DaemonState,
    ctx: &AgentDeltaContext,
    cursor: u64,
    event: &v1::Event,
    scope: &EventScope,
) -> Option<ClassifiedDelta> {
    let change = event.change.as_ref()?;
    match change {
        Change::Mission(mission) => {
            if ref_id(&mission.r#ref) != ctx.mission_id {
                return None;
            }
            let phase = mission
                .pause_phase
                .and_then(|raw| v1::PausePhase::try_from(raw).ok())
                .unwrap_or(v1::PausePhase::Live);
            if matches!(phase, v1::PausePhase::PausePending | v1::PausePhase::Paused)
                || mission.archived
            {
                let label = if mission.archived {
                    "archived"
                } else if phase == v1::PausePhase::Paused {
                    "paused"
                } else {
                    "pause_pending"
                };
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "Pause",
                    &format!("mission {} -> {label}", ctx.mission_id),
                )))
            } else {
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Mission",
                    &format!("mission {} phase={phase:?}", ctx.mission_id),
                )))
            }
        }
        Change::Agent(agent) => {
            let aid = ref_id(&agent.r#ref);
            let same_mission = authz::canonical_agent_mission(state, &aid)
                == Some(ctx.mission_id.as_str())
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            let in_scope = aid == ctx.agent_id
                || agent.parent_id.as_deref() == Some(ctx.agent_id.as_str())
                || ctx.role == CanonicalRole::Root
                || authz::is_same_or_descendant(state, &ctx.agent_id, &aid);
            if !in_scope {
                return None;
            }
            let st = agent
                .state
                .and_then(|raw| v1::AgentState::try_from(raw).ok());
            match st {
                Some(v1::AgentState::Stopped | v1::AgentState::Failed) => {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "Stop",
                        &format!("agent {aid} state={st:?}"),
                    )))
                }
                Some(v1::AgentState::NeedsYou) => Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "OwnerDecision",
                    &format!("agent {aid} requires owner attention"),
                ))),
                _ => Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Agent",
                    &format!("agent {aid} state={st:?}"),
                ))),
            }
        }
        Change::Pin(pin) => {
            if pin.agent_id != ctx.agent_id {
                return None;
            }
            let route = pin
                .route
                .as_ref()
                .map(|r| format!("{}/{}", r.harness_key, r.model_key))
                .unwrap_or_else(|| "unknown".into());
            Some(ClassifiedDelta::Critical(format_line(
                cursor,
                "RouteSwitch",
                &format!(
                    "pin gen={} route={route} account={}",
                    pin.generation, pin.account_key
                ),
            )))
        }
        Change::RouteEvent(re) => {
            if re.agent_id != ctx.agent_id {
                return None;
            }
            let kind = re
                .kind
                .and_then(|raw| v1::RouteEventKind::try_from(raw).ok());
            let detail = format!(
                "route {:?} gen={} to={} reason={}",
                kind, re.pin_generation, re.to_account_key, re.reason_code
            );
            match kind {
                Some(
                    v1::RouteEventKind::Rollover
                    | v1::RouteEventKind::Failback
                    | v1::RouteEventKind::ManualSwitch
                    | v1::RouteEventKind::Stopped
                    | v1::RouteEventKind::Released,
                ) => Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "RouteSwitch",
                    &detail,
                ))),
                _ => Some(ClassifiedDelta::Normal(format_line(
                    cursor, "Route", &detail,
                ))),
            }
        }
        Change::TranscriptItem(item) => {
            if item.thread_id != ctx.thread_id {
                return None;
            }
            match item.body.as_ref()? {
                v1::transcript_item::Body::Handoff(h) => {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "RouteSwitch",
                        &format!(
                            "handoff pin_gen={} {}->{}",
                            h.pin_generation, h.from_account_key, h.to_account_key
                        ),
                    )))
                }
                v1::transcript_item::Body::Approval(a) => {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "OwnerDecision",
                        &format!("approval {}: {}", a.request_id, a.summary),
                    )))
                }
                v1::transcript_item::Body::Marker(m)
                    if m.label.starts_with(ROTATION_SEED_LABEL_PREFIX) =>
                {
                    Some(ClassifiedDelta::Critical(rotation::seed_line(state, item)?))
                }
                v1::transcript_item::Body::Marker(m)
                    if m.marker_id.starts_with(ADVISORY_MARKER_PREFIX) =>
                {
                    Some(ClassifiedDelta::Normal(format_line_capped(
                        cursor,
                        "Advisory",
                        &m.label,
                        MAX_ADVISORY_LINE_BYTES,
                    )))
                }
                v1::transcript_item::Body::Marker(m) => Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Marker",
                    &format!("marker {}: {}", m.marker_id, m.label),
                ))),
                _ => None,
            }
        }
        Change::OwnerRequest(req) => {
            let same_mission = req.source_id == ctx.agent_id
                || req.source_mission_id.as_deref() == Some(ctx.mission_id.as_str())
                || authz::canonical_agent_mission(state, &req.source_id)
                    == Some(ctx.mission_id.as_str())
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            let visible = req.source_id == ctx.agent_id
                || ctx.role == CanonicalRole::Root
                || authz::is_same_or_descendant(state, &ctx.agent_id, &req.source_id);
            if !visible {
                return None;
            }
            let req_id = ref_id(&req.r#ref);
            if req.resolution.is_some() {
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "OwnerDecision",
                    &format!("request {req_id} resolved for {}", req.source_id),
                )))
            } else if req.blocking {
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "OwnerDecision",
                    &format!("blocking request {req_id} from {}", req.source_id),
                )))
            } else {
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Request",
                    &format!("request {req_id} from {}", req.source_id),
                )))
            }
        }
        Change::Finding(finding) => {
            let same_mission = authz::canonical_node_mission(state, &finding.lane_id)
                == Some(ctx.mission_id.as_str())
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            let fid = ref_id(&finding.r#ref);
            let sev = finding
                .severity
                .and_then(|raw| v1::Severity::try_from(raw).ok());
            let fstate = finding
                .state
                .and_then(|raw| v1::FindingState::try_from(raw).ok());
            let disp = finding
                .disposition
                .and_then(|raw| v1::TriageDisposition::try_from(raw).ok());
            let is_blocking = matches!(sev, Some(v1::Severity::P0 | v1::Severity::P1))
                && matches!(
                    fstate,
                    Some(v1::FindingState::Open | v1::FindingState::Assigned) | None
                );
            let is_fix_now = disp == Some(v1::TriageDisposition::FixNow);
            let detail = format!("{} lane={} {}", fid, finding.lane_id, finding.summary);
            if is_blocking || is_fix_now {
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "BlockingFinding",
                    &detail,
                )))
            } else {
                Some(ClassifiedDelta::Normal(format_line(
                    cursor, "Finding", &detail,
                )))
            }
        }
        Change::Wave(wave) => {
            let visible = wave.parent_id == ctx.agent_id
                || (ctx.role == CanonicalRole::Root
                    && scope_matches_mission(scope, &ctx.mission_id));
            if !visible {
                return None;
            }
            let wid = ref_id(&wave.r#ref);
            if wave.wake_receipt.is_some() {
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "WaveWake",
                    &format!(
                        "wave {wid} gen={} finished={}/{}",
                        wave.generation, wave.finished_count, wave.required_count
                    ),
                )))
            } else {
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Wave",
                    &format!(
                        "wave {wid} gen={} {}/{} sealed={}",
                        wave.generation, wave.finished_count, wave.required_count, wave.sealed
                    ),
                )))
            }
        }
        Change::PlanNode(node) => {
            let same_mission = authz::canonical_node_mission(state, &node.id)
                == Some(ctx.mission_id.as_str())
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            Some(ClassifiedDelta::Normal(format_line(
                cursor,
                "PlanNode",
                &format!("{} rev={} owner={}", node.id, node.revision, node.owner),
            )))
        }
        Change::Edge(edge) => {
            let same_mission = scope_matches_mission(scope, &ctx.mission_id)
                || authz::canonical_node_mission(state, &edge.dependent_id)
                    == Some(ctx.mission_id.as_str());
            if !same_mission {
                return None;
            }
            Some(ClassifiedDelta::Normal(format_line(
                cursor,
                "Edge",
                &format!("{} -> {}", edge.prerequisite_id, edge.dependent_id),
            )))
        }
        Change::PullRequest(pr) => {
            let same_mission = (!pr.lane_id.is_empty()
                && authz::canonical_node_mission(state, &pr.lane_id)
                    == Some(ctx.mission_id.as_str()))
                || scope_matches_mission(scope, &ctx.mission_id);
            if !same_mission {
                return None;
            }
            Some(ClassifiedDelta::Normal(format_line(
                cursor,
                "PullRequest",
                &format!("pr #{} lane={} sha={}", pr.number, pr.lane_id, pr.head_sha),
            )))
        }
        Change::Deleted(r) => match r.kind.as_str() {
            "file_locks" => {
                if !file_lock_relevant(state, ctx, scope, &r.id) {
                    return None;
                }
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "FileLockRevoke",
                    &format!("lock released/revoked: {}", r.id),
                )))
            }
            "devices" | "agent_tokens" => {
                let affects_self = r.id == ctx.device_id
                    || r.id == ctx.agent_id
                    || scope.entities.contains(&ctx.agent_id);
                if !affects_self {
                    return None;
                }
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "Revoke",
                    &format!("credential revoked: {} {}", r.kind, r.id),
                )))
            }
            "leases" => {
                let affects_self = scope
                    .entities
                    .iter()
                    .any(|e| e == &ctx.agent_id || ctx.owned_lanes.contains(e));
                if !affects_self {
                    return None;
                }
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "Revoke",
                    &format!("lease revoked: {}", r.id),
                )))
            }
            "plan_nodes" | "edges" | "findings" | "todos" | "waves" => {
                if !scope_matches_mission(scope, &ctx.mission_id) {
                    return None;
                }
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    "Deleted",
                    &format!("{} {}", r.kind, r.id),
                )))
            }
            _ => None,
        },
        Change::Invalidated(r) => match r.kind.as_str() {
            "file_locks" => {
                if !file_lock_relevant(state, ctx, scope, &r.id) {
                    return None;
                }
                let holder = state
                    .get::<v1::FileLock>(&r.id)
                    .map(|l| l.holder_lane_id.as_str())
                    .unwrap_or("unknown");
                Some(ClassifiedDelta::Critical(format_line(
                    cursor,
                    "FileLock",
                    &format!("lock updated: {} holder={holder}", r.id),
                )))
            }
            "devices" => {
                if r.id != ctx.device_id {
                    return None;
                }
                if state.get::<v1::Device>(&r.id).is_some_and(|d| d.revoked) {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "Revoke",
                        &format!("device {} revoked", r.id),
                    )))
                } else {
                    None
                }
            }
            "leases" => {
                let lease = state.get::<v1::Lease>(&r.id)?;
                let mine =
                    lease.holder_id == ctx.agent_id || ctx.owned_lanes.contains(&lease.holder_id);
                if !mine {
                    return None;
                }
                if lease.state == Some(v1::LeaseState::Revoking as i32) {
                    Some(ClassifiedDelta::Critical(format_line(
                        cursor,
                        "Revoke",
                        &format!("lease {} ({}) revoking", r.id, lease.resource_key),
                    )))
                } else {
                    Some(ClassifiedDelta::Normal(format_line(
                        cursor,
                        "Lease",
                        &format!(
                            "lease {} ({}) fence={}",
                            r.id, lease.resource_key, lease.fence
                        ),
                    )))
                }
            }
            "todos" | "stages" | "stage_checks" | "contracts" => {
                if !scope_matches_mission(scope, &ctx.mission_id) {
                    return None;
                }
                Some(ClassifiedDelta::Normal(format_line(
                    cursor,
                    r.kind.as_str(),
                    &format!("updated {}", r.id),
                )))
            }
            _ => None,
        },
        Change::QueueItem(_)
        | Change::Receipt(_)
        | Change::Account(_)
        | Change::QuotaWindow(_)
        | Change::Environment(_)
        | Change::ConnectionRoute(_)
        | Change::RecoveryBatch(_)
        | Change::RecoveryLead(_)
        | Change::ScheduledTask(_)
        | Change::Project(_)
        | Change::Activity(_) => None,
    }
}
