//! Reader-facing names for plan nodes, kinds and dispositions.

use crate::v1;
use akort_ui_session::session::DesktopSession;

pub(crate) fn plan_node_title(node: &v1::PlanNode) -> String {
    node.title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| humanize_node_id(&node.id))
}

pub(super) fn plan_node_title_by_id(session: &DesktopSession, id: &str) -> String {
    session
        .snapshot
        .plan_nodes
        .get(id)
        .map(plan_node_title)
        .unwrap_or_else(|| humanize_node_id(id))
}

pub(super) fn humanize_node_id(id: &str) -> String {
    let trimmed = id.strip_prefix("node-").unwrap_or(id);
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) => format!(
            "{}{}",
            first.to_uppercase(),
            chars.as_str().replace('-', " ")
        ),
        None => id.to_owned(),
    }
}

pub(super) fn plan_kind_label(kind: Option<i32>) -> &'static str {
    match kind.and_then(|k| v1::PlanNodeKind::try_from(k).ok()) {
        Some(v1::PlanNodeKind::Seam) => "Seam",
        Some(v1::PlanNodeKind::Lane) => "Lane",
        Some(v1::PlanNodeKind::Build) => "Build",
        Some(v1::PlanNodeKind::Review) => "Review",
        Some(v1::PlanNodeKind::Decision) => "Decision",
        Some(v1::PlanNodeKind::Hotfix) => "Hotfix",
        None => "Node",
    }
}

pub(super) fn follow_up_kind_label(kind: Option<i32>) -> &'static str {
    match kind.and_then(|k| v1::FollowUpKind::try_from(k).ok()) {
        Some(v1::FollowUpKind::CorrectnessEdge) => "Edge case",
        Some(v1::FollowUpKind::TestGap) => "Missing test",
        Some(v1::FollowUpKind::Invariant) => "Invariant",
        Some(v1::FollowUpKind::Cleanup) => "Cleanup",
        None => "Follow-up",
    }
}

pub(super) fn disposition_label(disposition: v1::TriageDisposition) -> &'static str {
    match disposition {
        v1::TriageDisposition::FixNow => "Fix now",
        v1::TriageDisposition::BoundLane => "Bound lane",
        v1::TriageDisposition::Deferred => "Deferred",
        v1::TriageDisposition::HotfixSpawned => "Hotfix spawned",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_node_title_and_follow_up_labels_strip_internal_jargon() {
        let titled = v1::PlanNode {
            id: "node-custom-lane".to_owned(),
            title: Some("Custom Sync Lane".to_owned()),
            ..Default::default()
        };
        assert_eq!(plan_node_title(&titled), "Custom Sync Lane");

        let untitled = v1::PlanNode {
            id: "node-fallback-marker".to_owned(),
            title: None,
            ..Default::default()
        };
        assert_eq!(plan_node_title(&untitled), "Fallback marker");

        assert_eq!(
            follow_up_kind_label(Some(v1::FollowUpKind::CorrectnessEdge as i32)),
            "Edge case"
        );
        assert_eq!(
            follow_up_kind_label(Some(v1::FollowUpKind::TestGap as i32)),
            "Missing test"
        );
        assert_eq!(
            follow_up_kind_label(Some(v1::FollowUpKind::Invariant as i32)),
            "Invariant"
        );
        assert_eq!(
            follow_up_kind_label(Some(v1::FollowUpKind::Cleanup as i32)),
            "Cleanup"
        );
        assert_eq!(follow_up_kind_label(None), "Follow-up");
    }
}
