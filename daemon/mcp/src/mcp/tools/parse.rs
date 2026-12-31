use akort_proto::v1;

use crate::mcp::McpError;

pub(super) fn parse_todo_action(raw: &str) -> Result<v1::TodoAction, McpError> {
    match raw {
        "add" => Ok(v1::TodoAction::Add),
        "start" => Ok(v1::TodoAction::Start),
        "complete" => Ok(v1::TodoAction::Complete),
        "block" => Ok(v1::TodoAction::Block),
        "unblock" => Ok(v1::TodoAction::Unblock),
        "cancel" => Ok(v1::TodoAction::Cancel),
        "reopen" => Ok(v1::TodoAction::Reopen),
        other => Err(McpError::InvalidArgument(format!(
            "unknown todo action {other:?}"
        ))),
    }
}

pub(super) fn parse_context_policy(raw: &str) -> Result<v1::ContextPolicy, McpError> {
    match raw {
        "keep" => Ok(v1::ContextPolicy::Keep),
        "compact" => Ok(v1::ContextPolicy::Compact),
        "fresh" => Ok(v1::ContextPolicy::Fresh),
        other => Err(McpError::InvalidArgument(format!(
            "unknown context_policy {other:?}"
        ))),
    }
}

pub(super) fn parse_steer_method(raw: &str) -> Result<v1::SteerMethod, McpError> {
    match raw {
        "send_now" => Ok(v1::SteerMethod::SendNow),
        "safe_restart" => Ok(v1::SteerMethod::SafeRestart),
        other => Err(McpError::InvalidArgument(format!(
            "unknown steer_method {other:?}"
        ))),
    }
}

pub(super) fn parse_watcher_action(raw: &str) -> Result<v1::WatcherAction, McpError> {
    match raw {
        "enable" => Ok(v1::WatcherAction::Enable),
        "disable" => Ok(v1::WatcherAction::Disable),
        "remove" => Ok(v1::WatcherAction::Remove),
        other => Err(McpError::InvalidArgument(format!(
            "unknown watcher action {other:?}"
        ))),
    }
}

pub(super) fn parse_delta_decision(raw: &str) -> Result<v1::DeltaDecision, McpError> {
    match raw {
        "approve" => Ok(v1::DeltaDecision::Approve),
        "reject" => Ok(v1::DeltaDecision::Reject),
        other => Err(McpError::InvalidArgument(format!(
            "unknown delta decision {other:?}"
        ))),
    }
}

pub(super) fn parse_verdict(raw: &str) -> Result<v1::Verdict, McpError> {
    match raw {
        "approve" => Ok(v1::Verdict::Approve),
        "request_changes" => Ok(v1::Verdict::RequestChanges),
        "reject" => Ok(v1::Verdict::Reject),
        other => Err(McpError::InvalidArgument(format!(
            "unknown verdict {other:?}"
        ))),
    }
}

pub(super) fn parse_severity(raw: &str) -> Result<v1::Severity, McpError> {
    match raw {
        "p0" => Ok(v1::Severity::P0),
        "p1" => Ok(v1::Severity::P1),
        "p2" => Ok(v1::Severity::P2),
        other => Err(McpError::InvalidArgument(format!(
            "unknown severity {other:?}"
        ))),
    }
}

pub(super) fn parse_follow_up_kind(raw: &str) -> Result<v1::FollowUpKind, McpError> {
    match raw {
        "correctness_edge" => Ok(v1::FollowUpKind::CorrectnessEdge),
        "test_gap" => Ok(v1::FollowUpKind::TestGap),
        "invariant" => Ok(v1::FollowUpKind::Invariant),
        "cleanup" => Ok(v1::FollowUpKind::Cleanup),
        other => Err(McpError::InvalidArgument(format!(
            "unknown follow_up kind {other:?}"
        ))),
    }
}

pub(super) fn parse_triage_disposition(raw: &str) -> Result<v1::TriageDisposition, McpError> {
    match raw {
        "fix_now" => Ok(v1::TriageDisposition::FixNow),
        "bound_lane" => Ok(v1::TriageDisposition::BoundLane),
        "deferred" => Ok(v1::TriageDisposition::Deferred),
        "hotfix_spawned" => Ok(v1::TriageDisposition::HotfixSpawned),
        other => Err(McpError::InvalidArgument(format!(
            "unknown disposition {other:?}"
        ))),
    }
}

pub(super) fn parse_finding_state(raw: &str) -> Result<v1::FindingState, McpError> {
    match raw {
        "open" => Ok(v1::FindingState::Open),
        "assigned" => Ok(v1::FindingState::Assigned),
        "resolved" => Ok(v1::FindingState::Resolved),
        "deferred" => Ok(v1::FindingState::Deferred),
        other => Err(McpError::InvalidArgument(format!(
            "unknown finding state {other:?}"
        ))),
    }
}
