use akort_proto::v1::PlanNodeKind;

use super::{CommitDagContractInput, CommitDagEdgeInput, CommitDagInput, CommitDagNodeInput};

#[doc(hidden)]
pub fn commit_dag_edge_key(prerequisite_id: &str, dependent_id: &str) -> String {
    crate::plan_engine::edge_storage_key(prerequisite_id, dependent_id)
}

#[doc(hidden)]
pub fn node(id: &str, kind: PlanNodeKind, files: &[&str]) -> CommitDagNodeInput {
    CommitDagNodeInput {
        id: id.into(),
        title: format!("Node {id}"),
        kind,
        spec: None,
        summary: None,
        owned_files: files.iter().map(|f| (*f).to_owned()).collect(),
        repo_id: None,
    }
}

#[doc(hidden)]
pub fn edge(from: &str, to: &str, out: &str) -> CommitDagEdgeInput {
    CommitDagEdgeInput {
        prerequisite_id: from.into(),
        dependent_id: to.into(),
        required_output: out.into(),
        unlock_on: None,
    }
}

#[doc(hidden)]
pub fn contract(name: &str, pub_id: &str, ver: u64) -> CommitDagContractInput {
    CommitDagContractInput {
        name: name.into(),
        publisher_node_id: pub_id.into(),
        version: ver,
        signature_ref: None,
    }
}

#[doc(hidden)]
pub fn valid_dag(mission_id: &str, req_id: &str, dry_run: bool) -> CommitDagInput {
    CommitDagInput {
        mission_id: mission_id.to_owned(),
        repo_id: Some("atlas-app".into()),
        expected_revision: 0,
        client_request_id: req_id.to_owned(),
        nodes: vec![
            node("seam", PlanNodeKind::Seam, &["crates/core/src/lib.rs"]),
            node("lane-a", PlanNodeKind::Lane, &["crates/core/src/a.rs"]),
            node("lane-b", PlanNodeKind::Lane, &["crates/core/src/b.rs"]),
        ],
        edges: vec![
            edge("seam", "lane-a", "contract:core_api@>=1"),
            edge("seam", "lane-b", "contract:core_api@>=1"),
        ],
        contracts: vec![contract("core_api", "seam", 1)],
        dry_run,
        quote: None,
    }
}
