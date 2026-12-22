//! Assignment of a review follow-up or failed check to its lane owner.

use akort_client::StoreSnapshot;

use super::labels::{follow_up_kind_label, plan_node_title};
use crate::v1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FollowupAssignment {
    pub(super) lane_id: String,
    pub(super) owner_agent_id: String,
    pub(super) owner_title: String,
    pub(super) thread_id: String,
    pub(super) subject_label: String,
    pub(super) detail_line: String,
    pub(super) message: String,
}

pub(super) fn build_followup_assignment(
    snapshot: &StoreSnapshot,
    lane_id: Option<&str>,
    selected_finding_id: Option<&str>,
    pr_checks: &[v1::PrCheck],
) -> Result<FollowupAssignment, String> {
    let Some(lane_id) = lane_id.filter(|id| !id.is_empty()) else {
        return Err("No plan lane selected".to_owned());
    };
    let Some(node) = snapshot.plan_nodes.get(lane_id) else {
        return Err("Selected plan lane is not available".to_owned());
    };
    let lane_title = plan_node_title(node);
    if node.owner.is_empty() {
        return Err(format!("No owner agent assigned to {lane_title}"));
    }
    let Some(owner) = snapshot.agents.get(&node.owner) else {
        return Err(format!(
            "Owner agent {} is not active in this thread",
            node.owner
        ));
    };
    if owner.thread_id.is_empty() {
        return Err(format!("Owner agent {} has no active thread", owner.title));
    }

    let selected_finding = selected_finding_id
        .and_then(|id| snapshot.findings.get(id))
        .filter(|f| f.lane_id.is_empty() || f.lane_id == lane_id);
    if let Some(finding) = selected_finding {
        let kind = follow_up_kind_label(finding.kind);
        let summary = finding.summary.trim();
        let sha_part = if finding.reviewed_sha.trim().is_empty() {
            String::new()
        } else {
            format!(" ({})", finding.reviewed_sha.trim())
        };
        return Ok(FollowupAssignment {
            lane_id: lane_id.to_owned(),
            owner_agent_id: node.owner.clone(),
            owner_title: owner.title.clone(),
            thread_id: owner.thread_id.clone(),
            subject_label: format!("{kind} · {lane_title}"),
            detail_line: summary.to_owned(),
            message: format!("Follow-up ({kind}) on {lane_title}{sha_part}: {summary}"),
        });
    }

    if let Some(failed) = pr_checks
        .iter()
        .find(|c| c.status == Some(v1::CheckStatus::Failure as i32))
    {
        let sha_part = if failed.head_sha.trim().is_empty() {
            String::new()
        } else {
            format!(" (head {})", failed.head_sha.trim())
        };
        let detail = format!("Check {} failed on {lane_title}{sha_part}.", failed.name);
        return Ok(FollowupAssignment {
            lane_id: lane_id.to_owned(),
            owner_agent_id: node.owner.clone(),
            owner_title: owner.title.clone(),
            thread_id: owner.thread_id.clone(),
            subject_label: failed.name.clone(),
            detail_line: detail.clone(),
            message: format!(
                "Investigate failing check {} on {lane_title}{sha_part}.",
                failed.name
            ),
        });
    }

    let fallback_finding = snapshot.untriaged(lane_id).into_iter().next().or_else(|| {
        snapshot
            .findings
            .values()
            .find(|f| f.lane_id == lane_id && !f.summary.trim().is_empty())
    });
    if let Some(finding) = fallback_finding {
        let kind = follow_up_kind_label(finding.kind);
        let summary = finding.summary.trim();
        let sha_part = if finding.reviewed_sha.trim().is_empty() {
            String::new()
        } else {
            format!(" ({})", finding.reviewed_sha.trim())
        };
        return Ok(FollowupAssignment {
            lane_id: lane_id.to_owned(),
            owner_agent_id: node.owner.clone(),
            owner_title: owner.title.clone(),
            thread_id: owner.thread_id.clone(),
            subject_label: format!("{kind} · {lane_title}"),
            detail_line: summary.to_owned(),
            message: format!("Follow-up ({kind}) on {lane_title}{sha_part}: {summary}"),
        });
    }

    Err(format!(
        "No failing check or open follow-up on {lane_title}"
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;
    use akort_client::shadow::atlas::ENV_LOCAL;

    #[test]
    fn followup_assignment_requires_real_owner_and_uses_real_finding_or_check() {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "node-sync".to_owned(),
            v1::PlanNode {
                id: "node-sync".to_owned(),
                title: Some("Sync worker".to_owned()),
                owner: "agent-sync".to_owned(),
                ..Default::default()
            },
        );
        let mut findings = BTreeMap::new();
        findings.insert(
            "finding-1".to_owned(),
            v1::Finding {
                r#ref: Some(v1::Ref {
                    kind: "finding".to_owned(),
                    id: "finding-1".to_owned(),
                    revision: 1,
                    environment_id: ENV_LOCAL.to_owned(),
                }),
                lane_id: "node-sync".to_owned(),
                reviewed_sha: "cafebabe".to_owned(),
                kind: Some(v1::FollowUpKind::Invariant as i32),
                summary: "Guard empty snapshot cursor before replay".to_owned(),
                ..Default::default()
            },
        );

        let without_owner = StoreSnapshot {
            plan_nodes: Arc::new(nodes.clone()),
            findings: Arc::new(findings.clone()),
            ..StoreSnapshot::default()
        };
        assert!(
            build_followup_assignment(&without_owner, Some("node-sync"), Some("finding-1"), &[])
                .is_err(),
            "missing owner agent in snapshot.agents must disable assignment"
        );

        let mut agents = BTreeMap::new();
        agents.insert(
            "agent-sync".to_owned(),
            v1::Agent {
                title: "Sync worker".to_owned(),
                thread_id: "thread-sync".to_owned(),
                ..Default::default()
            },
        );
        let with_owner = StoreSnapshot {
            plan_nodes: Arc::new(nodes),
            findings: Arc::new(findings),
            agents: Arc::new(agents),
            ..StoreSnapshot::default()
        };

        let assigned_finding =
            build_followup_assignment(&with_owner, Some("node-sync"), Some("finding-1"), &[])
                .expect("selected finding assigns cleanly");
        assert_eq!(assigned_finding.owner_agent_id, "agent-sync");
        assert_eq!(assigned_finding.thread_id, "thread-sync");
        assert!(
            assigned_finding
                .message
                .contains("Guard empty snapshot cursor before replay")
        );
        assert!(assigned_finding.message.contains("cafebabe"));
        assert!(!assigned_finding.message.contains("tests/replay.rs:184"));

        let failed_check = v1::PrCheck {
            name: "sync_cursor_monotonic".to_owned(),
            status: Some(v1::CheckStatus::Failure as i32),
            head_sha: "cafebabe".to_owned(),
            ..Default::default()
        };
        let assigned_check =
            build_followup_assignment(&with_owner, Some("node-sync"), None, &[failed_check])
                .expect("failing check assigns cleanly");
        assert!(assigned_check.message.contains("sync_cursor_monotonic"));
        assert!(!assigned_check.message.contains("tests/replay.rs:184"));
    }
}
