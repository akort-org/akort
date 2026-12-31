// SPDX-License-Identifier: AGPL-3.0-only
use std::path::Path;

use akort_design_host::SourceWitness;
use akort_proto::v1::IssueCode;

use super::super::decide::waive_design_gate;
use super::super::native::{NativeBindingMeta, native_root_key, write_native_binding};
use super::super::{DesignSource, attach_design};
use super::*;
use crate::authz::agent_may_attach;
use crate::state::{AgentMeta, DaemonState, NodeMeta};
use crate::storage::run_detached;

const MISSION: &str = "m1";
const OTHER_MISSION: &str = "m2";
const ROOT: &str = "/work/tree";
const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn agent(state: &mut DaemonState, mission_id: &str, id: &str, parent: Option<&str>, role: &str) {
    let row = v1::Agent {
        parent_id: parent.map(str::to_owned),
        thread_id: format!("thread-{id}"),
        role_key: role.into(),
        ..Default::default()
    };
    state.tables.agents.insert(id.into(), row);
    let meta = AgentMeta {
        mission_id: mission_id.into(),
        ..Default::default()
    };
    state.internal.agents.insert(id.into(), meta);
}

fn step(state: &mut DaemonState, mission_id: &str, id: &str, owner: &str, done: bool) {
    let node = v1::PlanNode {
        id: id.into(),
        owner: owner.into(),
        structural_revision: 1,
        ..Default::default()
    };
    state.tables.plan_nodes.insert(id.into(), node);
    let meta = NodeMeta {
        mission_id: mission_id.into(),
        done,
        ..Default::default()
    };
    state.internal.nodes.insert(id.into(), meta);
}

#[test]
fn an_agent_may_attach_only_to_live_steps_it_owns_or_coordinates() {
    let mut state = DaemonState::default();
    for (id, parent, role) in [
        ("root", None, "root"),
        ("sub", Some("root"), "sub_coordinator"),
        ("lead", Some("sub"), "lead"),
        ("worker", Some("lead"), "implementer"),
        ("thinker", Some("lead"), "high_reasoning_implementer"),
        ("fanout", Some("lead"), "fanout"),
        ("reviewer", Some("lead"), "reviewer"),
        ("tester", Some("lead"), "tester"),
        ("researcher", Some("lead"), "researcher"),
        ("custom", Some("lead"), "my_own_role"),
        ("lead2", Some("root"), "lead"),
    ] {
        agent(&mut state, MISSION, id, parent, role);
    }
    agent(&mut state, OTHER_MISSION, "root2", None, "root");
    for owner in [
        "lead",
        "worker",
        "thinker",
        "fanout",
        "reviewer",
        "tester",
        "researcher",
        "custom",
        "lead2",
    ] {
        step(&mut state, MISSION, &format!("of-{owner}"), owner, false);
    }
    step(&mut state, MISSION, "of-nobody", "", false);
    step(&mut state, MISSION, "done", "worker", true);

    let cases = [
        ("root", "of-worker", true),
        ("root", "of-nobody", true),
        ("root", "done", false),
        ("sub", "of-lead", true),
        ("sub", "of-worker", true),
        ("sub", "of-lead2", false),
        ("sub", "of-nobody", false),
        ("sub", "done", false),
        ("lead", "of-lead", true),
        ("lead", "of-worker", true),
        ("lead", "of-lead2", false),
        ("lead", "of-nobody", false),
        ("lead", "done", false),
        ("lead2", "of-worker", false),
        ("worker", "of-worker", true),
        ("worker", "of-thinker", false),
        ("worker", "of-lead", false),
        ("worker", "of-nobody", false),
        ("worker", "done", false),
        ("thinker", "of-thinker", true),
        ("thinker", "of-worker", false),
        ("fanout", "of-fanout", false),
        ("reviewer", "of-reviewer", false),
        ("tester", "of-tester", false),
        ("researcher", "of-researcher", false),
        ("custom", "of-custom", false),
        ("root2", "of-worker", false),
        ("unknown", "of-worker", false),
    ];
    for (agent_id, node_id, expected) in cases {
        let node = &state.tables.plan_nodes[node_id];
        assert_eq!(
            agent_may_attach(&state, agent_id, MISSION, node),
            expected,
            "{agent_id} on {node_id}"
        );
    }
    let node = &state.tables.plan_nodes["of-worker"];
    assert!(!agent_may_attach(&state, "root2", OTHER_MISSION, node));
    let missing = v1::PlanNode {
        id: "missing".into(),
        owner: "worker".into(),
        ..Default::default()
    };
    assert!(!agent_may_attach(&state, "root", MISSION, &missing));
}

#[test]
fn only_the_design_gate_gets_a_hint() {
    let blocker = |kind: &str| v1::Ref {
        kind: kind.into(),
        id: "step-7".into(),
        ..Default::default()
    };
    let hint = design_gate_hint(&blocker("design_gate")).expect("a hint");
    assert!(hint.contains("step-7") && hint.contains("akort.attach_design"));
    assert_eq!(design_gate_hint(&blocker("design_capture")), None);
}

fn two_steps() -> DaemonState {
    let mut state = DaemonState::default();
    step(&mut state, MISSION, "open", "", false);
    step(&mut state, MISSION, "done", "", true);
    state
}

/// Runs `body` over a fresh ledger with the steps `open` and `done`, then asks for the folders.
fn roots_after(body: impl FnOnce(&mut Tx)) -> Result<BTreeSet<PathBuf>, Rejection> {
    run_detached(&mut two_steps(), "env", chrono::Utc::now(), |tx| {
        body(tx);
        roots_in_use(tx)
    })
    .expect("ledger")
}

fn attach_from(tx: &mut Tx, node_id: &str, root: &str) -> u64 {
    let source = DesignSource::Path("design/map.akd");
    let revision = attach_design(tx, node_id, source, DIGEST).expect("attach");
    let binding = NativeBindingMeta {
        project_id: "p1".into(),
        root: root.into(),
        repo_root: None,
        witness: SourceWitness::default(),
    };
    write_native_binding(tx, MISSION, node_id, revision, &binding).expect("binding");
    revision
}

fn assert_unknown(roots: Result<BTreeSet<PathBuf>, Rejection>) {
    let refused = roots.expect_err("the folder is unknown");
    assert_eq!(refused.code(), Some(IssueCode::Unsupported));
}

#[test]
fn only_current_designs_of_unfinished_steps_keep_their_folder() {
    let roots = roots_after(|tx| {
        attach_from(tx, "open", "/work/older");
        attach_from(tx, "open", ROOT);
        attach_from(tx, "done", "/work/done");
    });
    assert_eq!(
        roots.expect("roots"),
        BTreeSet::from([Path::new(ROOT).to_owned()])
    );
}

#[test]
fn external_designs_and_skips_need_no_folder() {
    let external = roots_after(|tx| {
        attach_design(tx, "open", DesignSource::External("figma:map"), DIGEST).expect("attach");
    });
    assert!(external.expect("roots").is_empty());

    let skipped = roots_after(|tx| {
        attach_from(tx, "open", ROOT);
        let owner = akort_daemon_kernel::identity::Actor::owner();
        waive_design_gate(tx, &owner, "open", 1, "no design needed").expect("skip");
    });
    assert!(skipped.expect("roots").is_empty());
}

#[test]
fn a_folder_that_cannot_be_read_is_an_error() {
    assert_unknown(roots_after(|tx| {
        attach_from(tx, "open", ROOT);
        tx.sql
            .execute_batch("ALTER TABLE meta RENAME TO hidden_meta")
            .expect("hide the ledger");
    }));
}

#[test]
fn a_missing_or_unreadable_source_is_an_error() {
    for sql in [
        "DELETE FROM meta WHERE key = ?1",
        "UPDATE meta SET value = 'not json' WHERE key = ?1",
    ] {
        assert_unknown(roots_after(|tx| {
            let revision = attach_from(tx, "open", ROOT);
            let changed = tx
                .sql
                .execute(sql, params![native_root_key(MISSION, "open", revision)])
                .expect("spoil");
            assert_eq!(changed, 1);
        }));
    }
}
