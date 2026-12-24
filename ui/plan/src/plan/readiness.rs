//! Which lane the plan acts on and whether it can land.

use akort_client::StoreSnapshot;

use super::labels::plan_node_title;
use crate::v1;
use akort_ui_session::session::DesktopSession;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LandLaneTarget {
    pub(super) lane_id: String,
    pub(super) lane_title: String,
    pub(super) head_sha: String,
}

pub(super) fn lane_untriaged_count(session: &DesktopSession, lane_id: &str) -> usize {
    session.snapshot.untriaged(lane_id).len()
}

pub(super) fn associated_pr_for_lane<'a>(
    snapshot: &'a StoreSnapshot,
    lane_id: &str,
) -> Option<&'a v1::PullRequest> {
    let node_gate_id = snapshot
        .plan_nodes
        .get(lane_id)
        .and_then(|n| n.gate_ref.as_ref())
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty());
    snapshot.prs.values().find(|pr| {
        pr.lane_id == lane_id
            || pr.gate_ref.as_ref().is_some_and(|r| {
                !r.id.is_empty() && (r.id == lane_id || node_gate_id == Some(r.id.as_str()))
            })
    })
}

fn is_landable_kind(kind: Option<i32>) -> bool {
    matches!(
        kind.and_then(|k| v1::PlanNodeKind::try_from(k).ok()),
        Some(v1::PlanNodeKind::Lane | v1::PlanNodeKind::Build | v1::PlanNodeKind::Review)
    )
}

pub(super) fn resolve_active_plan_lane_id(
    snapshot: &StoreSnapshot,
    selected_lane_id: Option<&str>,
    selected_agent_id: Option<&str>,
    selected_pr_id: &str,
) -> Option<String> {
    if let Some(id) = selected_lane_id
        && snapshot.plan_nodes.contains_key(id)
    {
        return Some(id.to_owned());
    }
    if let Some(agent_id) = selected_agent_id
        && let Some((node_id, _)) = snapshot
            .plan_nodes
            .iter()
            .find(|(_, node)| !node.owner.is_empty() && node.owner == agent_id)
    {
        return Some(node_id.clone());
    }
    if !selected_pr_id.is_empty()
        && let Some(pr) = snapshot.prs.get(selected_pr_id)
        && !pr.lane_id.is_empty()
        && snapshot.plan_nodes.contains_key(&pr.lane_id)
    {
        return Some(pr.lane_id.clone());
    }
    if let Some(pr) = snapshot
        .prs
        .values()
        .find(|p| !p.lane_id.is_empty() && snapshot.plan_nodes.contains_key(&p.lane_id))
    {
        return Some(pr.lane_id.clone());
    }
    if let Some(gate_lane) = snapshot
        .lane_gates
        .keys()
        .find(|id| snapshot.plan_nodes.contains_key(*id))
    {
        return Some(gate_lane.clone());
    }
    if let Some(finding) = snapshot
        .findings
        .values()
        .find(|f| !f.lane_id.is_empty() && snapshot.plan_nodes.contains_key(&f.lane_id))
    {
        return Some(finding.lane_id.clone());
    }
    snapshot
        .plan_nodes
        .iter()
        .find(|(_, n)| is_landable_kind(n.kind))
        .or_else(|| snapshot.plan_nodes.iter().next())
        .map(|(id, _)| id.clone())
}

pub(super) fn resolve_lane_head_sha(snapshot: &StoreSnapshot, lane_id: &str) -> Option<String> {
    associated_pr_for_lane(snapshot, lane_id)
        .map(|p| p.head_sha.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            snapshot
                .lane_gates
                .get(lane_id)
                .map(|g| g.head_sha.as_str())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            snapshot
                .plan_nodes
                .get(lane_id)
                .and_then(|n| n.reviewed_sha.as_deref())
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
}

pub(super) fn plan_land_readiness(
    snapshot: &StoreSnapshot,
    lane_id: Option<&str>,
) -> Result<LandLaneTarget, String> {
    let Some(lane_id) = lane_id.filter(|id| !id.is_empty()) else {
        return Err("Blocked: no plan lane selected".to_owned());
    };
    let Some(node) = snapshot.plan_nodes.get(lane_id) else {
        return Err("Blocked: selected lane not found in plan".to_owned());
    };
    let lane_title = plan_node_title(node);
    let untriaged = snapshot.untriaged(lane_id).len();
    if untriaged > 0 {
        return Err(format!(
            "Blocked: triage {untriaged} review follow-up{} before landing",
            if untriaged == 1 { "" } else { "s" }
        ));
    }
    let Some(gate) = snapshot.lane_gates.get(lane_id) else {
        return Err(format!(
            "Blocked: lane gate for {lane_title} is not verified yet"
        ));
    };
    if !gate.eligible || gate.blocker_count > 0 {
        if gate.blocker_count > 0 {
            return Err(format!(
                "Blocked: {} gate blocker{} on {lane_title}",
                gate.blocker_count,
                if gate.blocker_count == 1 { "" } else { "s" }
            ));
        }
        return Err(format!("Blocked: lane gate for {lane_title} is not ready"));
    }
    let pr_head = associated_pr_for_lane(snapshot, lane_id)
        .map(|p| p.head_sha.as_str())
        .filter(|s| !s.is_empty());
    let gate_head = (!gate.head_sha.is_empty()).then_some(gate.head_sha.as_str());
    if let (Some(ph), Some(gh)) = (pr_head, gate_head)
        && ph != gh
    {
        return Err(format!(
            "Blocked: lane gate for {lane_title} is stale for head {ph}"
        ));
    }
    let Some(head_sha) = pr_head.or(gate_head) else {
        return Err(format!(
            "Blocked: no head commit SHA associated with {lane_title}"
        ));
    };
    Ok(LandLaneTarget {
        lane_id: lane_id.to_owned(),
        lane_title,
        head_sha: head_sha.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[test]
    fn plan_land_readiness_requires_bound_lane_head_sha_and_affirmative_gate() {
        let empty = StoreSnapshot::default();
        assert_eq!(resolve_active_plan_lane_id(&empty, None, None, ""), None);
        assert!(plan_land_readiness(&empty, None).is_err());

        let mut nodes = BTreeMap::new();
        nodes.insert(
            "node-sync".to_owned(),
            v1::PlanNode {
                id: "node-sync".to_owned(),
                title: Some("Sync worker".to_owned()),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: "agent-sync".to_owned(),
                ..Default::default()
            },
        );
        let mut prs = BTreeMap::new();
        prs.insert(
            "pr-77".to_owned(),
            v1::PullRequest {
                lane_id: "node-sync".to_owned(),
                number: 77,
                head_sha: "deadbeef".to_owned(),
                ..Default::default()
            },
        );
        let no_gate = StoreSnapshot {
            plan_nodes: Arc::new(nodes.clone()),
            prs: Arc::new(prs.clone()),
            ..StoreSnapshot::default()
        };
        assert_eq!(
            resolve_active_plan_lane_id(&no_gate, None, None, "pr-77").as_deref(),
            Some("node-sync")
        );
        let err = plan_land_readiness(&no_gate, Some("node-sync"))
            .expect_err("absent LaneGate must block landing");
        assert!(err.contains("not verified"));

        let mut ready_gates = BTreeMap::new();
        ready_gates.insert(
            "node-sync".to_owned(),
            v1::LaneGate {
                eligible: true,
                blocker_count: 0,
                head_sha: "deadbeef".to_owned(),
                ..Default::default()
            },
        );
        let ready = StoreSnapshot {
            plan_nodes: Arc::new(nodes.clone()),
            prs: Arc::new(prs),
            lane_gates: Arc::new(ready_gates.clone()),
            ..StoreSnapshot::default()
        };
        assert_eq!(
            plan_land_readiness(&ready, Some("node-sync")),
            Ok(LandLaneTarget {
                lane_id: "node-sync".to_owned(),
                lane_title: "Sync worker".to_owned(),
                head_sha: "deadbeef".to_owned(),
            })
        );

        let no_sha_gate = BTreeMap::from([(
            "node-sync".to_owned(),
            v1::LaneGate {
                eligible: true,
                blocker_count: 0,
                head_sha: String::new(),
                ..Default::default()
            },
        )]);
        let missing_sha = StoreSnapshot {
            plan_nodes: Arc::new(nodes),
            lane_gates: Arc::new(no_sha_gate),
            ..StoreSnapshot::default()
        };
        let err = plan_land_readiness(&missing_sha, Some("node-sync"))
            .expect_err("missing head SHA must never fall back to HEAD_248");
        assert!(err.contains("head commit SHA"));
    }
}
