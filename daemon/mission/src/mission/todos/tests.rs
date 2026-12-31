use chrono::{TimeZone, Utc};

use super::*;
use crate::state::DaemonState;
use crate::storage::run_detached;

const CALLER: &str = "caller";
const CHILD: &str = "child";

fn world(body: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        for id in [CALLER, CHILD] {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", id, 1)),
                ..Default::default()
            });
        }
        tx.actor = CALLER;
        body(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("seed");
}

fn update(action: TodoAction, todo_id: &str, title: &str) -> v1::UpdateTodoRequest {
    v1::UpdateTodoRequest {
        meta: Some(v1::CommandMeta::default()),
        todo_id: todo_id.to_owned(),
        action: Some(action as i32),
        title: title.to_owned(),
        ..Default::default()
    }
}

fn add_for(agent: &str, title: &str) -> v1::UpdateTodoRequest {
    let mut request = update(TodoAction::Add, "", title);
    let meta = request.meta.as_mut().expect("meta");
    meta.target = Some(v1::Target {
        entity_id: Some(agent.to_owned()),
        ..Default::default()
    });
    // A new todo has no revision to compare.
    meta.expected_revision = 7;
    request
}

fn added(tx: &mut Tx, request: &v1::UpdateTodoRequest) -> v1::Todo {
    let result = update_todo(tx, request).expect("added").result;
    let id = result.expect("ref").id;
    tx.get::<v1::Todo>(&id).cloned().expect("todo")
}

fn code(refused: Decision) -> Option<IssueCode> {
    refused.expect_err("refused").code()
}

#[test]
fn a_new_todo_ends_the_list_of_its_agent() {
    world(|tx| {
        let first = added(tx, &update(TodoAction::Add, "", "one"));
        let second = added(tx, &add_for("", "two"));
        let other = added(tx, &add_for(CHILD, "theirs"));
        assert_eq!((first.agent_id.as_str(), first.ordinal), (CALLER, 1));
        assert_eq!((second.agent_id.as_str(), second.ordinal), (CALLER, 2));
        assert_eq!((other.agent_id.as_str(), other.ordinal), (CHILD, 1));
        assert_eq!(first.state, Some(TodoState::Pending as i32));
        assert_eq!(first.title, "one");
        assert_ne!(first.r#ref, second.r#ref);
    });
}

#[test]
fn a_todo_for_nobody_is_refused() {
    world(|tx| {
        let unknown = update_todo(tx, &add_for("ghost", "one"));
        assert_eq!(code(unknown), Some(IssueCode::NotFound));
        // The owner is no agent, so an empty target names nobody.
        tx.actor = "owner";
        let nobody = update_todo(tx, &update(TodoAction::Add, "", "one"));
        assert_eq!(code(nobody), Some(IssueCode::NotFound));
        assert!(tx.rows::<v1::Todo>().is_empty());
    });
}

#[test]
fn title_and_todo_id_are_taken_only_where_they_belong() {
    use TodoAction::{Add, Block, Cancel, Complete, Reopen, Start, Unblock};
    let limit = "t".repeat(MAX_TODO_TITLE_BYTES);
    let over = "t".repeat(MAX_TODO_TITLE_BYTES + 1);
    let mut table = vec![
        (Add, "", "t", true),
        (Add, "", limit.as_str(), true),
        (Add, "", "", false),
        (Add, "", "  ", false),
        (Add, "", over.as_str(), false),
        (Add, "todo-x", "t", false),
    ];
    for action in [Start, Complete, Block, Unblock, Cancel, Reopen] {
        table.push((action, "", "", false));
        table.push((action, "todo-x", "t", false));
    }
    for (action, todo_id, title, taken) in table {
        world(|tx| {
            let what = format!("{action:?} {todo_id:?} {}", title.len());
            let done = update_todo(tx, &update(action, todo_id, title));
            assert_eq!(done.is_ok(), taken, "{what}");
            if !taken {
                assert_eq!(code(done), Some(IssueCode::InvalidArgument), "{what}");
                assert!(tx.rows::<v1::Todo>().is_empty(), "{what}");
            }
        });
    }
}

#[test]
fn an_agent_has_at_most_two_hundred_open_todos() {
    world(|tx| {
        let first = added(tx, &add_for(CALLER, "first"));
        for _ in 1..MAX_OPEN_TODOS {
            added(tx, &add_for(CALLER, "more"));
        }
        let full = update_todo(tx, &add_for(CALLER, "one too many"));
        assert_eq!(code(full), Some(IssueCode::GateBlocked));
        added(tx, &add_for(CHILD, "another list"));

        let id = first.r#ref.expect("ref").id;
        let at = |action, expected_revision| {
            let mut request = update(action, &id, "");
            let meta = request.meta.as_mut().expect("meta");
            meta.expected_revision = expected_revision;
            request
        };
        update_todo(tx, &at(TodoAction::Complete, 1)).expect("completed");
        added(tx, &add_for(CALLER, "takes its place"));
        let reopened = update_todo(tx, &at(TodoAction::Reopen, 2));
        assert_eq!(code(reopened), Some(IssueCode::GateBlocked));
    });
}
