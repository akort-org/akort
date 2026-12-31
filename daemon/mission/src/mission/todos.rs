use akort_proto::v1;
use akort_proto::v1::{IssueCode, TodoAction, TodoState};

use crate::error::{Rejection, invalid, issue, not_found};
use crate::ledger::{bump, enum_field, expect_revision, meta, revision};
use crate::storage::{Accepted, Decision, Tx};

const MAX_TODO_TITLE_BYTES: usize = 512;
const MAX_OPEN_TODOS: usize = 200;

#[doc(hidden)]
pub fn update_todo(tx: &mut Tx, request: &v1::UpdateTodoRequest) -> Decision {
    let action: TodoAction = enum_field("action", request.action)?;
    if action == TodoAction::Add {
        return add_todo(tx, request);
    }
    if request.todo_id.is_empty() {
        return Err(invalid().with_reason("Name the todo to change in todo_id."));
    }
    if !request.title.is_empty() {
        return Err(invalid().with_reason("A title is only taken when a todo is added."));
    }
    let mut todo = tx
        .get::<v1::Todo>(&request.todo_id)
        .cloned()
        .ok_or_else(not_found)?;
    expect_revision(&request.meta, revision(&todo.r#ref))?;
    let current: TodoState = enum_field("todo.state", todo.state)?;
    let next = match (action, current) {
        (TodoAction::Start, TodoState::Pending | TodoState::Blocked) => TodoState::InProgress,
        (TodoAction::Complete, TodoState::Pending | TodoState::InProgress) => TodoState::Done,
        (TodoAction::Block, TodoState::Pending | TodoState::InProgress) => {
            if request.reason.as_deref().unwrap_or_default().is_empty() {
                return Err(invalid());
            }
            TodoState::Blocked
        }
        (TodoAction::Unblock, TodoState::Blocked) => TodoState::Pending,
        (TodoAction::Cancel, TodoState::Pending | TodoState::InProgress | TodoState::Blocked) => {
            TodoState::Cancelled
        }
        (TodoAction::Reopen, TodoState::Done | TodoState::Cancelled) => {
            admit_open_todo(tx, &todo.agent_id)?;
            TodoState::Pending
        }
        _ => return Err(issue(IssueCode::GateBlocked)),
    };
    todo.state = Some(next as i32);
    todo.reason = request.reason.clone();
    todo.unblock_when = request.unblock_when.clone();
    let rev = bump(&mut todo.r#ref);
    let result = todo.r#ref.clone();
    tx.put(todo);
    Ok(Accepted::completed(rev, result))
}

/// `ADD`: a new todo at the end of the target agent's list, the caller's own by default.
fn add_todo(tx: &mut Tx, request: &v1::UpdateTodoRequest) -> Decision {
    if !request.todo_id.is_empty() {
        return Err(invalid().with_reason("Leave todo_id out: the daemon names a new todo."));
    }
    if request.title.trim().is_empty() || request.title.len() > MAX_TODO_TITLE_BYTES {
        return Err(invalid().with_reason("A todo needs a title of 1 to 512 bytes."));
    }
    let target = meta(&request.meta)?.target.as_ref();
    let agent_id = target
        .and_then(|target| target.entity_id.as_deref())
        .filter(|id| !id.is_empty())
        .unwrap_or(tx.actor)
        .to_owned();
    if tx.get::<v1::Agent>(&agent_id).is_none() {
        return Err(not_found().with_reason("The todo names no known agent."));
    }
    admit_open_todo(tx, &agent_id)?;
    let last = todos_of(tx, &agent_id).map(|todo| todo.ordinal).max();
    let id = tx.next_id("todo");
    let todo = v1::Todo {
        r#ref: Some(tx.make_ref("todos", &id, 1)),
        agent_id,
        ordinal: last.map_or(1, |last| last + 1),
        title: request.title.clone(),
        state: Some(TodoState::Pending as i32),
        reason: request.reason.clone(),
        unblock_when: request.unblock_when.clone(),
    };
    let result = todo.r#ref.clone();
    tx.put(todo);
    Ok(Accepted::completed(1, result))
}

fn todos_of<'t>(tx: &'t Tx<'_>, agent_id: &'t str) -> impl Iterator<Item = &'t v1::Todo> {
    let todos = tx.rows::<v1::Todo>().values();
    todos.filter(move |todo| todo.agent_id == agent_id)
}

/// Refuses one more open todo once the agent's list is full.
fn admit_open_todo(tx: &Tx, agent_id: &str) -> Result<(), Rejection> {
    let closed = [TodoState::Done as i32, TodoState::Cancelled as i32];
    let open = todos_of(tx, agent_id)
        .filter(|todo| !todo.state.is_some_and(|state| closed.contains(&state)))
        .count();
    if open < MAX_OPEN_TODOS {
        return Ok(());
    }
    Err(issue(IssueCode::GateBlocked).with_reason(&format!(
        "This agent already has {MAX_OPEN_TODOS} open todos. Complete or cancel some first."
    )))
}

#[cfg(test)]
mod tests;
