use akort_proto::v1;
use akort_proto::v1::IssueCode;

use crate::error::{invalid, issue, not_found};
use crate::ledger::{bump, enum_field, expect_revision, revision};
use crate::storage::{Accepted, Decision, Tx};

#[doc(hidden)]
pub fn update_todo(tx: &mut Tx, request: &v1::UpdateTodoRequest) -> Decision {
    use v1::{TodoAction, TodoState};
    let mut todo = tx
        .get::<v1::Todo>(&request.todo_id)
        .cloned()
        .ok_or_else(not_found)?;
    expect_revision(&request.meta, revision(&todo.r#ref))?;
    let action: TodoAction = enum_field("action", request.action)?;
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
        (TodoAction::Reopen, TodoState::Done | TodoState::Cancelled) => TodoState::Pending,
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
