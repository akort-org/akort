use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryRequest {
    Projects,
    Threads {
        project_id: String,
        status: String,
        offset: usize,
    },
    Messages {
        thread_id: String,
        offset: usize,
    },
    Workspace {
        thread_id: String,
        offset: usize,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryResponse {
    Projects(Vec<HistoryProject>),
    Threads {
        rows: Vec<HistoryThread>,
        more: bool,
    },
    Messages {
        rows: Vec<HistoryMessage>,
        more: bool,
    },
    Workspace(HistoryWorkspace),
}

pub trait HistorySource: Send + Sync {
    fn load(&self, request: HistoryRequest) -> Result<HistoryResponse, String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryProject {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryThread {
    pub id: String,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryMessage {
    pub role: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HistoryWorkspace {
    pub selected_id: String,
    pub threads: Vec<HistoryTreeThread>,
    pub sections: Vec<HistorySection>,
    pub more: bool,
    pub plans: Vec<HistoryPlan>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HistoryPlan {
    pub id: String,
    pub title: String,
    pub state: String,
    pub revision: i64,
    pub review_state: String,
    pub compacted_count: i64,
    pub truncated_nodes: bool,
    pub nodes: Vec<HistoryPlanNode>,
    pub edges: Vec<HistoryPlanEdge>,
    pub findings: Vec<HistoryPlanFinding>,
    pub decisions: Vec<HistoryPlanDecision>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HistoryPlanNode {
    pub id: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    pub review_pending: bool,
    pub sort_key: i64,
    pub revision: i64,
    pub thread_id: Option<String>,
    pub done_via: Option<String>,
    pub head_sha: Option<String>,
    pub owned_files: Vec<String>,
    pub produces: Vec<String>,
    pub consumes: Vec<String>,
    pub spec: Option<String>,
    pub notes: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HistoryPlanEdge {
    pub prerequisite_id: String,
    pub dependent_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HistoryPlanFinding {
    pub id: String,
    pub severity: String,
    pub status: String,
    pub summary: String,
    pub node_id: Option<String>,
    pub source: String,
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HistoryPlanDecision {
    pub id: String,
    pub node_id: String,
    pub status: String,
    pub question: String,
    pub answer: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryTreeThread {
    pub id: String,
    pub title: String,
    pub status: String,
    pub parent_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistorySection {
    pub kind: String,
    pub title: String,
    pub rows: Vec<HistoryPanelRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPanelRow {
    pub title: String,
    pub detail: String,
    pub thread_id: Option<String>,
}

pub type SharedHistorySource = Arc<dyn HistorySource>;
