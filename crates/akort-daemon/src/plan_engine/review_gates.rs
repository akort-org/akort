//! Review verdicts, finding triage, lane blockers and the triage/landing gates.

use std::cmp::Reverse;

use akort_proto::v1;
use akort_proto::v1::{CheckStatus, CodeKind, IssueCode, PlanNodeKind, TriageDisposition, Verdict};
use prost::Message;
use rusqlite::{Connection, OptionalExtension};

use super::pipelining::command::TipAdmission;
use super::pipelining::{gate, hooks, launch};
use super::{add_edge, add_node, check_evidence_ref, live_node, node_target, put_node};
use super::{contracts, scope};
use crate::error::{
    DaemonError, GuardrailKind, Rejection, gate_blocked, invalid, issue, not_found,
    revision_conflict,
};
use crate::mission::{bump, control, enum_field, expect_revision, required, revision, target};
use crate::staging::read_sealed;
use crate::state::{Attestation, DaemonState, ReviewBinding, ref_id};
use crate::storage::{self, Accepted, Decision, Tx};
use crate::telemetry;

pub const UNTRIAGED: &str = "untriaged_follow_up";
pub use crate::mission::control::STAGE_CHECK_UNMET;
pub const FIX_NOW_UNRESOLVED: &str = "fix_now_unresolved";
pub const FIX_NOW_REREVIEW_REQUIRED: &str = "fix_now_rereview_required";
pub const USE_LAND_LANE: &str = "use_land_lane";
pub const BLOCKING_FINDING_OPEN: &str = "blocking_finding_open";
pub const REVIEW_MISSING_OR_STALE: &str = "review_missing_or_stale";
pub const VERIFICATION_MISSING: &str = "verification_missing";
pub const CI_EVIDENCE_MISSING: &str = "ci_evidence_missing";
pub const WAITING_ON_CROSS_FAMILY_QUOTA: &str = "waiting_on_cross_family_quota";
pub const REVIEW_ROUND_CAP: &str = "review_round_cap";
pub const EXCLUSIVE_RESOURCE_LEASE_REQUIRED: &str = "exclusive_resource_lease_required";

fn mission_of_node(state: &DaemonState, node_id: &str) -> String {
    state
        .internal
        .nodes
        .get(node_id)
        .map(|meta| meta.mission_id.clone())
        .unwrap_or_default()
}

pub(super) fn decide_error(error: DaemonError) -> Rejection {
    match error {
        DaemonError::Rejected(rejection) => rejection,
        _ => issue(IssueCode::Unsupported),
    }
}

/// Bound review subject of a reviewer: `(node_id, spec)`.
pub(crate) fn binding_subject(binding: &ReviewBinding) -> (&str, bool) {
    if binding.plan_id.is_empty() {
        (binding.lane_id.as_str(), false)
    } else {
        (binding.plan_id.as_str(), true)
    }
}

pub(crate) fn review_submit(tx: &mut Tx, request: &v1::ReviewSubmitRequest) -> Decision {
    let consumer = target(&request.meta)?.clone();
    let lane_id = node_target(&request.meta)?;
    let mut node = live_node(tx, &lane_id)?;
    let lane_mission = tx
        .internal_ref()
        .nodes
        .get(&lane_id)
        .map(|meta| meta.mission_id.clone())
        .filter(|m| !m.is_empty());
    expect_revision(&request.meta, node.revision)?;
    if request.review_generation != node.review_generation {
        return Err(revision_conflict(node.review_generation));
    }
    if request.reviewed_sha.is_empty() || request.review_slot_id.is_empty() {
        return Err(invalid());
    }
    let binding = check_submit_binding(tx, &node, request)?;
    let verdict = request.verdict.clone().ok_or_else(invalid)?;
    let decision: Verdict = enum_field("verdict.verdict", verdict.verdict)?;
    let mut blocking_findings = verdict.blocking_findings;
    let mut follow_ups = verdict.follow_ups;
    if let Some(batch_ref) = &verdict.batch_ref {
        let bytes = read_sealed(tx, batch_ref, v1::StagePurpose::ReviewVerdict, &consumer)?;
        let sealed = v1::ReviewVerdict::decode(bytes.as_slice()).map_err(|_| invalid())?;
        if sealed.batch_ref.is_some() {
            return Err(invalid());
        }
        blocking_findings.extend(sealed.blocking_findings);
        follow_ups.extend(sealed.follow_ups);
    }
    if decision == Verdict::Approve && !blocking_findings.is_empty() {
        return Err(invalid());
    }
    let check_affected_mission = |tx: &Tx, affected_id: &str| -> Result<(), Rejection> {
        live_node(tx, affected_id)?;
        let affected_mission = tx
            .internal_ref()
            .nodes
            .get(affected_id)
            .map(|meta| meta.mission_id.as_str())
            .filter(|m| !m.is_empty());
        if lane_mission.as_deref().is_some() && affected_mission != lane_mission.as_deref() {
            return Err(issue(IssueCode::PermissionDenied));
        }
        Ok(())
    };
    for finding in &blocking_findings {
        let _: v1::Severity = enum_field("blocking_findings.severity", finding.severity)?;
        if finding.summary.trim().is_empty() {
            return Err(invalid());
        }
        check_affected_mission(tx, &finding.affected_node_id)?;
        check_evidence_ref(tx, finding.evidence_ref.as_ref())?;
    }
    for follow_up in &follow_ups {
        let _: v1::FollowUpKind = enum_field("follow_ups.kind", follow_up.kind)?;
        if follow_up.summary.trim().is_empty() {
            return Err(invalid());
        }
        check_affected_mission(tx, &follow_up.affected_node_id)?;
        check_evidence_ref(tx, follow_up.evidence_ref.as_ref())?;
    }
    // Only bound reviewer submits spend the round budget; an exempt Owner submit records a review without one.
    let round = match &binding {
        Some(_) => admit_review_round(tx, &node)?,
        None => seed_review_rounds(tx, &node).saturating_add(1),
    };
    let baseline_review_id = (round > 1 && node.review_count > 0)
        .then(|| format!("review-{lane_id}-{}", node.review_count));
    node.review_count += 1;
    let review_id = format!("review-{lane_id}-{}", node.review_count);
    if binding.is_some() {
        let actor = tx.actor.to_owned();
        if let Some(bound) = tx
            .internal()
            .agents
            .get_mut(&actor)
            .and_then(|meta| meta.review_binding.as_mut())
        {
            bound.admitted_review_id = Some(review_id.clone());
        }
    }
    node.reviewed_sha = Some(request.reviewed_sha.clone());
    node.verdict = Some(decision as i32);
    node.review_slot_id = Some(request.review_slot_id.clone());
    let review_generation = node.review_generation;
    let rev = put_node(tx, node);
    if decision == Verdict::Approve {
        record_approval(tx, &lane_id, review_generation);
    }
    let materialize = |tx: &mut Tx,
                       lane: &str,
                       kind: Option<i32>,
                       severity: Option<i32>,
                       summary: &str,
                       evidence: Option<v1::Ref>,
                       code_kind: Option<i32>,
                       silent_false_pass: bool,
                       anchors: &[String]| {
        let id = tx.next_id("finding");
        let finding = v1::Finding {
            r#ref: Some(tx.make_ref("findings", &id, 1)),
            lane_id: lane.to_owned(),
            review_id: review_id.clone(),
            reviewed_sha: request.reviewed_sha.clone(),
            kind,
            summary: summary.to_owned(),
            evidence_ref: evidence,
            severity,
            state: Some(v1::FindingState::Open as i32),
            disposition: None,
            source_lane_id: lane_id.clone(),
            code_kind,
            silent_false_pass,
            anchors: anchors.to_vec(),
            ..Default::default()
        };
        tx.put(finding);
    };
    for finding in &blocking_findings {
        materialize(
            tx,
            &finding.affected_node_id,
            None,
            finding.severity,
            &finding.summary,
            finding.evidence_ref.clone(),
            finding.code_kind,
            finding.silent_false_pass,
            &finding.anchors,
        );
    }
    for follow_up in &follow_ups {
        materialize(
            tx,
            &follow_up.affected_node_id,
            follow_up.kind,
            None,
            &follow_up.summary,
            follow_up.evidence_ref.clone(),
            follow_up.code_kind,
            follow_up.silent_false_pass,
            &follow_up.anchors,
        );
    }
    let spec = binding.as_ref().is_some_and(|b| binding_subject(b).1);
    let review_kind = match (spec, round > 1) {
        (true, false) => telemetry::ReviewKind::SpecInitial,
        (true, true) => telemetry::ReviewKind::SpecDelta,
        (false, false) => telemetry::ReviewKind::CodeInitial,
        (false, true) => telemetry::ReviewKind::CodeRereview,
    };
    let record = telemetry::ReviewRecord {
        review_id: review_id.clone(),
        mission_id: lane_mission.clone().unwrap_or_default(),
        plan_id: spec.then(|| lane_id.clone()),
        plan_node_id: (!spec).then(|| lane_id.clone()),
        review_kind,
        review_slot_id: Some(request.review_slot_id.clone()),
        slot_use_ordinal: round,
        reviewer_agent_id: tx.actor.to_owned(),
        verdict: decision,
        blocking_count: blocking_findings.len() as u64,
        followup_count: follow_ups.len() as u64,
        changed_files_count: None,
        review_input_tokens: 0,
        review_cost_micros: None,
        baseline_review_id,
        fix_round_cost_micros: None,
    };
    telemetry::record_review(tx, &record)?;
    let result = Some(tx.make_ref("reviews", &review_id, rev));
    Ok(Accepted::completed(rev, result))
}

/// Why a submit does not match its reviewer's binding.
pub(crate) enum BindingMismatch {
    /// Another subject, slot, round or (code review) head: never this reviewer's to submit.
    Subject,
    /// The bound subject moved on; carries the node's current revision of the moved counter.
    Stale(u64),
}

/// The one binding check behind ReviewSubmit authz and decide. A spec (`plan_id`) binding skips
/// `head_sha` and `review_generation`; both kinds compare `structural_revision`. The Owner is exempt (callers skip it).
pub(crate) fn binding_matches(
    binding: &ReviewBinding,
    request: &v1::ReviewSubmitRequest,
    node: &v1::PlanNode,
) -> Result<(), BindingMismatch> {
    let (subject, spec) = binding_subject(binding);
    if subject.is_empty()
        || subject != node.id
        || binding.review_slot_id != request.review_slot_id
        || binding.round != request.review_round
        || (!spec && binding.head_sha != request.reviewed_sha)
    {
        return Err(BindingMismatch::Subject);
    }
    if !spec && binding.review_generation != node.review_generation {
        return Err(BindingMismatch::Stale(node.review_generation));
    }
    if binding.structural_revision != node.structural_revision {
        return Err(BindingMismatch::Stale(node.structural_revision));
    }
    Ok(())
}

pub const REVIEW_ROUND_ALREADY_ADMITTED: &str = "review_round_already_admitted";

/// Bound reviewers submit only what `binding_matches` admits, once per binding; the Owner (no Agent row) is exempt.
fn check_submit_binding(
    tx: &Tx,
    node: &v1::PlanNode,
    request: &v1::ReviewSubmitRequest,
) -> Result<Option<ReviewBinding>, Rejection> {
    // Tx carries no actor kind: authz denies paired devices ReviewSubmit and fences agents on their row,
    // so a caller without an Agent row here is the authenticated Owner. An agent-device caller fails closed.
    if tx.get::<v1::Agent>(tx.actor).is_none() {
        if tx.device == crate::authz::agent_device_id(tx.actor) {
            return Err(issue(IssueCode::PermissionDenied));
        }
        return Ok(None);
    }
    let binding = tx
        .internal_ref()
        .agents
        .get(tx.actor)
        .and_then(|meta| meta.review_binding.clone())
        .ok_or_else(|| issue(IssueCode::PermissionDenied))?;
    match binding_matches(&binding, request, node) {
        Ok(()) => {}
        Err(BindingMismatch::Subject) => return Err(issue(IssueCode::PermissionDenied)),
        Err(BindingMismatch::Stale(current)) => return Err(revision_conflict(current)),
    }
    if let Some(admitted) = &binding.admitted_review_id {
        return Err(revision_conflict(node.revision).with_winner(v1::Ref {
            kind: REVIEW_ROUND_ALREADY_ADMITTED.to_owned(),
            id: admitted.clone(),
            revision: 0,
            environment_id: tx.env.to_owned(),
        }));
    }
    Ok(Some(binding))
}

/// Rounds already spent on the node, seeding a node that predates `review_rounds` from its review history once.
fn seed_review_rounds(tx: &mut Tx, node: &v1::PlanNode) -> u32 {
    let mut meta = tx.internal().nodes.entry(node.id.clone()).or_default();
    if !meta.review_rounds_seeded {
        meta.review_rounds_seeded = true;
        let history = u32::try_from(node.review_count).unwrap_or(u32::MAX);
        meta.review_rounds = meta.review_rounds.max(history);
    }
    meta.review_rounds
}

/// Rounds 1 and 2 are free; a later round needs an open explicitly-PRODUCTION P0/P1 on the node and a one-shot override.
fn admit_review_round(tx: &mut Tx, node: &v1::PlanNode) -> Result<u32, Rejection> {
    let node_id = node.id.as_str();
    let round = seed_review_rounds(tx, node).saturating_add(1);
    if round >= 3 {
        let production_blocker = tx.state().tables.findings.values().any(|finding| {
            concerns(finding, node_id)
                && is_blocking(finding)
                && finding.code_kind == Some(CodeKind::Production as i32)
        });
        let overridden = tx
            .internal_ref()
            .nodes
            .get(node_id)
            .is_some_and(|meta| meta.review_round_override.is_some());
        if !production_blocker || !overridden {
            return Err(gate_blocked(tx.make_ref(REVIEW_ROUND_CAP, node_id, 0), 1));
        }
    }
    let mut entry = tx.internal().nodes.entry(node_id.to_owned()).or_default();
    entry.review_rounds = round;
    if round >= 3 {
        entry.review_round_override = None;
    }
    Ok(round)
}

/// `RewriteVsPatch` trigger available from node state: a third or later review round.
pub fn rewrite_vs_patch_due(state: &DaemonState, node_id: &str) -> bool {
    state
        .internal
        .nodes
        .get(node_id)
        .is_some_and(|meta| meta.review_rounds >= 3)
}

fn disposition(finding: &v1::Finding) -> Option<TriageDisposition> {
    finding
        .disposition
        .and_then(|raw| TriageDisposition::try_from(raw).ok())
}

pub(super) fn finding_state(finding: &v1::Finding) -> Option<v1::FindingState> {
    finding
        .state
        .and_then(|raw| v1::FindingState::try_from(raw).ok())
}

/// A finding concerns the node it affects (`lane_id`) and the node whose review raised it (`source_lane_id`).
fn concerns(finding: &v1::Finding, node_id: &str) -> bool {
    finding.lane_id == node_id || finding.source_lane_id == node_id
}

fn is_production(finding: &v1::Finding) -> bool {
    matches!(
        finding
            .code_kind
            .and_then(|raw| CodeKind::try_from(raw).ok()),
        None | Some(CodeKind::Unspecified | CodeKind::Production)
    )
}

/// Open P0/P1 on production code, or on a test harness that silently false-passes.
pub fn is_blocking(finding: &v1::Finding) -> bool {
    let severe = matches!(
        finding
            .severity
            .and_then(|raw| v1::Severity::try_from(raw).ok()),
        Some(v1::Severity::P0 | v1::Severity::P1)
    );
    let open = matches!(
        finding_state(finding),
        Some(v1::FindingState::Open | v1::FindingState::Assigned)
    );
    let counts = is_production(finding)
        || (finding.code_kind == Some(CodeKind::TestHarness as i32) && finding.silent_false_pass);
    severe && open && counts
}

pub(crate) fn triage_finding(tx: &mut Tx, request: &v1::TriageFindingRequest) -> Decision {
    let tgt = target(&request.meta)?;
    let finding_id = required(tgt.entity_id.as_ref())?;
    let mut finding = tx
        .get::<v1::Finding>(&finding_id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && !concerns(&finding, nid))
    {
        return Err(invalid());
    }
    expect_revision(&request.meta, revision(&finding.r#ref))?;
    let chosen: TriageDisposition = enum_field("disposition", request.disposition)?;
    finding.prerequisite = None;
    match chosen {
        TriageDisposition::FixNow => {
            let assignee = required(request.assignee.as_ref())?;
            finding.state = Some(v1::FindingState::Assigned as i32);
            finding.reason = Some(format!("assigned:{assignee}"));
            let mut nodes = vec![finding.lane_id.clone(), finding.source_lane_id.clone()];
            nodes.retain(|id| !id.is_empty());
            nodes.dedup();
            for node_id in nodes {
                invalidate_review(tx, &node_id)?;
            }
        }
        TriageDisposition::BoundLane => {
            let prerequisite = request.prerequisite.clone().ok_or_else(invalid)?;
            let lane_mission = tx
                .internal_ref()
                .nodes
                .get(&finding.lane_id)
                .map(|m| m.mission_id.as_str())
                .filter(|m| !m.is_empty());
            let prereq_mission = tx
                .internal_ref()
                .nodes
                .get(&prerequisite.id)
                .map(|m| m.mission_id.as_str())
                .filter(|m| !m.is_empty());
            if lane_mission.is_some() && prereq_mission != lane_mission {
                return Err(issue(IssueCode::PermissionDenied));
            }
            add_edge(tx, &prerequisite.id, &finding.lane_id, "bound_lane")?;
            finding.prerequisite = Some(prerequisite);
        }
        TriageDisposition::Deferred => {
            let reason = required(request.reason.as_ref())?;
            let revisit = required(request.revisit_when.as_ref())?;
            if finding.severity == Some(v1::Severity::P0 as i32) {
                return Err(issue(IssueCode::GateBlocked));
            }
            finding.state = Some(v1::FindingState::Deferred as i32);
            finding.reason = Some(reason);
            finding.revisit_when = Some(revisit);
        }
        TriageDisposition::HotfixSpawned => {
            let mission_id = tx
                .internal_ref()
                .nodes
                .get(&finding.lane_id)
                .map(|meta| (meta.mission_id.clone(), meta.repo_id.clone()))
                .ok_or_else(not_found)?;
            let hotfix_id = tx.next_id("hotfix");
            add_node(
                tx,
                &mission_id.0,
                &mission_id.1,
                v1::PlanNode {
                    id: hotfix_id.clone(),
                    kind: Some(PlanNodeKind::Hotfix as i32),
                    owner: request.assignee.clone().unwrap_or_default(),
                    ..Default::default()
                },
            )?;
            add_edge(tx, &hotfix_id, &finding.lane_id, "hotfix")?;
            finding.prerequisite = Some(tx.make_ref("plan_nodes", &hotfix_id, 1));
        }
    }
    finding.disposition = Some(chosen as i32);
    finding.actor_id = Some(tx.actor.to_owned());
    if chosen != TriageDisposition::Deferred {
        finding.reason = finding.reason.take().or(request.reason.clone());
    }
    let rev = bump(&mut finding.r#ref);
    let result = finding.r#ref.clone();
    tx.put(finding);
    Ok(Accepted::completed(rev, result))
}

/// FixNow: the prior verdict no longer covers the node; an APPROVE at the new review generation is required.
pub(super) fn invalidate_review(tx: &mut Tx, node_id: &str) -> Result<(), Rejection> {
    let Some(mut node) = tx.get::<v1::PlanNode>(node_id).cloned() else {
        return Ok(());
    };
    node.verdict = None;
    node.reviewed_sha = None;
    node.review_generation += 1;
    let generation = node.review_generation;
    put_node(tx, node);
    tx.internal()
        .nodes
        .entry(node_id.to_owned())
        .or_default()
        .rereview_after_generation = Some(generation);
    control::reopen_checks_for(tx, node_id)
}

pub(crate) fn update_finding(tx: &mut Tx, request: &v1::UpdateFindingRequest) -> Decision {
    let finding_id = required(target(&request.meta)?.entity_id.as_ref())?;
    let mut finding = tx
        .get::<v1::Finding>(&finding_id)
        .cloned()
        .ok_or_else(not_found)?;
    expect_revision(&request.meta, revision(&finding.r#ref))?;
    let state: v1::FindingState = enum_field("state", request.state)?;
    if state == v1::FindingState::Resolved && disposition(&finding).is_none() {
        let mission = mission_of_node(tx.state(), &finding.lane_id);
        return Err(
            gate_blocked(tx.make_ref("lane_triage", &finding.lane_id, 0), 1).with_guardrail(
                GuardrailKind::UntriagedFindingBlocked,
                &mission,
                Some(&finding.lane_id),
            ),
        );
    }
    check_evidence_ref(tx, request.evidence_ref.as_ref())?;
    finding.state = Some(state as i32);
    if let Some(evidence) = request.evidence_ref.clone() {
        finding.evidence_ref = Some(evidence);
    }
    let rev = bump(&mut finding.r#ref);
    let result = finding.r#ref.clone();
    tx.put(finding);
    Ok(Accepted::completed(rev, result))
}

/// Findings concerning the node with no triage disposition, regardless of state or kind.
pub fn untriaged<'a>(state: &'a DaemonState, node_id: &str) -> Vec<&'a v1::Finding> {
    state
        .tables
        .findings
        .values()
        .filter(|finding| concerns(finding, node_id) && disposition(finding).is_none())
        .collect()
}

pub(super) fn blocker(env: &str, lane_id: &str, blocking: v1::Ref, reason: &str) -> v1::Blocker {
    v1::Blocker {
        r#ref: Some(v1::Ref {
            kind: "blockers".to_owned(),
            id: format!("{lane_id}:{reason}:{}", blocking.id),
            revision: 0,
            environment_id: env.to_owned(),
        }),
        blocked: Some(v1::Ref {
            kind: "plan_nodes".to_owned(),
            id: lane_id.to_owned(),
            revision: 0,
            environment_id: env.to_owned(),
        }),
        blocking: Some(blocking),
        reason_code: reason.to_owned(),
    }
}

pub(super) fn node_ref(env: &str, node_id: &str) -> v1::Ref {
    v1::Ref {
        kind: "plan_nodes".to_owned(),
        id: node_id.to_owned(),
        revision: 0,
        environment_id: env.to_owned(),
    }
}

/// DAG prerequisites that are not done, plus unresolved FixNow findings.
pub(super) fn prerequisite_blockers(
    state: &DaemonState,
    env: &str,
    lane_id: &str,
) -> Vec<v1::Blocker> {
    let mut out = Vec::new();
    for edge in state.tables.edges.values() {
        if edge.dependent_id != lane_id {
            continue;
        }
        let Some(prerequisite) = state.get::<v1::PlanNode>(&edge.prerequisite_id) else {
            continue;
        };
        let done = state
            .internal
            .nodes
            .get(&edge.prerequisite_id)
            .is_some_and(|meta| meta.done);
        if !done {
            let reference = v1::Ref {
                kind: "plan_nodes".to_owned(),
                id: prerequisite.id.clone(),
                revision: prerequisite.revision,
                environment_id: env.to_owned(),
            };
            out.push(blocker(env, lane_id, reference, "prerequisite_unmet"));
        }
    }
    for finding in state.tables.findings.values() {
        if concerns(finding, lane_id)
            && disposition(finding) == Some(TriageDisposition::FixNow)
            && finding_state(finding) != Some(v1::FindingState::Resolved)
        {
            out.push(blocker(
                env,
                lane_id,
                finding.r#ref.clone().unwrap_or_default(),
                FIX_NOW_UNRESOLVED,
            ));
        }
    }
    out
}

/// Blocking findings concerning the node, whatever their kind or triage disposition.
pub fn blocking_findings<'a>(state: &'a DaemonState, node_id: &str) -> Vec<&'a v1::Finding> {
    state
        .tables
        .findings
        .values()
        .filter(|finding| concerns(finding, node_id) && is_blocking(finding))
        .collect()
}

/// The one gate core behind GetLaneGate, ListBlockers, MarkDone, LandLane and lane_inspect.
pub fn compute_review_and_finding_blockers(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    node_id: &str,
) -> Result<Vec<v1::Blocker>, DaemonError> {
    if state.get::<v1::PlanNode>(node_id).is_none() {
        return Ok(Vec::new());
    }
    let mut out: Vec<v1::Blocker> = untriaged(state, node_id)
        .into_iter()
        .map(|finding| {
            blocker(
                env,
                node_id,
                finding.r#ref.clone().unwrap_or_default(),
                UNTRIAGED,
            )
        })
        .collect();
    out.extend(
        blocking_findings(state, node_id)
            .into_iter()
            .map(|finding| {
                blocker(
                    env,
                    node_id,
                    finding.r#ref.clone().unwrap_or_default(),
                    BLOCKING_FINDING_OPEN,
                )
            }),
    );
    out.extend(prerequisite_blockers(state, env, node_id));
    let rereview = state.internal.nodes.get(node_id).and_then(|meta| {
        let after = meta.rereview_after_generation?;
        (meta
            .last_approve_generation
            .is_none_or(|approved| approved < after))
        .then_some(after)
    });
    if rereview.is_some() {
        out.push(blocker(
            env,
            node_id,
            node_ref(env, node_id),
            FIX_NOW_REREVIEW_REQUIRED,
        ));
    }
    out.extend(contracts::required_outputs_blockers(state, env, node_id));
    out.extend(gate::blockers(state, env, node_id));
    out.extend(scope::completion_gate(state, sql, env, node_id)?);
    if let Some(node) = state.get::<v1::PlanNode>(node_id) {
        out.extend(control::stage_blockers(state, env, &node.owner));
    }
    if let Err(rejection) =
        crate::process::require_phase_lease(state, env, node_id, v1::LeasePhase::Gate)
        && let Some(resource) = rejection.issue().blockers.clone()
    {
        out.push(blocker(
            env,
            node_id,
            resource,
            EXCLUSIVE_RESOURCE_LEASE_REQUIRED,
        ));
    }
    Ok(out)
}

/// PR/CI/attestation gating applies to `requires_pr == Some(true)`, or unset on LANE and HOTFIX nodes.
pub fn requires_pr(node: &v1::PlanNode) -> bool {
    node.requires_pr.unwrap_or_else(|| {
        matches!(
            node.kind.and_then(|raw| PlanNodeKind::try_from(raw).ok()),
            Some(PlanNodeKind::Lane | PlanNodeKind::Hotfix)
        )
    })
}

pub(crate) fn is_merged(pr: &v1::PullRequest) -> bool {
    pr.queue_state == Some(v1::MergeQueueState::Merged as i32)
}

/// The commit at which the lane is both attested and reviewed.
fn covered_head<'a>(state: &'a DaemonState, lane_id: &str) -> Option<&'a str> {
    let reviewed = state
        .get::<v1::PlanNode>(lane_id)?
        .reviewed_sha
        .as_deref()?;
    let attestation = state.internal.nodes.get(lane_id)?.attestation.as_ref()?;
    let covered = attestation.passed == Some(true) && attestation.head_sha == reviewed;
    (covered && !reviewed.is_empty()).then_some(reviewed)
}

/// The lane's first PR; with speculative obligations an unmerged one, else the merged one its evidence covers, else the newest merged one.
pub fn lane_pr<'a>(state: &'a DaemonState, lane_id: &str) -> Option<&'a v1::PullRequest> {
    let mut linked = state.tables.prs.values().filter(|pr| pr.lane_id == lane_id);
    if !gate::has_obligations(state, lane_id) {
        return linked.next();
    }
    let covered = covered_head(state, lane_id);
    linked.min_by_key(|pr| {
        let merged = is_merged(pr);
        (
            merged,
            merged && covered != Some(pr.head_sha.as_str()),
            merged.then_some(Reverse(pr.number)),
        )
    })
}

/// The linked PR whose head the node's evidence must name; `None` for a node judged at its local tip.
pub(crate) fn bound_pr<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a v1::PullRequest> {
    let at_local_tip = state
        .get::<v1::PlanNode>(node_id)
        .is_some_and(|node| gate::needs_local_tip(state, node));
    if at_local_tip {
        None
    } else {
        lane_pr(state, node_id)
    }
}

/// The node's passing attestation, if it was taken at the current `evidence_revision`.
pub(super) fn current_attestation<'a>(
    state: &'a DaemonState,
    node_id: &str,
) -> Option<&'a Attestation> {
    let evidence_revision = state
        .get::<v1::PlanNode>(node_id)
        .map_or(0, |node| node.evidence_revision);
    let attestation = state.internal.nodes.get(node_id)?.attestation.as_ref()?;
    (attestation.passed == Some(true) && attestation.evidence_revision == evidence_revision)
        .then_some(attestation)
}

fn pr_blockers(
    state: &DaemonState,
    env: &str,
    lane_id: &str,
    pr: Option<&v1::PullRequest>,
    head_sha: Option<&str>,
) -> Vec<v1::Blocker> {
    let mut out = Vec::new();
    let lane_ref = node_ref(env, lane_id);
    let Some(pr) = pr else {
        out.push(blocker(env, lane_id, lane_ref, "no_linked_pr"));
        return out;
    };
    let head = head_sha.unwrap_or(&pr.head_sha);
    if head != pr.head_sha {
        out.push(blocker(
            env,
            lane_id,
            pr.r#ref.clone().unwrap_or_default(),
            "stale_head",
        ));
    }
    if let Some(node) = state.get::<v1::PlanNode>(lane_id) {
        let approved = node.verdict == Some(Verdict::Approve as i32);
        if !approved || node.reviewed_sha.as_deref() != Some(head) {
            out.push(blocker(
                env,
                lane_id,
                lane_ref.clone(),
                REVIEW_MISSING_OR_STALE,
            ));
        }
    }
    let mut observed = false;
    for check in state.tables.pr_checks.values() {
        if check.pr_id != ref_id(&pr.r#ref) || check.head_sha != head {
            continue;
        }
        observed = true;
        let reason = match check.status.and_then(|raw| CheckStatus::try_from(raw).ok()) {
            Some(CheckStatus::Success | CheckStatus::Skipped) => continue,
            Some(CheckStatus::Pending | CheckStatus::Running) => "check_pending",
            _ => "check_failed",
        };
        out.push(blocker(
            env,
            lane_id,
            check.r#ref.clone().unwrap_or_default(),
            reason,
        ));
    }
    // No CI observed at head is not green; a repo without CI opts out with `requires_pr = false`.
    if !observed {
        out.push(blocker(
            env,
            lane_id,
            pr.r#ref.clone().unwrap_or_default(),
            CI_EVIDENCE_MISSING,
        ));
    }
    let attested =
        current_attestation(state, lane_id).is_some_and(|attestation| attestation.head_sha == head);
    if !attested {
        out.push(blocker(env, lane_id, lane_ref, VERIFICATION_MISSING));
    }
    out
}

/// Every reason the node cannot complete: the gate core, plus PR/CI/attestation at `head_sha` (or the PR head) when it requires a PR.
pub fn lane_blockers(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    lane_id: &str,
    head_sha: Option<&str>,
) -> Result<Vec<v1::Blocker>, DaemonError> {
    lane_blockers_on(state, sql, env, lane_id, lane_pr(state, lane_id), head_sha)
}

/// `lane_blockers` judged on the CI of `pr`, which a landing names itself.
pub(crate) fn lane_blockers_on(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    lane_id: &str,
    pr: Option<&v1::PullRequest>,
    head_sha: Option<&str>,
) -> Result<Vec<v1::Blocker>, DaemonError> {
    let mut out = compute_review_and_finding_blockers(state, sql, env, lane_id)?;
    if state.get::<v1::PlanNode>(lane_id).is_some_and(requires_pr) {
        out.extend(pr_blockers(state, env, lane_id, pr, head_sha));
    }
    Ok(out)
}

/// MarkDone's gate: the core for PR-less nodes; for PR-requiring nodes the full LandLane gate, plus `use_land_lane` while the linked PR is unmerged.
pub fn mark_done_blockers(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    node_id: &str,
) -> Result<Vec<v1::Blocker>, DaemonError> {
    let Some(node) = state.get::<v1::PlanNode>(node_id) else {
        return Ok(Vec::new());
    };
    if !requires_pr(node) {
        return compute_review_and_finding_blockers(state, sql, env, node_id);
    }
    let mut out = lane_blockers(state, sql, env, node_id, None)?;
    let unmerged_pr = lane_pr(state, node_id).is_some_and(|pr| !is_merged(pr));
    if unmerged_pr {
        out.push(blocker(env, node_id, node_ref(env, node_id), USE_LAND_LANE));
    }
    Ok(out)
}

pub fn blockers_for(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    reference: &v1::Ref,
) -> Result<Vec<v1::Blocker>, DaemonError> {
    Ok(match reference.kind.as_str() {
        "lane_triage" => untriaged(state, &reference.id)
            .into_iter()
            .map(|finding| {
                blocker(
                    env,
                    &reference.id,
                    finding.r#ref.clone().unwrap_or_default(),
                    UNTRIAGED,
                )
            })
            .collect(),
        "lane_blockers" => lane_blockers(state, sql, env, &reference.id, None)?,
        USE_LAND_LANE => mark_done_blockers(state, sql, env, &reference.id)?,
        MISSION_FENCED => mission_fenced_blockers(state, sql, env, &reference.id)?,
        _ => Vec::new(),
    })
}

pub const MISSION_FENCED: &str = "mission_fenced";
pub const UNCERTAIN_FENCED: &str = "uncertain_fenced";

/// Outbox intents fenced as uncertain whose agent belongs to `mission_id`, in intent-key order.
fn mission_fenced_blockers(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    mission_id: &str,
) -> Result<Vec<v1::Blocker>, DaemonError> {
    let mut out = Vec::new();
    for intent_key in state.internal.uncertain_outbox_intents.keys() {
        let agent_id: Option<String> = sql
            .query_row(
                "SELECT target_id FROM outbox
                 WHERE intent_key = ?1 AND target_kind = 'agents' AND kind IN (?2, ?3, ?4)",
                rusqlite::params![
                    intent_key,
                    crate::mission::OUTBOX_KIND_STEER,
                    crate::mission::OUTBOX_KIND_SEND,
                    crate::mission::OUTBOX_KIND_RESTART_AGENT
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| DaemonError::Rejected(issue(IssueCode::Unsupported)))?;
        let in_mission = agent_id.is_some_and(|agent| {
            crate::mission::mission_of_agent(state, &agent).as_deref() == Some(mission_id)
        });
        if in_mission {
            let intent = v1::Ref {
                kind: "outbox".to_owned(),
                id: intent_key.clone(),
                revision: 0,
                environment_id: env.to_owned(),
            };
            let mut row = blocker(env, mission_id, intent, UNCERTAIN_FENCED);
            row.blocked = Some(v1::Ref {
                kind: "missions".to_owned(),
                id: mission_id.to_owned(),
                revision: 0,
                environment_id: env.to_owned(),
            });
            if let Some(reference) = row.r#ref.as_mut() {
                reference.id = intent_key.clone();
            }
            out.push(row);
        }
    }
    Ok(out)
}

pub fn lane_gate(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    target: &v1::Target,
) -> Result<Option<v1::LaneGate>, DaemonError> {
    Ok(lane_gate_with_blockers(state, sql, env, target)?.map(|(gate, _)| gate))
}

/// The lane gate together with the blockers it was derived from, evaluated once.
pub fn lane_gate_with_blockers(
    state: &DaemonState,
    sql: &Connection,
    env: &str,
    target: &v1::Target,
) -> Result<Option<(v1::LaneGate, Vec<v1::Blocker>)>, DaemonError> {
    let Some(lane_id) = target.node_id.as_deref() else {
        return Ok(None);
    };
    let Some(node) = state.get::<v1::PlanNode>(lane_id) else {
        return Ok(None);
    };
    let blockers = lane_blockers(state, sql, env, lane_id, None)?;
    let head = if gate::needs_local_tip(state, node) {
        gate::evidence_head(state, node)
    } else {
        lane_pr(state, lane_id).map(|pr| pr.head_sha.as_str())
    };
    let head = head.unwrap_or_default().to_owned();
    let gate = v1::LaneGate {
        target: Some(target.clone()),
        eligible: blockers.is_empty(),
        target_revision: node.revision,
        head_sha: head,
        blockers_ref: Some(v1::Ref {
            kind: "lane_blockers".to_owned(),
            id: lane_id.to_owned(),
            revision: node.revision,
            environment_id: env.to_owned(),
        }),
        blocker_count: blockers.len() as u64,
    };
    Ok(Some((gate, blockers)))
}

/// Shared MarkDone/LandLane rejection: untriaged first (an Err, so its guardrail is the only record), then Track B's stage nudge (an Ok receipt commits it whatever else blocks), then the GATE lease, then the full blocker set.
fn completion_rejection(
    tx: &mut Tx,
    node: &v1::PlanNode,
    blockers: &[v1::Blocker],
) -> Result<Option<Accepted>, Rejection> {
    let untriaged = blockers
        .iter()
        .filter(|b| b.reason_code == UNTRIAGED)
        .count() as u64;
    if untriaged > 0 {
        let mission = mission_of_node(tx.state(), &node.id);
        return Err(
            gate_blocked(tx.make_ref("lane_triage", &node.id, 0), untriaged).with_guardrail(
                GuardrailKind::UntriagedFindingBlocked,
                &mission,
                Some(&node.id),
            ),
        );
    }
    if control::completion_gate(tx, &node.owner)? {
        return Ok(Some(Accepted::intent(
            node.revision,
            Some(tx.make_ref(STAGE_CHECK_UNMET, &node.id, node.revision)),
        )));
    }
    // After the untriaged guardrail and the nudge (which must still commit), before the blocker set: a node holding an exclusive resource cannot complete without its GATE lease, whatever else blocks or passes.
    crate::process::require_phase_lease(tx.state(), tx.env, &node.id, v1::LeasePhase::Gate)?;
    if blockers.is_empty() {
        return Ok(None);
    }
    let kind = if blockers.iter().any(|b| b.reason_code == USE_LAND_LANE) {
        USE_LAND_LANE
    } else {
        "lane_blockers"
    };
    Err(gate_blocked(
        tx.make_ref(kind, &node.id, node.revision),
        blockers.len() as u64,
    ))
}

/// Evidence the witness row cannot hold is refused, never dropped.
fn witnessed_evidence(
    attestation: Option<&v1::LaneAttestation>,
) -> Result<Option<(&v1::LaneAttestation, &v1::RedBeforeGreen)>, Rejection> {
    let Some(attestation) = attestation else {
        return Ok(None);
    };
    let record = attestation
        .red_before_green
        .as_ref()
        .ok_or_else(crate::error::unsupported)?;
    akort_proto::validate_lane_attestation(attestation).map_err(|_| invalid())?;
    Ok(Some((attestation, record)))
}

/// The green run must be the attested completion head, and the current head of the PR that binds the node, if any.
fn evidence_binds_to_head(
    state: &DaemonState,
    node_id: &str,
    attestation: &v1::LaneAttestation,
    record: &v1::RedBeforeGreen,
) -> Result<(), Rejection> {
    let on_pr_head = bound_pr(state, node_id).is_none_or(|pr| pr.head_sha == attestation.head_sha);
    if record.green_at_sha == attestation.head_sha && on_pr_head {
        Ok(())
    } else {
        Err(invalid())
    }
}

/// F165: the lane's next attempt gets its immutable witness row in the accepting transaction.
fn record_witness(
    tx: &Tx,
    node_id: &str,
    attestation: &v1::LaneAttestation,
    record: &v1::RedBeforeGreen,
) -> Result<(), Rejection> {
    let plan_id = mission_of_node(tx.state(), node_id);
    let attempt: i64 = tx
        .sql
        .query_row(
            "SELECT COALESCE(MAX(attempt), 0) + 1 FROM lane_completion_witnesses
             WHERE plan_id = ?1 AND node_id = ?2",
            [&plan_id, node_id],
            |row| row.get(0),
        )
        .map_err(|error| decide_error(error.into()))?;
    storage::record_lane_completion_witness(
        tx.sql,
        &storage::LaneCompletionWitness {
            plan_id,
            node_id: node_id.to_owned(),
            attempt,
            test_command: record.test_command.clone(),
            test_ids: record.test_ids.clone(),
            red_at_sha: record.red_at_sha.clone(),
            red_exit_code: i64::from(record.red_exit_code),
            red_output_digest: record.red_output_digest.clone(),
            red_excerpt: record.red_excerpt.clone(),
            green_at_sha: record.green_at_sha.clone(),
            green_exit_code: i64::from(record.green_exit_code),
            green_output_digest: record.green_output_digest.clone(),
            green_excerpt: record.green_excerpt.clone(),
            head_sha: attestation.head_sha.clone(),
            diffstat: attestation.diffstat.clone(),
            tests_passed: i64::try_from(attestation.tests_passed).unwrap_or(i64::MAX),
            tests_failed: i64::try_from(attestation.tests_failed).unwrap_or(i64::MAX),
            recorded_at: tx.now.timestamp_millis(),
        },
    )
    .map_err(decide_error)
}

pub(crate) fn mark_done(tx: &mut Tx, request: &v1::MarkDoneRequest) -> Decision {
    mark_done_admitted(tx, request, TipAdmission::NotNeeded)
}

pub(crate) fn mark_done_admitted(
    tx: &mut Tx,
    request: &v1::MarkDoneRequest,
    tip: TipAdmission,
) -> Decision {
    let evidence = witnessed_evidence(request.attestation.as_ref())?;
    let node_id = node_target(&request.meta)?;
    launch::record(tx, &node_id, launch::LaunchKind::Late)?;
    if let Some((attestation, record)) = evidence {
        evidence_binds_to_head(tx.state(), &node_id, attestation, record)?;
    }
    let mut node = live_node(tx, &node_id)?;
    expect_revision(&request.meta, node.revision)?;
    let blockers =
        mark_done_blockers(tx.state(), tx.sql, tx.env, &node_id).map_err(decide_error)?;
    if let Some(nudged) = completion_rejection(tx, &node, &blockers)? {
        return Ok(nudged);
    }
    let final_sha = gate::completion_head(tx, &node, &tip)?;
    if let Some((attestation, record)) = evidence {
        if let Some(f1) = final_sha.as_ref().filter(|f1| **f1 != attestation.head_sha) {
            tracing::warn!(node = %node_id, final_sha = %f1, witness = %attestation.head_sha,
                "completion refused: the witness does not name the final sha");
            return Err(invalid());
        }
        record_witness(tx, &node_id, attestation, record)?;
    }
    {
        let mut node_meta = tx.internal().nodes.entry(node_id.clone()).or_default();
        node_meta.done = true;
        node_meta.running = false;
    }
    if node.kind == Some(PlanNodeKind::Decision as i32) && node.verdict.is_none() {
        node.verdict = Some(Verdict::Approve as i32);
    }
    let result = Some(tx.make_ref("plan_nodes", &node_id, node.revision + 1));
    let rev = put_node(tx, node);
    hooks::on_done(tx, &node_id, final_sha.as_deref())?;
    Ok(Accepted::completed(rev, result))
}

pub(crate) fn land_lane(tx: &mut Tx, request: &v1::LandLaneRequest) -> Decision {
    let lane_id = node_target(&request.meta)?;
    let node = live_node(tx, &lane_id)?;
    expect_revision(&request.meta, node.revision)?;
    if request.head_sha.is_empty() || !requires_pr(&node) {
        return Err(invalid());
    }
    launch::record(tx, &lane_id, launch::LaunchKind::Late)?;
    let blockers = lane_blockers(
        tx.state(),
        tx.sql,
        tx.env,
        &lane_id,
        Some(&request.head_sha),
    )
    .map_err(decide_error)?;
    if let Some(nudged) = completion_rejection(tx, &node, &blockers)? {
        return Ok(nudged);
    }
    let pr = lane_pr(tx.state(), &lane_id)
        .cloned()
        .ok_or_else(not_found)?;
    let landing_key = format!("land:{}:{}:{}", pr.repo_id, pr.number, request.head_sha);
    for (ordinal, kind) in [
        v1::LandingStageKind::Verify,
        v1::LandingStageKind::Merge,
        v1::LandingStageKind::Cleanup,
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("{landing_key}:{ordinal}");
        if tx.get::<v1::LandingStage>(&id).is_some() {
            continue;
        }
        let stage = v1::LandingStage {
            r#ref: Some(tx.make_ref("landing_stages", &id, 1)),
            lane_id: lane_id.clone(),
            repo_id: pr.repo_id.clone(),
            kind: Some(kind as i32),
            state: Some(v1::LandingStageState::Pending as i32),
            head_sha: request.head_sha.clone(),
            receipt_ref: None,
        };
        tx.put(stage);
    }
    tx.enqueue(
        landing_key.clone(),
        "land_lane",
        ("plan_nodes", &lane_id),
        request.head_sha.clone().into_bytes(),
    );
    tx.wake_outbox();
    Ok(Accepted::intent(
        node.revision,
        Some(tx.make_ref("landings", &landing_key, 1)),
    ))
}

/// Records an APPROVE at `generation` together with the ownership it covered.
fn record_approval(tx: &mut Tx, node_id: &str, generation: u64) {
    let mut meta = tx.internal().nodes.entry(node_id.to_owned()).or_default();
    meta.last_approve_generation = Some(generation);
    meta.approved_ownership_version = Some(meta.ownership_version);
}

/// Every ownership change since the approval snapshot is a grant this node still holds. Each scope
/// change bumps `ownership_version` once, so a version with no held lock of this node is a release.
fn ownership_delta_still_held(state: &DaemonState, node_id: &str) -> bool {
    let Some(meta) = state.internal.nodes.get(node_id) else {
        return false;
    };
    let Some(snapshot) = meta.approved_ownership_version else {
        return false;
    };
    let held: std::collections::BTreeSet<u64> = state
        .tables
        .file_locks
        .values()
        .filter(|lock| lock.holder_lane_id == node_id && lock.ownership_version > snapshot)
        .map(|lock| lock.ownership_version)
        .collect();
    (snapshot + 1..=meta.ownership_version).all(|version| held.contains(&version))
}

/// Root/Owner CAS on `structural_revision` + `review_generation`; APPROVE keeps a prior approval, anything else forces re-review.
pub fn review_delta(tx: &mut Tx, request: &v1::ReviewDeltaRequest) -> Decision {
    let node_id = node_target(&request.meta)?;
    let node = live_node(tx, &node_id)?;
    if request.structural_revision != node.structural_revision {
        return Err(revision_conflict(node.structural_revision));
    }
    if request.review_generation != node.review_generation {
        return Err(revision_conflict(node.review_generation));
    }
    let decision: v1::DeltaDecision = enum_field("decision", request.decision)?;
    // Invariant: FileLocks are the durable ownership record and GrantFiles (prefix-exclusive) is the only way ownership grows, so held post-snapshot locks are disjoint by construction.
    let keep = decision == v1::DeltaDecision::Approve
        && node.verdict == Some(Verdict::Approve as i32)
        && ownership_delta_still_held(tx.state(), &node_id);
    if keep {
        record_approval(tx, &node_id, node.review_generation);
        return Ok(Accepted::completed(
            node.revision,
            Some(tx.make_ref("plan_nodes", &node_id, node.revision)),
        ));
    }
    invalidate_review(tx, &node_id)?;
    let rev = tx
        .get::<v1::PlanNode>(&node_id)
        .map_or(node.revision, |n| n.revision);
    Ok(Accepted::completed(
        rev,
        Some(tx.make_ref("plan_nodes", &node_id, rev)),
    ))
}

/// `EditNode` patch kind `review_round_override`: `patch.id` is the reason allowing one review round beyond the second; empty clears it.
pub fn apply_round_override(tx: &mut Tx, node_id: &str, patch: &v1::Ref) -> Result<(), Rejection> {
    let reason = patch.id.trim();
    tx.internal()
        .nodes
        .entry(node_id.to_owned())
        .or_default()
        .review_round_override = (!reason.is_empty()).then(|| reason.to_owned());
    Ok(())
}

/// Rejects a reviewer route in the same model family as the author agent's pinned route.
pub fn check_cross_family(
    state: &DaemonState,
    author_agent_id: &str,
    reviewer_harness_key: &str,
    reviewer_model_key: &str,
) -> Result<(), Rejection> {
    let Some(author) = state
        .get::<v1::Pin>(author_agent_id)
        .and_then(|pin| pin.route.as_ref())
    else {
        return Ok(());
    };
    if family_of(&author.harness_key, &author.model_key)
        == family_of(reviewer_harness_key, reviewer_model_key)
    {
        let reference = v1::Ref {
            kind: WAITING_ON_CROSS_FAMILY_QUOTA.to_owned(),
            id: author_agent_id.to_owned(),
            ..Default::default()
        };
        return Err(gate_blocked(reference, 1));
    }
    Ok(())
}

/// Pure model-family key used for cross-family review and rotation caps.
pub fn family_of(harness_key: &str, model_key: &str) -> String {
    let model = model_key.to_ascii_lowercase();
    let harness = harness_key.to_ascii_lowercase();
    let o_series = model
        .strip_prefix('o')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
    if model.starts_with("claude") || model == "anthropic" {
        "anthropic".to_owned()
    } else if model.starts_with("gpt") || o_series || model.starts_with("codex") {
        "openai".to_owned()
    } else if model.starts_with("gemini") {
        "google".to_owned()
    } else if model.starts_with("qwen") {
        "qwen".to_owned()
    } else if harness.starts_with("claude") || harness == "anthropic" {
        "anthropic".to_owned()
    } else if harness.starts_with("codex") {
        "openai".to_owned()
    } else if harness == "local-v1" {
        format!("local:{model}")
    } else {
        model
    }
}

/// Effective rotation windows, not vendor maxima: Claude stays at 200k per 07:30 (190k hard cap) although ~1M was observed (ROI:98);
/// the GPT entries use the ROI:32 long-context price tier (272k) as a conservative lower bound. Unknown models get the 200k cliff.
pub fn context_window_for(_harness_key: &str, model_key: &str) -> u64 {
    let model = model_key.to_ascii_lowercase();
    if model.starts_with("claude") {
        200_000
    } else if model.starts_with("gpt-6.2-sol") || model.starts_with("gpt-5.4") {
        272_000
    } else {
        200_000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_window_table_covers_known_and_unknown_models() {
        assert_eq!(context_window_for("codex", "gpt-6.2-sol"), 272_000);
        assert_eq!(context_window_for("claude", "claude-opus-5-5"), 200_000);
        assert_eq!(context_window_for("local-v1", "mystery-7b"), 200_000);
    }

    #[test]
    fn family_of_matches_model_first_then_harness() {
        assert_eq!(family_of("claude", "claude-opus-5-5"), "anthropic");
        assert_eq!(family_of("opencode", "claude-sonnet-5-5"), "anthropic");
        assert_eq!(family_of("codex", "gpt-6.2-sol"), "openai");
        assert_eq!(family_of("opencode", "o4-mini"), "openai");
        assert_eq!(family_of("codex", "codex-mini"), "openai");
        assert_eq!(family_of("antigravity", "gemini-4-neon"), "google");
        assert_eq!(family_of("local-v1", "qwen4-35b-a3b"), "qwen");
        assert_eq!(family_of("local-v1", "llama-9"), "local:llama-9");
        assert_eq!(family_of("antigravity", "neon"), "neon");
        assert_eq!(family_of("anthropic", "opus"), "anthropic");
        assert_ne!(family_of("opencode", "omni"), "openai");
    }

    #[tokio::test]
    async fn untriaged_mark_done_rejection_carries_the_guardrail() {
        use crate::clock::ManualClock;
        use crate::daemon::DaemonConfig;
        use crate::fixture::{at, ids};
        use crate::state::NodeMeta;
        use std::sync::Arc;

        let dir = std::env::temp_dir().join(format!("akort-gates-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let daemon = crate::AkortDaemon::open(
            DaemonConfig::new(&dir)
                .with_clock(Arc::new(ManualClock::new(at(10, 50))))
                .with_atlas_seed(),
        )
        .expect("open daemon");
        let rejection = daemon
            .host(|tx| {
                tx.internal().nodes.insert(
                    "guarded".into(),
                    NodeMeta {
                        mission_id: ids::MISSION_LIVE.into(),
                        repo_id: "atlas-app".into(),
                        ..Default::default()
                    },
                );
                tx.put(v1::PlanNode {
                    id: "guarded".into(),
                    kind: Some(PlanNodeKind::Build as i32),
                    owner: ids::AGENT_EVENTS.into(),
                    revision: 1,
                    ..Default::default()
                });
                let r#ref = Some(tx.make_ref("findings", "f-guarded", 1));
                tx.put(v1::Finding {
                    r#ref,
                    lane_id: "guarded".into(),
                    state: Some(v1::FindingState::Open as i32),
                    ..Default::default()
                });
                let request = v1::MarkDoneRequest {
                    meta: Some(v1::CommandMeta {
                        target: Some(v1::Target {
                            node_id: Some("guarded".into()),
                            ..Default::default()
                        }),
                        expected_revision: 1,
                        ..Default::default()
                    }),
                    attestation: None,
                };
                Ok(mark_done(tx, &request).expect_err("untriaged blocks"))
            })
            .await
            .expect("host")
            .expect("decide");
        assert_eq!(rejection.code(), Some(IssueCode::GateBlocked));
        assert_eq!(
            rejection.issue().blockers.as_ref().map(|b| b.kind.as_str()),
            Some("lane_triage")
        );
        let guardrail = rejection.guardrail.expect("guardrail");
        assert_eq!(guardrail.kind, GuardrailKind::UntriagedFindingBlocked);
        assert_eq!(guardrail.mission_id, ids::MISSION_LIVE);
        assert_eq!(guardrail.plan_node_id.as_deref(), Some("guarded"));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
