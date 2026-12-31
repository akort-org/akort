//! Who may attach a design to which step.

use akort_daemon_kernel::identity::Actor;
use akort_proto::v1;

use super::roles::{agent_command, spawn_tree};
use crate::authz::actions::CommandAction;
use crate::authz::command::authorize_command_with_sql;
use crate::authz::roles::{CanonicalRole, effective_role_class};
use crate::state::{DaemonState, NodeMeta};

const NO_TOOL: Result<(), &str> = Err("attach_design capability required");
const NO_STEP: Result<(), &str> = Err("attach_design requires target node_id");
const REFUSED: Result<(), &str> =
    Err("attach_design is limited to live steps the caller owns or coordinates");

fn step(state: &mut DaemonState, mission_id: &str, id: &str, owner: &str, done: bool) {
    let node = v1::PlanNode {
        id: id.to_owned(),
        owner: owner.to_owned(),
        ..Default::default()
    };
    state.tables.plan_nodes.insert(id.to_owned(), node);
    let meta = NodeMeta {
        mission_id: mission_id.to_owned(),
        done,
        ..Default::default()
    };
    state.internal.nodes.insert(id.to_owned(), meta);
}

/// `spawn_tree` plus one agent of every other role; each agent owns the live step `of-<agent>`.
fn plan_state() -> DaemonState {
    let extra = [
        ("researcher", "researcher", "lead"),
        ("reviewer", "reviewer", "lead"),
        ("spec-reviewer", "spec_reviewer", "lead"),
        ("tester", "tester", "lead"),
        ("watcher", "watcher", "root"),
        ("custom", "my_own_role", "lead"),
    ];
    let mut state = spawn_tree(&extra);
    let agents: Vec<String> = state.tables.agents.keys().cloned().collect();
    for agent in agents {
        step(&mut state, "m1", &format!("of-{agent}"), &agent, false);
    }
    step(&mut state, "m1", "unowned", "", false);
    step(&mut state, "m1", "done", "implementer", true);
    step(&mut state, "m2", "foreign", "implementer", false);
    state
}

fn attach(
    state: &DaemonState,
    sql: Option<&rusqlite::Connection>,
    caller: (&str, CanonicalRole),
    node_id: Option<&str>,
) -> Result<(), String> {
    let target = v1::Target {
        node_id: node_id.map(str::to_owned),
        ..Default::default()
    };
    agent_command(state, sql, caller, &CommandAction::AttachDesign, &target).map_err(|status| {
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        status.message().to_owned()
    })
}

fn ledger() -> rusqlite::Connection {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE custom_role_bases (role_key TEXT PRIMARY KEY, base_role TEXT NOT NULL);",
    )
    .unwrap();
    conn
}

fn configure(conn: &rusqlite::Connection, role_key: &str, config: &str) {
    conn.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
        [&format!("role.config.{role_key}"), config],
    )
    .unwrap();
}

const ROOT: (&str, CanonicalRole) = ("root", CanonicalRole::Root);
const SUB: (&str, CanonicalRole) = ("sub", CanonicalRole::SubCoordinator);
const LEAD: (&str, CanonicalRole) = ("lead", CanonicalRole::Lead);
const OTHER_LEAD: (&str, CanonicalRole) = ("other-lead", CanonicalRole::Lead);
const WORKER: (&str, CanonicalRole) = ("implementer", CanonicalRole::Implementer);
const HRI: (&str, CanonicalRole) = ("hri", CanonicalRole::HighReasoningImplementer);

#[test]
fn agents_attach_to_live_steps_they_own_or_coordinate() {
    let state = plan_state();
    for (caller, node_id, expected) in [
        (ROOT, "of-implementer", Ok(())),
        (ROOT, "of-other-lead", Ok(())),
        (ROOT, "unowned", Ok(())),
        (SUB, "of-sub", Ok(())),
        (SUB, "of-implementer", Ok(())),
        (SUB, "of-other-lead", REFUSED),
        (SUB, "unowned", REFUSED),
        (LEAD, "of-lead", Ok(())),
        (LEAD, "of-implementer", Ok(())),
        (LEAD, "of-sub", REFUSED),
        (LEAD, "of-other-lead", REFUSED),
        (LEAD, "unowned", REFUSED),
        (OTHER_LEAD, "of-implementer", REFUSED),
        (WORKER, "of-implementer", Ok(())),
        (WORKER, "of-hri", REFUSED),
        (WORKER, "of-lead", REFUSED),
        (WORKER, "unowned", REFUSED),
        (HRI, "of-hri", Ok(())),
        (HRI, "of-implementer", REFUSED),
    ] {
        assert_eq!(
            attach(&state, None, caller, Some(node_id)),
            expected.map_err(str::to_owned),
            "{caller:?} {node_id}"
        );
    }
}

#[test]
fn done_missing_and_foreign_steps_are_refused_alike() {
    let state = plan_state();
    for caller in [ROOT, SUB, LEAD, WORKER, HRI] {
        for node_id in ["done", "no-such-step", "foreign"] {
            assert_eq!(
                attach(&state, None, caller, Some(node_id)),
                REFUSED.map_err(str::to_owned),
                "{caller:?} {node_id}"
            );
        }
        for node_id in [None, Some("")] {
            assert_eq!(
                attach(&state, None, caller, node_id),
                NO_STEP.map_err(str::to_owned),
                "{caller:?}"
            );
        }
    }
}

#[test]
fn every_other_role_is_refused_even_on_its_own_step() {
    let state = plan_state();
    for (agent, role) in [
        ("fanout", CanonicalRole::Fanout),
        ("researcher", CanonicalRole::Researcher),
        ("reviewer", CanonicalRole::Reviewer),
        ("spec-reviewer", CanonicalRole::SpecReviewer),
        ("tester", CanonicalRole::Tester),
        ("watcher", CanonicalRole::Watcher),
    ] {
        assert_eq!(
            attach(&state, None, (agent, role), Some(&format!("of-{agent}"))),
            NO_TOOL.map_err(str::to_owned),
            "{agent}"
        );
    }
}

#[test]
fn a_custom_role_is_refused_whatever_its_base() {
    let state = plan_state();
    let conn = ledger();
    configure(&conn, "my_own_role", "{}");
    let class = || effective_role_class(&conn, "my_own_role").expect("configured role");
    assert_eq!(class(), CanonicalRole::Researcher);
    assert_eq!(
        attach(&state, Some(&conn), ("custom", class()), Some("of-custom")),
        NO_TOOL.map_err(str::to_owned)
    );
    for (base, role) in [
        ("implementer", CanonicalRole::Implementer),
        ("lead", CanonicalRole::Lead),
    ] {
        conn.execute(
            "INSERT OR REPLACE INTO custom_role_bases (role_key, base_role) VALUES ('my_own_role', ?1)",
            [base],
        )
        .unwrap();
        assert_eq!(class(), role);
        assert_eq!(
            attach(&state, Some(&conn), ("custom", class()), Some("of-custom")),
            REFUSED.map_err(str::to_owned),
            "{base}"
        );
    }
}

#[test]
fn a_role_narrowed_below_attach_design_is_refused() {
    let state = plan_state();
    for (caller, role_key) in [
        (ROOT, "root"),
        (SUB, "sub_coordinator"),
        (LEAD, "lead"),
        (WORKER, "implementer"),
        (HRI, "high_reasoning_implementer"),
    ] {
        let conn = ledger();
        let own_step = format!("of-{}", caller.0);
        let result = || attach(&state, Some(&conn), caller, Some(&own_step));
        assert_eq!(result(), Ok(()), "{role_key}");
        configure(
            &conn,
            role_key,
            r#"{"allowed_builtin_tools":["plan_read"]}"#,
        );
        assert_eq!(result(), NO_TOOL.map_err(str::to_owned), "{role_key}");
        configure(
            &conn,
            role_key,
            r#"{"allowed_builtin_tools":["attach_design"]}"#,
        );
        assert_eq!(result(), Ok(()), "{role_key}");
    }
}

#[test]
fn the_owner_and_a_paired_device_stay_allowed() {
    let state = plan_state();
    let target = v1::Target {
        node_id: Some("of-implementer".to_owned()),
        ..Default::default()
    };
    for actor in [Actor::owner(), Actor::device("owner", "phone")] {
        let result =
            authorize_command_with_sql(None, &state, &actor, &CommandAction::AttachDesign, &target);
        assert!(result.is_ok(), "{actor:?}: {result:?}");
    }
}
