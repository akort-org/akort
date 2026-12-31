//! Adoption, access, gate and evidence badges for one plan node.

use std::collections::HashSet;

use akort_client::StoreSnapshot;

use crate::v1;
use akort_ui_kit::theme::{self, AgentState, Token};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanBadgeKind {
    AdoptAgent,
    CrossReadGrant,
    DesignGate,
    RequiresPr,
    Evidence,
    ExclusiveResource,
    ReviewRound,
    CodeReady,
    Rebased,
    NeedsReconcile,
    Reconciling,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanNodeBadge {
    pub kind: PlanBadgeKind,
    pub label: String,
    pub bg: Token,
    pub fg: Token,
}

pub(super) fn is_node_design_blocked(
    snapshot: &StoreSnapshot,
    mission_id: &str,
    node_id: &str,
) -> bool {
    snapshot.design_gate_needs.get(node_id).is_some_and(|need| {
        (mission_id.is_empty() || need.mission_id == mission_id) && need.block.is_some()
    })
}

fn design_gate_badge(
    snapshot: &StoreSnapshot,
    mission_id: &str,
    node_id: &str,
    stale: bool,
) -> Option<PlanNodeBadge> {
    let need = snapshot
        .design_gate_needs
        .get(node_id)
        .filter(|need| mission_id.is_empty() || need.mission_id == mission_id);
    let gate = snapshot.design_gates.get(node_id).filter(|gate| {
        if mission_id.is_empty() {
            return true;
        }
        if let Some(gate_mission) = gate
            .target
            .as_ref()
            .and_then(|target| target.mission_id.as_deref())
            .filter(|id| !id.is_empty())
        {
            return gate_mission == mission_id;
        }
        need.is_some()
    });
    let (base, bg, fg) = if let Some(block) = need.and_then(|need| need.block) {
        match block {
            v1::DesignGateBlock::NoDesign => (
                "Needs a design",
                theme::STATUS_WARN,
                AgentState::NeedsYou.color(),
            ),
            v1::DesignGateBlock::AwaitingReview => (
                "Design to review",
                theme::STATUS_WARN,
                AgentState::NeedsYou.color(),
            ),
            v1::DesignGateBlock::ChangesRequested => (
                "Changes requested",
                theme::STATUS_RED,
                AgentState::Failed.color(),
            ),
            v1::DesignGateBlock::StepChanged => (
                "Step changed",
                theme::STATUS_WARN,
                AgentState::NeedsYou.color(),
            ),
            v1::DesignGateBlock::FilesChanged => (
                "Files changed",
                theme::STATUS_RED,
                AgentState::Failed.color(),
            ),
            v1::DesignGateBlock::RecordMismatch => (
                "Attach again",
                theme::STATUS_RED,
                AgentState::Failed.color(),
            ),
        }
    } else if let Some(gate) = gate {
        match gate
            .state
            .and_then(|raw| v1::DesignGateState::try_from(raw).ok())
        {
            Some(v1::DesignGateState::Approved) => (
                "Design approved",
                theme::STATUS_POSITIVE,
                AgentState::Running.color(),
            ),
            Some(v1::DesignGateState::Waived) => (
                "Review skipped",
                theme::STATUS_BLUE,
                AgentState::Waiting.color(),
            ),
            Some(v1::DesignGateState::Revise) => (
                "Changes requested, optional",
                theme::STATUS_BLUE,
                AgentState::Waiting.color(),
            ),
            Some(v1::DesignGateState::Pending) | None => (
                "Design to review, optional",
                theme::STATUS_BLUE,
                AgentState::Waiting.color(),
            ),
        }
    } else {
        return None;
    };
    let mut label = base.to_owned();
    if need.is_some_and(|need| need.unverified) {
        label.push_str(" · files not checked");
    }
    if stale {
        label.push_str(" · updating");
    }
    Some(PlanNodeBadge {
        kind: PlanBadgeKind::DesignGate,
        label,
        bg,
        fg,
    })
}

pub fn node_wave4_badges(snapshot: &StoreSnapshot, node: &v1::PlanNode) -> Vec<PlanNodeBadge> {
    node_wave4_badges_for_mission(snapshot, "", node, false)
}

pub fn node_wave4_badges_for_mission(
    snapshot: &StoreSnapshot,
    mission_id: &str,
    node: &v1::PlanNode,
    stale: bool,
) -> Vec<PlanNodeBadge> {
    let mut badges = Vec::new();

    if let Some(adoption) = snapshot.plan_adoption(&node.id) {
        let short_sha: String = adoption.adopted_at_sha.trim().chars().take(7).collect();
        let short_sha = if short_sha.is_empty() {
            "unknown".to_owned()
        } else {
            short_sha
        };
        let dirty = adoption.dirty_snapshot_ref.is_some();
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::AdoptAgent,
            label: if dirty {
                format!("Adopted · {short_sha} · dirty")
            } else {
                format!("Adopted · {short_sha}")
            },
            bg: theme::STATUS_BLUE,
            fg: theme::ACCENT,
        });
    }

    let owner_thread_id = (!node.owner.is_empty())
        .then(|| snapshot.agents.get(&node.owner))
        .flatten()
        .map(|agent| agent.thread_id.as_str())
        .filter(|thread_id| !thread_id.is_empty());
    let mut grant_refs: HashSet<&str> = HashSet::new();
    for (key, grant) in snapshot.thread_read_grants.iter() {
        if grant.revoked_at.is_some() {
            continue;
        }
        let grants_owner = !node.owner.is_empty() && grant.grantee_id == node.owner;
        let grants_owner_thread = owner_thread_id.is_some_and(|tid| tid == grant.thread_id);
        if !grants_owner && !grants_owner_thread {
            continue;
        }
        let ref_id = grant
            .r#ref
            .as_ref()
            .map(|r| r.id.as_str())
            .unwrap_or(key.as_str());
        grant_refs.insert(ref_id);
    }
    if !grant_refs.is_empty() {
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::CrossReadGrant,
            label: format!("Cross-read · {}", grant_refs.len()),
            bg: theme::STATUS_PURPLE,
            fg: theme::ACCENT,
        });
    }

    if let Some(badge) = design_gate_badge(snapshot, mission_id, &node.id, stale) {
        badges.push(badge);
    }

    if node.requires_pr == Some(true) {
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::RequiresPr,
            label: "PR required".to_owned(),
            bg: theme::RAISED,
            fg: theme::BODY,
        });
    }

    if node.evidence_revision > 0 {
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::Evidence,
            label: format!("Evidence v{}", node.evidence_revision),
            bg: theme::STATUS_POSITIVE,
            fg: AgentState::Running.color(),
        });
    }

    if let Some(res) = node
        .exclusive_resource
        .as_deref()
        .filter(|res| !res.is_empty())
    {
        badges.push(PlanNodeBadge {
            kind: PlanBadgeKind::ExclusiveResource,
            label: format!("Exclusive · {res}"),
            bg: theme::STATUS_PURPLE,
            fg: AgentState::Queued.color(),
        });
    }

    badges
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::*;
    use crate::plan::card::dag_card_border_color;

    #[test]
    fn node_wave4_badges_and_border_colors_are_semantic() {
        let node = v1::PlanNode {
            id: "node-1".to_owned(),
            owner: "agent-1".to_owned(),
            requires_pr: Some(true),
            evidence_revision: 2,
            exclusive_resource: Some("ios".to_owned()),
            ..Default::default()
        };
        let snapshot = StoreSnapshot {
            agents: Arc::new(BTreeMap::from([(
                "agent-1".to_owned(),
                v1::Agent {
                    thread_id: "thread-1".to_owned(),
                    ..Default::default()
                },
            )])),
            plan_adoptions: Arc::new(BTreeMap::from([(
                "node-1".to_owned(),
                v1::PlanAdoption {
                    node_id: "node-1".to_owned(),
                    agent_id: "agent-1".to_owned(),
                    adopted_at_sha: "abcdef123456".to_owned(),
                    dirty_snapshot_ref: None,
                    ..Default::default()
                },
            )])),
            thread_read_grants: Arc::new(BTreeMap::from([(
                "g1".to_owned(),
                v1::ThreadReadGrant {
                    grantee_id: "agent-1".to_owned(),
                    thread_id: "thread-1".to_owned(),
                    ..Default::default()
                },
            )])),
            design_gates: Arc::new(BTreeMap::from([(
                "node-1".to_owned(),
                v1::DesignGate {
                    state: Some(v1::DesignGateState::Revise as i32),
                    ..Default::default()
                },
            )])),
            plan_nodes: Arc::new(BTreeMap::from([("node-1".to_owned(), node.clone())])),
            ..Default::default()
        };
        let badges = node_wave4_badges(&snapshot, &node);
        assert_eq!(badges[0].kind, PlanBadgeKind::AdoptAgent);
        assert_eq!(badges[0].label, "Adopted · abcdef1");
        assert_eq!(badges[1].kind, PlanBadgeKind::CrossReadGrant);
        assert_eq!(badges[1].label, "Cross-read · 1");
        assert_eq!(badges[2].label, "Changes requested, optional");
        for state in AgentState::ALL {
            let expected = if state == AgentState::NeedsYou {
                theme::BORDER_AMBER
            } else {
                theme::CARD_EDGE
            };
            assert_eq!(dag_card_border_color(state, false, false), expected);
            assert_eq!(
                dag_card_border_color(state, true, false),
                theme::BORDER_AMBER
            );
            assert_eq!(
                dag_card_border_color(state, false, true),
                theme::BORDER_AMBER
            );
        }
    }
}
