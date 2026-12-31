use akort_proto::v1;
use serde_json::{Value, json};

use super::JsonRef;
use crate::state::{DaemonState, ref_id};

pub(super) fn receipt_to_json(receipt: &v1::Receipt) -> (Value, bool) {
    let phase_enum = receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok());
    let phase = match phase_enum {
        Some(v1::ReceiptPhase::Accepted) => "accepted",
        Some(v1::ReceiptPhase::Completed) => "completed",
        Some(v1::ReceiptPhase::Rejected) => "rejected",
        Some(v1::ReceiptPhase::Failed) => "failed",
        None => "unknown",
    };
    let is_error = matches!(
        phase_enum,
        Some(v1::ReceiptPhase::Rejected | v1::ReceiptPhase::Failed)
    );
    let issue = receipt.issue.as_ref().map(|iss| {
        let code = iss
            .code
            .and_then(|raw| v1::IssueCode::try_from(raw).ok())
            .map(|c| c.as_str_name())
            .unwrap_or("ISSUE_CODE_UNKNOWN");
        json!({
            "code": code,
            "current_revision": iss.current_revision,
            "winner": iss.winner.as_ref().map(JsonRef::from),
            "blockers": iss.blockers.as_ref().map(JsonRef::from),
            "blocker_count": iss.blocker_count,
        })
    });
    let value = json!({
        "client_request_id": receipt.client_request_id,
        "phase": phase,
        "revision": receipt.revision,
        "committed_cursor": receipt.committed_at.as_ref().map(|c| c.cursor),
        "result": receipt.result.as_ref().map(JsonRef::from),
        "issue": issue,
    });
    (value, is_error)
}

pub(super) fn agent_state_label(raw: Option<i32>) -> &'static str {
    match raw.and_then(|v| v1::AgentState::try_from(v).ok()) {
        Some(v1::AgentState::Running) => "running",
        Some(v1::AgentState::Waiting) => "waiting",
        Some(v1::AgentState::NeedsYou) => "needs_you",
        Some(v1::AgentState::Queued) => "queued",
        Some(v1::AgentState::Done) => "done",
        Some(v1::AgentState::Failed) => "failed",
        Some(v1::AgentState::Stopped) => "stopped",
        None => "unknown",
    }
}

fn node_kind_label(raw: Option<i32>) -> &'static str {
    match raw.and_then(|v| v1::PlanNodeKind::try_from(v).ok()) {
        Some(v1::PlanNodeKind::Seam) => "seam",
        Some(v1::PlanNodeKind::Lane) => "lane",
        Some(v1::PlanNodeKind::Build) => "build",
        Some(v1::PlanNodeKind::Review) => "review",
        Some(v1::PlanNodeKind::Decision) => "decision",
        Some(v1::PlanNodeKind::Hotfix) => "hotfix",
        None => "unknown",
    }
}

pub(super) fn verdict_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::Verdict::try_from(v).ok())
        .map(|v| match v {
            v1::Verdict::Approve => "approve",
            v1::Verdict::RequestChanges => "request_changes",
            v1::Verdict::Reject => "reject",
        })
}

pub(super) fn severity_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::Severity::try_from(v).ok())
        .map(|v| match v {
            v1::Severity::P0 => "p0",
            v1::Severity::P1 => "p1",
            v1::Severity::P2 => "p2",
        })
}

fn follow_up_kind_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::FollowUpKind::try_from(v).ok())
        .map(|v| match v {
            v1::FollowUpKind::CorrectnessEdge => "correctness_edge",
            v1::FollowUpKind::TestGap => "test_gap",
            v1::FollowUpKind::Invariant => "invariant",
            v1::FollowUpKind::Cleanup => "cleanup",
        })
}

pub(super) fn finding_state_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::FindingState::try_from(v).ok())
        .map(|v| match v {
            v1::FindingState::Open => "open",
            v1::FindingState::Assigned => "assigned",
            v1::FindingState::Resolved => "resolved",
            v1::FindingState::Deferred => "deferred",
        })
}

fn disposition_label(raw: Option<i32>) -> Option<&'static str> {
    raw.and_then(|v| v1::TriageDisposition::try_from(v).ok())
        .map(|v| match v {
            v1::TriageDisposition::FixNow => "fix_now",
            v1::TriageDisposition::BoundLane => "bound_lane",
            v1::TriageDisposition::Deferred => "deferred",
            v1::TriageDisposition::HotfixSpawned => "hotfix_spawned",
        })
}

pub(super) fn check_status_label(raw: Option<i32>) -> &'static str {
    match raw.and_then(|v| v1::CheckStatus::try_from(v).ok()) {
        Some(v1::CheckStatus::Pending) => "pending",
        Some(v1::CheckStatus::Running) => "running",
        Some(v1::CheckStatus::Success) => "success",
        Some(v1::CheckStatus::Failure) => "failure",
        Some(v1::CheckStatus::Skipped) => "skipped",
        Some(v1::CheckStatus::Cancelled) => "cancelled",
        None => "unknown",
    }
}

pub(super) fn merge_queue_label(raw: Option<i32>) -> &'static str {
    match raw.and_then(|v| v1::MergeQueueState::try_from(v).ok()) {
        Some(v1::MergeQueueState::NotQueued) => "not_queued",
        Some(v1::MergeQueueState::Queued) => "queued",
        Some(v1::MergeQueueState::Merging) => "merging",
        Some(v1::MergeQueueState::Merged) => "merged",
        Some(v1::MergeQueueState::Withdrawn) => "withdrawn",
        Some(v1::MergeQueueState::Failed) => "failed",
        None => "unknown",
    }
}

pub(super) fn serialize_agent(agent: &v1::Agent, depth: Option<u32>) -> Value {
    json!({
        "agent_id": ref_id(&agent.r#ref),
        "revision": agent.r#ref.as_ref().map(|r| r.revision).unwrap_or(0),
        "parent_id": agent.parent_id,
        "thread_id": agent.thread_id,
        "title": agent.title,
        "role_key": agent.role_key,
        "state": agent_state_label(agent.state),
        "wave_id": agent.wave_id,
        "child_count": agent.child_count,
        "execution_environment_id": agent.execution_environment_id,
        "depth": depth,
    })
}

pub(super) fn serialize_node(state: &DaemonState, node: &v1::PlanNode) -> Value {
    let meta = state.internal.nodes.get(&node.id);
    json!({
        "node_id": node.id,
        "revision": node.revision,
        "kind": node_kind_label(node.kind),
        "structural_revision": node.structural_revision,
        "review_generation": node.review_generation,
        "evidence_revision": node.evidence_revision,
        "ownership_version": node.ownership_version,
        "owner": node.owner,
        "title": node.title,
        "reviewed_sha": node.reviewed_sha,
        "verdict": verdict_label(node.verdict),
        "review_count": node.review_count,
        "review_slot_id": node.review_slot_id,
        "requires_pr": node.requires_pr,
        "done": meta.is_some_and(|m| m.done),
        "running": meta.is_some_and(|m| m.running),
        "repo_id": meta.map(|m| m.repo_id.as_str()).unwrap_or_default(),
    })
}

pub(super) fn serialize_finding(finding: &v1::Finding) -> Value {
    json!({
        "finding_id": ref_id(&finding.r#ref),
        "revision": finding.r#ref.as_ref().map(|r| r.revision).unwrap_or(0),
        "lane_id": finding.lane_id,
        "source_lane_id": finding.source_lane_id,
        "review_id": finding.review_id,
        "reviewed_sha": finding.reviewed_sha,
        "kind": follow_up_kind_label(finding.kind),
        "severity": severity_label(finding.severity),
        "state": finding_state_label(finding.state),
        "disposition": disposition_label(finding.disposition),
        "summary": finding.summary,
        "actor_id": finding.actor_id,
        "reason": finding.reason,
        "revisit_when": finding.revisit_when,
        "evidence_ref": finding.evidence_ref.as_ref().map(JsonRef::from),
    })
}
