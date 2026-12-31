use akort_proto::v1;

use super::roles::{agent_command, spawn_tree};
use crate::authz::actions::CommandAction;
use crate::authz::roles::CanonicalRole;
use crate::state::{AgentMeta, DaemonState};

/// `spawn_tree` plus one worker in mission `m2` and one todo of `implementer`.
fn todo_state() -> DaemonState {
    let mut state = spawn_tree(&[("foreign", "implementer", "")]);
    state.internal.agents.insert(
        "foreign".to_owned(),
        AgentMeta {
            mission_id: "m2".to_owned(),
            ..Default::default()
        },
    );
    state.tables.todos.insert(
        "todo".to_owned(),
        v1::Todo {
            agent_id: "implementer".to_owned(),
            ..Default::default()
        },
    );
    state
}

fn update_todo(
    state: &DaemonState,
    sql: Option<&rusqlite::Connection>,
    caller: (&str, CanonicalRole),
    todo_id: &str,
    entity_id: Option<&str>,
) -> Result<(), String> {
    agent_command(
        state,
        sql,
        caller,
        &CommandAction::UpdateTodo {
            todo_id: todo_id.to_owned(),
        },
        &v1::Target {
            entity_id: entity_id.map(str::to_owned),
            ..Default::default()
        },
    )
    .map_err(|status| {
        assert_eq!(status.code(), tonic::Code::PermissionDenied);
        status.message().to_owned()
    })
}

const ROOT: (&str, CanonicalRole) = ("root", CanonicalRole::Root);
const SUB: (&str, CanonicalRole) = ("sub", CanonicalRole::SubCoordinator);
const LEAD: (&str, CanonicalRole) = ("lead", CanonicalRole::Lead);
const FANOUT: (&str, CanonicalRole) = ("fanout", CanonicalRole::Fanout);
const WORKER: (&str, CanonicalRole) = ("implementer", CanonicalRole::Implementer);

const SUBTREE: Result<(), &str> = Err("lead todo_update restricted to own subtree");
const OWN: Result<(), &str> = Err("worker may only update its own todos");
const CROSS: Result<(), &str> = Err("cross-mission todo update denied");
const NO_TOOL: Result<(), &str> = Err("todo_update capability required");
const UNKNOWN: Result<(), &str> = Err("todo agent not found");

#[test]
fn todo_creation_follows_the_callers_reach() {
    let state = todo_state();
    for (caller, agent, expected) in [
        (LEAD, None, Ok(())),
        (LEAD, Some(""), Ok(())),
        (LEAD, Some("lead"), Ok(())),
        (LEAD, Some("implementer"), Ok(())),
        (LEAD, Some("other-lead"), SUBTREE),
        (LEAD, Some("sub"), SUBTREE),
        (LEAD, Some("foreign"), CROSS),
        (LEAD, Some("nobody"), UNKNOWN),
        (LEAD, Some(" "), UNKNOWN),
        (SUB, Some("implementer"), Ok(())),
        (SUB, Some("other-lead"), SUBTREE),
        (WORKER, None, Ok(())),
        (WORKER, Some("implementer"), Ok(())),
        (WORKER, Some("hri"), OWN),
        (WORKER, Some("lead"), OWN),
        (WORKER, Some("foreign"), CROSS),
        (WORKER, Some("nobody"), UNKNOWN),
        (ROOT, None, Ok(())),
        (ROOT, Some("other-lead"), Ok(())),
        (ROOT, Some("implementer"), Ok(())),
        (ROOT, Some("foreign"), CROSS),
        (ROOT, Some("nobody"), UNKNOWN),
        (ROOT, Some("todo"), UNKNOWN),
    ] {
        assert_eq!(
            update_todo(&state, None, caller, "", agent),
            expected.map_err(str::to_owned),
            "{caller:?} {agent:?}"
        );
    }
}

#[test]
fn todo_creation_requires_the_todo_update_capability() {
    let state = todo_state();
    assert_eq!(
        update_todo(&state, None, FANOUT, "", None),
        NO_TOOL.map_err(str::to_owned)
    );
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .unwrap();
    assert_eq!(update_todo(&state, Some(&conn), LEAD, "", None), Ok(()));
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('role.config.lead', ?1)",
        [r#"{"allowed_builtin_tools":["plan_read"]}"#],
    )
    .unwrap();
    assert_eq!(
        update_todo(&state, Some(&conn), LEAD, "", None),
        NO_TOOL.map_err(str::to_owned)
    );
}

#[test]
fn updates_of_an_existing_todo_keep_their_checks() {
    let state = todo_state();
    for (caller, todo, agent, expected) in [
        (WORKER, "todo", None, Ok(())),
        (WORKER, "todo", Some("todo"), Ok(())),
        (LEAD, "todo", Some("implementer"), Ok(())),
        (LEAD, "todo", Some("lead"), Err("todo target mismatch")),
        (LEAD, "missing", None, Err("todo not found")),
        (LEAD, " ", None, Err("todo not found")),
        (
            ("hri", CanonicalRole::HighReasoningImplementer),
            "todo",
            None,
            OWN,
        ),
        (("other-lead", CanonicalRole::Lead), "todo", None, SUBTREE),
        (ROOT, "todo", None, Ok(())),
    ] {
        assert_eq!(
            update_todo(&state, None, caller, todo, agent),
            expected.map_err(str::to_owned),
            "{caller:?} {todo} {agent:?}"
        );
    }
}
