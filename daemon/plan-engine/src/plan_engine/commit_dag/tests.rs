use std::sync::Arc;

use akort_proto::v1::{self, IssueCode, PlanNodeKind};

use super::test_support::{commit_dag_edge_key, contract, edge, node, valid_dag};
use super::types::MAX_HINT_BYTES;
use super::*;
use crate::plan_engine::pipelining::CodeReady;
use crate::plan_engine::shape;
use crate::state::{AgentMeta, MissionMeta, NodeMeta, NodeSpecMeta};
use crate::test_support::ENV_LOCAL;

fn add_mission(state: &mut DaemonState, mission_id: &str) {
    state.tables.missions.insert(
        mission_id.to_owned(),
        v1::Mission {
            r#ref: Some(v1::Ref {
                kind: "missions".into(),
                id: mission_id.to_owned(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            project_id: format!("proj-{mission_id}"),
            owner_epoch: 1,
            ..Default::default()
        },
    );
    state.internal.missions.insert(
        mission_id.to_owned(),
        MissionMeta {
            owner_epoch: 1,
            owner_environment_id: ENV_LOCAL.into(),
            ..Default::default()
        },
    );
}
fn base_state(mission_id: &str) -> DaemonState {
    let mut state = DaemonState::default();
    add_mission(&mut state, mission_id);
    state
}
fn unlock_edge(from: &str, to: &str, out: &str, unlock_on: &str) -> CommitDagEdgeInput {
    CommitDagEdgeInput {
        unlock_on: Some(unlock_on.into()),
        ..edge(from, to, out)
    }
}
fn add_existing_node(
    state: &mut DaemonState,
    mission: &str,
    id: &str,
    kind: PlanNodeKind,
    owner: &str,
) {
    state.tables.plan_nodes.insert(
        id.into(),
        v1::PlanNode {
            id: id.into(),
            revision: 1,
            kind: Some(kind as i32),
            owner: owner.into(),
            ..Default::default()
        },
    );
    state.internal.nodes.insert(
        id.into(),
        NodeMeta {
            mission_id: mission.into(),
            repo_id: "atlas-app".into(),
            ..Default::default()
        },
    );
}
fn add_agent(state: &mut DaemonState, aid: &str, role: &str, mission: &str) {
    state.tables.agents.insert(
        aid.into(),
        v1::Agent {
            r#ref: Some(v1::Ref {
                kind: "agents".into(),
                id: aid.into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            role_key: role.into(),
            state: Some(v1::AgentState::Running as i32),
            ..Default::default()
        },
    );
    state.internal.agents.insert(
        aid.into(),
        AgentMeta {
            mission_id: mission.into(),
            ..Default::default()
        },
    );
}

#[test]
fn rejects_cycle_overlap_shape_cas_and_unauthorized_actors() {
    let mut state = base_state("m1");
    add_agent(&mut state, "imp-1", "implementer", "m1");
    let imp = Actor::agent("tok-1", "imp-1", "implementer", "m1", 1, 1);
    let CommitDagOutcome::Rejected(denied) =
        evaluate_dry_run(None, &state, &imp, &valid_dag("m1", "req-deny", true), 0)
    else {
        panic!("deny")
    };
    assert_eq!(denied.code, IssueCode::PermissionDenied);
    let CommitDagOutcome::Rejected(b_denied) = evaluate_dry_run(
        None,
        &state,
        &Actor::bridge("b1", "p1"),
        &valid_dag("m1", "req-b", true),
        0,
    ) else {
        panic!("bridge")
    };
    assert_eq!(b_denied.code, IssueCode::PermissionDenied);

    let mut cyc = valid_dag("m1", "req-cycle", true);
    cyc.edges
        .push(edge("lane-a", "seam", "contract:core_api@>=1"));
    let CommitDagOutcome::Rejected(r) = evaluate_dry_run(None, &state, &Actor::owner(), &cyc, 0)
    else {
        panic!("cycle")
    };
    assert_eq!(r.code, IssueCode::InvalidArgument);
    assert_eq!(r.diagnostics[0]["code"], "cycle");
    assert!(r.next_step.hint.len() <= MAX_HINT_BYTES);
    assert_eq!(
        r.next_step.recommended_tool.as_deref(),
        Some("akort.plan_manage")
    );

    let mut ov = valid_dag("m1", "req-ov", true);
    ov.nodes[2].owned_files = vec!["crates/core/src/a.rs".into()];
    let CommitDagOutcome::Rejected(r) = evaluate_dry_run(None, &state, &Actor::owner(), &ov, 0)
    else {
        panic!("overlap")
    };
    assert_eq!(r.code, IssueCode::GateBlocked);
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d["code"] == "concurrent_file_overlap")
    );

    ov.contracts.push(contract("lane_a_out", "lane-a", 1));
    ov.edges
        .push(edge("lane-a", "lane-b", "contract:lane_a_out@>=1"));
    let CommitDagOutcome::Accepted(ok) = evaluate_dry_run(None, &state, &Actor::owner(), &ov, 0)
    else {
        panic!("ordered")
    };
    assert_eq!(ok.ready_node_ids, vec!["seam"]);
    assert_eq!(ok.metrics.critical_path, 3);

    let mut bad_shape = valid_dag("m1", "req-shape", true);
    bad_shape.nodes[1]
        .owned_files
        .push("crates/core/src/daemon.rs".into());
    let CommitDagOutcome::Rejected(r) =
        evaluate_dry_run(None, &state, &Actor::owner(), &bad_shape, 0)
    else {
        panic!("shape")
    };
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d["code"] == "hub_file_outside_seam")
    );

    let mut bad_cas = valid_dag("m1", "req-cas", true);
    bad_cas.expected_revision = 2;
    let CommitDagOutcome::Rejected(r) =
        evaluate_dry_run(None, &state, &Actor::owner(), &bad_cas, 0)
    else {
        panic!("cas")
    };
    assert_eq!(r.code, IssueCode::RevisionConflict);
    assert_eq!(r.current_revision, Some(0));
}

#[test]
fn p1_1_combined_graph_planned_files_and_p2_3_build_contract_validation() {
    let mut state = base_state("m1");
    for id in ["a", "b"] {
        add_existing_node(&mut state, "m1", id, PlanNodeKind::Lane, "");
    }
    state.tables.contracts.insert(
        "m1:ab".into(),
        v1::Contract {
            r#ref: Some(v1::Ref {
                kind: "contracts".into(),
                id: "m1:ab".into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            name: "ab".into(),
            publisher_node_id: "a".into(),
            version: 1,
            mission_id: "m1".into(),
            ..Default::default()
        },
    );
    state.tables.edges.insert(
        commit_dag_edge_key("a", "b"),
        v1::Edge {
            r#ref: Some(v1::Ref {
                kind: "edges".into(),
                id: commit_dag_edge_key("a", "b"),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            prerequisite_id: "a".into(),
            dependent_id: "b".into(),
            required_output: "contract:ab@>=1".into(),
        },
    );
    // Deferred planned_owned_files on existing node `b` must be visible to both validate_plan and commit_dag.
    state.internal.node_specs.insert(
        "b".into(),
        NodeSpecMeta {
            repo_id: "atlas-app".into(),
            planned_owned_files: vec!["src/planned.rs".into()],
            ..Default::default()
        },
    );

    let shape_val = shape::validate_plan(&state, "m1").expect("validate_plan");
    assert_eq!(shape_val["metrics"]["ownership_entries"], 1);

    let cyc = CommitDagInput {
        mission_id: "m1".into(),
        repo_id: Some("atlas-app".into()),
        expected_revision: 0,
        client_request_id: "req-comb-cyc".into(),
        nodes: vec![node("c", PlanNodeKind::Lane, &["src/c.rs"])],
        edges: vec![
            edge("b", "c", "contract:bc@>=1"),
            edge("c", "a", "contract:ca@>=1"),
        ],
        contracts: vec![contract("bc", "b", 1), contract("ca", "c", 1)],
        quote: None,
        dry_run: true,
    };
    let CommitDagOutcome::Rejected(r) = evaluate_dry_run(None, &state, &Actor::owner(), &cyc, 0)
    else {
        panic!("expected combined cycle rejection")
    };
    assert_eq!(r.diagnostics[0]["code"], "cycle");

    // Concurrent overlap with existing node `b`'s deferred planned_owned_files must be rejected!
    let ov = CommitDagInput {
        mission_id: "m1".into(),
        repo_id: Some("atlas-app".into()),
        expected_revision: 0,
        client_request_id: "req-planned-ov".into(),
        nodes: vec![node("c", PlanNodeKind::Lane, &["src/planned.rs"])],
        edges: vec![],
        contracts: vec![],
        quote: None,
        dry_run: true,
    };
    let CommitDagOutcome::Rejected(r) = evaluate_dry_run(None, &state, &Actor::owner(), &ov, 0)
    else {
        panic!("expected planned overlap rejection")
    };
    assert_eq!(r.code, IssueCode::GateBlocked);
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d["code"] == "concurrent_file_overlap")
    );

    // P2 #3: explicit `contract:` requirement on Build edge is validated; empty remains allowed.
    let bad_build = CommitDagInput {
        mission_id: "m1".into(),
        repo_id: Some("atlas-app".into()),
        expected_revision: 0,
        client_request_id: "req-bad-build".into(),
        nodes: vec![node("bld", PlanNodeKind::Build, &[])],
        edges: vec![edge("b", "bld", "contract:missing_api@>=1")],
        contracts: vec![],
        quote: None,
        dry_run: true,
    };
    let CommitDagOutcome::Rejected(r) =
        evaluate_dry_run(None, &state, &Actor::owner(), &bad_build, 0)
    else {
        panic!("expected build explicit contract rejection")
    };
    assert!(
        r.diagnostics
            .iter()
            .any(|d| d["code"] == "edge_without_contract")
    );

    let ok_build = CommitDagInput {
        edges: vec![edge("b", "bld", "")],
        ..bad_build
    };
    let CommitDagOutcome::Accepted(ok) =
        evaluate_dry_run(None, &state, &Actor::owner(), &ok_build, 0)
    else {
        panic!("expected empty build edge accepted")
    };
    assert_eq!(ok.metrics.critical_path, 3);
}

#[test]
fn a_stored_edge_without_a_contract_does_not_refuse_new_work() {
    let mut state = base_state("m1");
    for id in ["a", "b"] {
        add_existing_node(&mut state, "m1", id, PlanNodeKind::Lane, "");
    }
    state.tables.edges.insert(
        "e1".into(),
        v1::Edge {
            prerequisite_id: "a".into(),
            dependent_id: "b".into(),
            ..Default::default()
        },
    );
    let input = |edges| CommitDagInput {
        mission_id: "m1".into(),
        repo_id: Some("atlas-app".into()),
        expected_revision: 0,
        client_request_id: "req-stored-edge".into(),
        nodes: vec![node("c", PlanNodeKind::Lane, &["src/c.rs"])],
        edges,
        contracts: vec![],
        quote: None,
        dry_run: true,
    };
    let run = |edges| evaluate_dry_run(None, &state, &Actor::owner(), &input(edges), 0);

    let CommitDagOutcome::Accepted(ok) = run(vec![]) else {
        panic!("a new node next to a stored edge must be accepted")
    };
    assert_eq!(ok.metrics.edge_count, 1, "the stored edge still counts");

    let CommitDagOutcome::Rejected(r) = run(vec![edge("b", "c", "")]) else {
        panic!("a new edge still needs a contract")
    };
    assert_eq!(r.diagnostics.len(), 1);
    assert_eq!(r.diagnostics[0]["code"], "edge_without_contract");
    assert_eq!(r.diagnostics[0]["prerequisite_id"], "b");

    let closing = vec![
        edge("b", "c", "contract:cb@>=1"),
        edge("c", "a", "contract:cc@>=1"),
    ];
    let CommitDagOutcome::Rejected(r) = run(closing) else {
        panic!("a cycle through a stored edge must be rejected")
    };
    assert_eq!(r.diagnostics[0]["code"], "cycle");
}

#[test]
fn a_contract_from_another_node_never_satisfies_a_stored_edge() {
    let mut state = base_state("m1");
    for id in ["a", "b", "x", "y"] {
        add_existing_node(&mut state, "m1", id, PlanNodeKind::Lane, "");
    }
    for (id, from, to, output) in [("e1", "a", "b", "contract:api@>=1"), ("e2", "x", "y", "")] {
        let stored = v1::Edge {
            prerequisite_id: from.into(),
            dependent_id: to.into(),
            required_output: output.into(),
            ..Default::default()
        };
        state.tables.edges.insert(id.into(), stored);
    }
    let run = |publisher: &str| {
        let input = CommitDagInput {
            mission_id: "m1".into(),
            repo_id: Some("atlas-app".into()),
            expected_revision: 0,
            client_request_id: "req-publisher".into(),
            nodes: vec![node("c", PlanNodeKind::Lane, &["src/c.rs"])],
            edges: vec![],
            contracts: vec![contract("api", publisher, 1)],
            quote: None,
            dry_run: true,
        };
        evaluate_dry_run(None, &state, &Actor::owner(), &input, 0)
    };
    let CommitDagOutcome::Rejected(r) = run("c") else {
        panic!("node c must not publish what b expects from a")
    };
    assert_eq!(r.diagnostics.len(), 1, "{:?}", r.diagnostics);
    assert_eq!(r.diagnostics[0]["prerequisite_id"], "a");
    let CommitDagOutcome::Accepted(_) = run("a") else {
        panic!("the expected publisher is accepted")
    };
}

#[test]
fn p1_2_injective_edge_keys_and_p1_3_subtree_authz_and_foreign_redaction() {
    assert_ne!(
        commit_dag_edge_key("a-b", "c"),
        commit_dag_edge_key("a", "b-c")
    );

    let mut state = base_state("m1");
    add_mission(&mut state, "m2");
    for (aid, role, mission) in [
        ("lead-1", "lead", "m1"),
        ("other-lead", "lead", "m1"),
        ("foreign-agent", "lead", "m2"),
    ] {
        add_agent(&mut state, aid, role, mission);
    }
    add_existing_node(
        &mut state,
        "m1",
        "foreign-node-in-m1",
        PlanNodeKind::Lane,
        "other-lead",
    );
    add_existing_node(
        &mut state,
        "m2",
        "secret-m2-node",
        PlanNodeKind::Lane,
        "foreign-agent",
    );
    state.tables.file_locks.insert(
        "atlas-app:src/secret/classified_m2.rs".into(),
        v1::FileLock {
            r#ref: Some(v1::Ref {
                kind: "file_locks".into(),
                id: "atlas-app:src/secret/classified_m2.rs".into(),
                revision: 1,
                environment_id: ENV_LOCAL.into(),
            }),
            repo_id: "atlas-app".into(),
            canonical_path: "src/secret/classified_m2.rs".into(),
            holder_lane_id: "secret-m2-node".into(),
            ownership_version: 1,
            ..Default::default()
        },
    );

    let lead = Actor::agent("tok-lead", "lead-1", "lead", "m1", 1, 1);
    let cross_subtree_edge = CommitDagInput {
        mission_id: "m1".into(),
        repo_id: Some("atlas-app".into()),
        expected_revision: 0,
        client_request_id: "req-sub-e".into(),
        nodes: vec![node("mine", PlanNodeKind::Lane, &["src/mine.rs"])],
        edges: vec![edge("foreign-node-in-m1", "mine", "contract:c@>=1")],
        contracts: vec![],
        quote: None,
        dry_run: true,
    };
    let CommitDagOutcome::Rejected(r) =
        evaluate_dry_run(None, &state, &lead, &cross_subtree_edge, 0)
    else {
        panic!("expected subtree edge denied")
    };
    assert_eq!(r.code, IssueCode::PermissionDenied);

    let cross_subtree_contract = CommitDagInput {
        client_request_id: "req-sub-c".into(),
        edges: vec![],
        contracts: vec![contract("hijack", "foreign-node-in-m1", 1)],
        ..cross_subtree_edge.clone()
    };
    let CommitDagOutcome::Rejected(r) =
        evaluate_dry_run(None, &state, &lead, &cross_subtree_contract, 0)
    else {
        panic!("expected subtree contract denied")
    };
    assert_eq!(r.code, IssueCode::PermissionDenied);

    let foreign_overlap = CommitDagInput {
        client_request_id: "req-redact".into(),
        nodes: vec![node("mine", PlanNodeKind::Seam, &["src/secret/"])],
        edges: vec![],
        contracts: vec![],
        ..cross_subtree_edge
    };
    let CommitDagOutcome::Rejected(r) = evaluate_dry_run(None, &state, &lead, &foreign_overlap, 0)
    else {
        panic!("expected foreign overlap rejected")
    };
    assert_eq!(r.code, IssueCode::GateBlocked);
    let diag = &r.diagnostics[0];
    assert_eq!(diag["node_b"], "<redacted>");
    assert_eq!(diag["path_b"], "<redacted>");
    let serialized = serde_json::to_string(&r).unwrap();
    assert!(!serialized.contains("secret-m2-node"), "{serialized}");
    assert!(!serialized.contains("classified_m2.rs"), "{serialized}");
}

#[test]
fn p1_4_rejects_spoofed_repo_ids() {
    let state = base_state("m1");
    let mut spoof = valid_dag("m1", "req-spoof", true);
    spoof.nodes[2].repo_id = Some("other-repo".into());
    let CommitDagOutcome::Rejected(r) = evaluate_dry_run(None, &state, &Actor::owner(), &spoof, 0)
    else {
        panic!("expected spoofed repo_id rejected")
    };
    assert_eq!(r.code, IssueCode::InvalidArgument);
    assert!(r.detail.contains("canonical repo_id"), "{}", r.detail);
}

const LEGACY_REQUEST: &str = concat!(
    r#"{"mission_id":"m1","repo_id":"atlas-app","expected_revision":0,"#,
    r#""nodes":[{"id":"p","title":"Node p","kind":"seam","spec":null,"summary":null,"owned_files":["src/p.rs"],"repo_id":null}],"#,
    r#""edges":[{"prerequisite_id":"p","dependent_id":"n","required_output":"contract:api@>=1"}],"#,
    r#""contracts":[{"name":"api","publisher_node_id":"p","version":1,"signature_ref":null}]}"#,
);

#[test]
fn canonical_bytes_without_unlock_on_are_unchanged() {
    let mut input = CommitDagInput {
        nodes: vec![node("p", PlanNodeKind::Seam, &["src/p.rs"])],
        edges: vec![edge("p", "n", "contract:api@>=1")],
        contracts: vec![contract("api", "p", 1)],
        ..valid_dag("m1", "req", false)
    };
    let bytes = |input: &CommitDagInput| {
        String::from_utf8(canonical_request_bytes(input).expect("bytes")).expect("utf8")
    };
    assert_eq!(bytes(&input), LEGACY_REQUEST);

    input.edges[0].unlock_on = Some("code_ready".into());
    assert_eq!(
        bytes(&input),
        LEGACY_REQUEST.replace(
            r#""contract:api@>=1"}"#,
            r#""contract:api@>=1","unlock_on":"code_ready"}"#
        )
    );

    input.edges[0].unlock_on = None;
    input.quote = Some("build the login page".into());
    let quoted = LEGACY_REQUEST.trim_end_matches('}').to_owned();
    assert_eq!(
        bytes(&input),
        quoted + r#","quote":"build the login page"}"#
    );
}

#[test]
fn a_bearer_in_the_quote_is_masked_in_the_request_bytes() {
    let bearer = "akort-agent:0198b1c0-7d1e-7000-8000-000000000001";
    let input = CommitDagInput {
        quote: Some(format!("use {bearer} for it")),
        ..valid_dag("m1", "req", false)
    };
    let bytes = String::from_utf8(canonical_request_bytes(&input).expect("bytes")).expect("utf8");
    assert!(
        bytes.contains(r#""quote":"use [redacted] for it""#),
        "{bytes}"
    );
}

/// `p` marked code-ready with contract `api` v1, `d` done, `r` running, `u` untouched.
fn pipelined_state() -> DaemonState {
    let mut state = base_state("m1");
    for id in ["p", "d", "r", "u"] {
        add_existing_node(&mut state, "m1", id, PlanNodeKind::Lane, "");
    }
    state.internal.nodes.modify("d", |meta| meta.done = true);
    state.internal.nodes.modify("r", |meta| meta.running = true);
    for (name, publisher) in [("api", "p"), ("done_api", "d"), ("u_api", "u")] {
        state.tables.contracts.insert(
            format!("m1:{name}"),
            v1::Contract {
                name: name.into(),
                publisher_node_id: publisher.into(),
                version: 1,
                mission_id: "m1".into(),
                ..Default::default()
            },
        );
    }
    Arc::make_mut(&mut state.internal.pipelining).nodes.insert(
        "p".into(),
        CodeReady {
            code_ready: true,
            sha: "a".repeat(40),
            branch: None,
            final_sha: None,
        },
    );
    state
}

fn pipelined_dag(edges: Vec<CommitDagEdgeInput>) -> CommitDagInput {
    CommitDagInput {
        nodes: ["n1", "n2", "n3", "n4"]
            .map(|id| node(id, PlanNodeKind::Lane, &[]))
            .to_vec(),
        edges,
        contracts: vec![],
        ..valid_dag("m1", "req-pipe", true)
    }
}

#[test]
fn code_ready_edges_unlock_on_the_mark_and_verified_edges_on_done() {
    let state = pipelined_state();
    let dag = pipelined_dag(vec![
        unlock_edge("p", "n1", "contract:api@>=1", "code_ready"),
        edge("p", "n2", "contract:api@>=1"),
        unlock_edge("u", "n3", "contract:u_api@>=1", "code_ready"),
        unlock_edge("p", "n4", "contract:api@>=1", "code_ready"),
        unlock_edge("d", "n4", "contract:done_api@>=1", "verified"),
    ]);
    let CommitDagOutcome::Accepted(ok) = evaluate_dry_run(None, &state, &Actor::owner(), &dag, 0)
    else {
        panic!("accepted")
    };
    assert_eq!(ok.ready_node_ids, vec!["n1", "n4"]);
}

#[test]
fn bad_unlock_on_and_launched_dependents_are_diagnosed() {
    let state = pipelined_state();
    let long = "é".repeat(100);
    let dag = pipelined_dag(vec![
        unlock_edge("p", "n1", "contract:api@>=1", &long),
        unlock_edge("p", "r", "contract:api@>=1", "code_ready"),
        unlock_edge("p", "d", "contract:api@>=1", "code_ready"),
        unlock_edge("p", "u", "contract:api@>=1", "code_ready"),
    ]);
    let CommitDagOutcome::Rejected(r) = evaluate_dry_run(None, &state, &Actor::owner(), &dag, 0)
    else {
        panic!("rejected")
    };
    assert_eq!(r.code, IssueCode::InvalidArgument);
    assert_eq!((r.diagnostics.len(), r.diagnostics_total), (3, 3));
    assert_eq!(
        r.diagnostics[0],
        serde_json::json!({
            "code": "invalid_unlock_on", "severity": "error",
            "detail": "unlock_on must be verified or code_ready",
            "prerequisite_id": "p", "dependent_id": "n1",
            "value": "é".repeat(60), "allowed": ["verified", "code_ready"],
        })
    );
    for (diagnostic, dependent) in r.diagnostics[1..].iter().zip(["r", "d"]) {
        assert_eq!(diagnostic["code"], "unlock_on_launched_dependent");
        assert_eq!(diagnostic["prerequisite_id"], "p");
        assert_eq!(diagnostic["dependent_id"], dependent);
    }
    assert!(r.next_step.hint.contains("unlock_on"));
    assert!(r.next_step.hint.len() <= MAX_HINT_BYTES);

    let default_edges = pipelined_dag(vec![
        edge("p", "r", "contract:api@>=1"),
        unlock_edge("p", "d", "contract:api@>=1", "verified"),
    ]);
    assert!(matches!(
        evaluate_dry_run(None, &state, &Actor::owner(), &default_edges, 0),
        CommitDagOutcome::Accepted(_)
    ));
}

#[test]
fn unlock_on_diagnostics_are_bounded_with_an_exact_total() {
    let state = pipelined_state();
    let ids: Vec<String> = (0..200).map(|i| format!("{i:0>120}")).collect();
    let dag = CommitDagInput {
        nodes: ids
            .iter()
            .map(|id| node(id, PlanNodeKind::Lane, &[]))
            .collect(),
        edges: ids
            .iter()
            .map(|id| unlock_edge("p", id, "contract:api@>=1", "nope"))
            .collect(),
        ..pipelined_dag(vec![])
    };
    let CommitDagOutcome::Rejected(r) = evaluate_dry_run(None, &state, &Actor::owner(), &dag, 0)
    else {
        panic!("rejected")
    };
    assert_eq!(r.diagnostics_total, 200);
    assert!(r.diagnostics_truncated && !r.diagnostics.is_empty());
    assert!(
        serde_json::to_string(&r.diagnostics).unwrap().len()
            <= shape::MAX_VALIDATE_RESPONSE_BYTES / 2 + 1
    );
}
