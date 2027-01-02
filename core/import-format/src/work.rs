// SPDX-License-Identifier: AGPL-3.0-only

//! Plans and todos of a chat. No field names a thread or an agent, so none can point at one that was not copied.

use akort_proto::v1::{FindingState, PlanNodeKind, Severity, TodoState, TriageDisposition};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub title: String,
    pub nodes: Vec<Node>,
    /// Pairs of places in `nodes`: the first must be done before the second.
    pub edges: Vec<(usize, usize)>,
    pub findings: Vec<Finding>,
    /// Decisions and finished steps, as one text.
    pub record: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    pub title: String,
    pub kind: PlanNodeKind,
    pub done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Its place in [`Plan::nodes`]; `None` if it belongs to the whole plan.
    pub node: Option<usize>,
    pub severity: Option<Severity>,
    pub state: FindingState,
    /// `None` while nobody decided about it.
    pub disposition: Option<TriageDisposition>,
    pub summary: String,
    pub reason: Option<String>,
    pub revisit_when: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Todo {
    pub title: String,
    pub state: TodoState,
    pub reason: Option<String>,
    pub unblock_when: Option<String>,
}
