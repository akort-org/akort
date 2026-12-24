//! Progress status of a plan edge.

use crate::v1;
use akort_ui_kit::theme::{self, AgentState, Token};
use akort_ui_session::session::DesktopSession;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EdgeStatus {
    Satisfied,
    Live,
    Waiting,
}

impl EdgeStatus {
    pub(super) const fn color(self) -> Token {
        match self {
            Self::Satisfied => theme::PATH,
            Self::Live => AgentState::Running.color(),
            Self::Waiting => theme::EDGE,
        }
    }

    pub(super) const fn label(self) -> &'static str {
        match self {
            Self::Satisfied => "Satisfied",
            Self::Live => "Live",
            Self::Waiting => "Waiting",
        }
    }
}

pub(super) fn derive_edge_status(
    session: &DesktopSession,
    prerequisite_id: &str,
    dependent_id: &str,
) -> EdgeStatus {
    let Some(prereq) = session.snapshot.plan_nodes.get(prerequisite_id) else {
        return EdgeStatus::Waiting;
    };
    let prereq_approved = prereq.verdict == Some(v1::Verdict::Approve as i32);
    let prereq_owner = session
        .agent(&prereq.owner)
        .and_then(DesktopSession::agent_state);
    let dep_owner = session
        .snapshot
        .plan_nodes
        .get(dependent_id)
        .and_then(|d| session.agent(&d.owner))
        .and_then(DesktopSession::agent_state);

    if prereq_approved
        && (prereq.kind == Some(v1::PlanNodeKind::Seam as i32)
            || prereq_owner == Some(AgentState::Done))
    {
        EdgeStatus::Satisfied
    } else if prereq_approved
        || prereq_owner == Some(AgentState::Running)
        || dep_owner == Some(AgentState::Running)
    {
        EdgeStatus::Live
    } else {
        EdgeStatus::Waiting
    }
}
