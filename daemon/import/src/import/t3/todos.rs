// SPDX-License-Identifier: AGPL-3.0-only
//! Reads fork todos, with the native todo list as the fallback, and the proposed plan of a root.

#[cfg(test)]
mod tests;

use akort_proto::v1::TodoState;
use rusqlite::Row;
use rusqlite::types::ValueRef;
use serde_json::Value;

use super::reader::{Query, ReadError, Reader, id_sql};
use super::threads::bounds::{
    Count, Losses, MAX_COUNTED_ROWS, TITLE_BYTES, count_rows, window_sql,
};
use super::threads::sql::clip_sql;
use crate::import::UNSCRUBBED_MIGRATION_REDACTED;
use crate::import::snapshots::{MigrationTurn, clip_clean, scrub_title, scrubbed_turn};
use crate::import::source::{clip, scrub_session_text};
use crate::import::umcode::{AgentSlot, LoadedTodo, SYSTEM_ROLE};

/// A larger JSON payload is reported and not parsed.
pub(super) const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const MAX_TODOS: usize = 1_000;
const MAX_TODO_TITLE_BYTES: usize = 200;
const MAX_NOTE_BYTES: usize = 4_096;
const NOTE_READ_BYTES: usize = 4_608;
const MAX_PLAN_TEXT_BYTES: usize = 32 * 1024;
const UNTITLED: &str = "Untitled todo";

const FORK_TODOS_FILTER: &str = "FROM fork_orch_todos WHERE thread_id = ?1 AND NOT (status = 'dropped' AND close_reason IS 'handed_up')";
/// Filter and order of each read, the most important first; every order follows an index.
const FORK_TODO_READS: [(&str, &str); 3] = [
    ("status IN ('pending', 'in_progress')", "sort_key, id"),
    ("status NOT IN ('pending', 'in_progress', 'dropped')", "id"),
    ("status = 'dropped'", "id"),
];

#[derive(Debug, Default)]
pub(super) struct ReadTodos {
    pub todos: Vec<LoadedTodo>,
    /// Rows beyond the read limit.
    pub unread: usize,
    /// A list exists whose stored text cannot be read.
    pub unreadable: bool,
}

/// The newest proposed plan; `unreadable` when one exists whose stored text cannot be read.
#[derive(Debug, Default)]
pub(super) struct ProposedPlan {
    pub turn: Option<MigrationTurn>,
    pub unreadable: bool,
}

/// Todos of one V2 thread; a source is None when its database or table is missing.
pub(super) fn read_todos(
    fork: Option<&Reader<'_>>,
    main: Option<&Reader<'_>>,
    thread_id: &str,
    agent: AgentSlot,
) -> Result<ReadTodos, ReadError> {
    let ForkRows {
        rows,
        live,
        mut unread,
    } = match fork {
        Some(fork) => fork_rows(fork, thread_id)?,
        None => ForkRows::default(),
    };
    let stored = rows.len();
    let mut todos: Vec<_> = rows
        .into_iter()
        .filter_map(|row| row.into_todo(agent))
        .collect();
    let mut invalid = stored - todos.len();
    let mut unreadable = false;
    if let Some(main) = main.filter(|_| !live) {
        let steps = native_todos(main, thread_id, agent)?;
        todos.extend(steps.todos);
        invalid += steps.invalid;
        unread += steps.unread;
        unreadable = steps.unreadable;
    }
    if let Some(reader) = main.or(fork) {
        reader.report().lost("umcode_todo_invalid", None, invalid);
    }
    Ok(ReadTodos {
        todos,
        unread,
        unreadable,
    })
}

/// The newest proposed plan of a V2 thread as one system turn, if it is still a draft or active.
pub(super) fn read_proposed_plan(
    main: &Reader<'_>,
    thread_id: &str,
) -> Result<ProposedPlan, ReadError> {
    let Some(plan) = latest_plan(main, thread_id, "proposed_plan")? else {
        return Ok(ProposedPlan::default());
    };
    if !matches!(plan.status.as_str(), "draft" | "active") {
        return Ok(ProposedPlan::default());
    }
    let markdown = plan.payload.as_ref().and_then(|text| text.get("markdown"));
    let Some(markdown) = markdown.and_then(Value::as_str) else {
        report_json(main, "umcode_proposed_plan", 1);
        return Ok(ProposedPlan {
            turn: None,
            unreadable: true,
        });
    };
    let Some(mut turn) = scrubbed_turn(SYSTEM_ROLE, markdown, None) else {
        return Ok(ProposedPlan::default());
    };
    if !turn.fully_scrubbed {
        turn.text = UNSCRUBBED_MIGRATION_REDACTED.to_owned();
        main.report().lost("umcode_text_redacted", None, 1);
    } else if turn.text.len() > MAX_PLAN_TEXT_BYTES {
        let found = markdown.len();
        let note = format!("\n\n[Plan cut on import; it had {found} bytes in Umcode.]");
        turn.text = clip(turn.text, MAX_PLAN_TEXT_BYTES - note.len()) + &note;
        main.report()
            .cut("umcode_plan_text_capped", None, found, turn.text.len());
    }
    Ok(ProposedPlan {
        turn: Some(turn),
        unreadable: false,
    })
}

struct ForkRow {
    sort_key: i64,
    id: String,
    title: Option<String>,
    status: String,
    front: Option<String>,
    why: Option<String>,
    unpark: Option<String>,
    close_reason: Option<String>,
}

#[derive(Default)]
struct ForkRows {
    /// In display order.
    rows: Vec<ForkRow>,
    /// A row that is not dropped exists, readable or not.
    live: bool,
    unread: usize,
}

fn fork_rows(fork: &Reader<'_>, thread_id: &str) -> Result<ForkRows, ReadError> {
    const NAME: &str = "umcode_todos";
    let losses = Losses::default();
    let note = |column: &str| window_sql(column, NOTE_READ_BYTES);
    let columns = [
        "sort_key".to_owned(),
        id_sql("id"),
        window_sql("title", TITLE_BYTES),
        clip_sql("CAST(status AS TEXT)", 32),
        clip_sql("CAST(front_state AS TEXT)", 32),
        note("why"),
        note("unpark_condition"),
        note("close_reason"),
    ]
    .join(", ");
    let mut rows = Vec::new();
    let mut live = false;
    let mut cut = false;
    for (filter, order) in FORK_TODO_READS {
        let room = MAX_TODOS - rows.len();
        let sql = format!(
            "SELECT {columns} {FORK_TODOS_FILTER} AND {filter} ORDER BY {order} LIMIT {}",
            room + 1
        );
        let query = Query {
            name: NAME,
            sql: &sql,
        };
        let mut found = fork.rows(query, &[&thread_id], |row| fork_row(row, &losses))?;
        live |= !found.is_empty() && filter != "status = 'dropped'";
        cut |= found.len() > room;
        found.truncate(room);
        rows.append(&mut found);
    }
    let mut unread = 0;
    if cut {
        let Count { rows: found, more } = count_rows(fork, NAME, FORK_TODOS_FILTER, &[&thread_id])?;
        unread = found.saturating_sub(rows.len()) + usize::from(more);
        if more {
            fork.report()
                .beyond("umcode_todos_not_counted", NAME, MAX_COUNTED_ROWS);
        }
    }
    let read = rows.len();
    let mut rows: Vec<ForkRow> = rows.into_iter().flatten().collect();
    fork.ids_too_long(NAME, read - rows.len());
    losses.report(fork, NAME);
    rows.sort_by(|a, b| (a.sort_key, &a.id).cmp(&(b.sort_key, &b.id)));
    Ok(ForkRows { rows, live, unread })
}

/// None for a row whose id is over the limit.
fn fork_row(row: &Row<'_>, losses: &Losses) -> rusqlite::Result<Option<ForkRow>> {
    let Some(id) = text_at(row, 1)? else {
        return Ok(None);
    };
    Ok(Some(ForkRow {
        sort_key: match row.get_ref(0)? {
            ValueRef::Integer(key) => key,
            _ => i64::MAX,
        },
        id,
        title: losses.title(row, 2)?,
        status: text_at(row, 3)?.unwrap_or_default(),
        front: text_at(row, 4)?,
        why: losses.text(row, 5, NOTE_READ_BYTES)?,
        unpark: losses.text(row, 6, NOTE_READ_BYTES)?,
        close_reason: losses.text(row, 7, NOTE_READ_BYTES)?,
    }))
}

impl ForkRow {
    fn into_todo(self, agent: AgentSlot) -> Option<LoadedTodo> {
        let why = self.why.and_then(note);
        let (state, reason, unblock_when) = match (self.status.as_str(), self.front.as_deref()) {
            ("pending", None) => (TodoState::Pending, None, None),
            ("in_progress", None) => (TodoState::InProgress, None, None),
            ("pending" | "in_progress", Some("parked")) => {
                (TodoState::Blocked, why, self.unpark.and_then(note))
            }
            ("pending" | "in_progress", Some("needs_owner")) => {
                let reason = match why {
                    Some(why) => clip(format!("Needs owner: {why}"), MAX_NOTE_BYTES),
                    None => "Needs owner".to_owned(),
                };
                (TodoState::Blocked, Some(reason), self.unpark.and_then(note))
            }
            ("done", _) => (TodoState::Done, None, None),
            ("dropped", _) => (TodoState::Cancelled, self.close_reason.and_then(note), None),
            _ => return None,
        };
        Some(LoadedTodo {
            agent,
            title: todo_title(&self.title.unwrap_or_default()),
            state,
            reason,
            unblock_when,
        })
    }
}

#[derive(Default)]
struct Steps {
    todos: Vec<LoadedTodo>,
    invalid: usize,
    unread: usize,
    unreadable: bool,
}

fn native_todos(main: &Reader<'_>, thread_id: &str, agent: AgentSlot) -> Result<Steps, ReadError> {
    let Some(plan) = latest_plan(main, thread_id, "todo_list")? else {
        return Ok(Steps::default());
    };
    let steps = plan.payload.as_ref().and_then(|text| text.get("steps"));
    let Some(steps) = steps.and_then(Value::as_array) else {
        report_json(main, "umcode_native_todos", 1);
        return Ok(Steps {
            unreadable: true,
            ..Steps::default()
        });
    };
    let mut todos: Vec<_> = steps
        .iter()
        .filter_map(|step| {
            let state = match step.get("status")?.as_str()? {
                "pending" => TodoState::Pending,
                "running" => TodoState::InProgress,
                "completed" => TodoState::Done,
                _ => return None,
            };
            Some(LoadedTodo {
                agent,
                title: todo_title(step.get("text")?.as_str()?),
                state,
                reason: None,
                unblock_when: None,
            })
        })
        .collect();
    let found = todos.len();
    let invalid = steps.len() - found;
    if found > MAX_TODOS {
        let mut spare = found - MAX_TODOS;
        for state in [TodoState::Done, TodoState::Pending, TodoState::InProgress] {
            todos.reverse();
            todos.retain(|todo| {
                let cut = spare > 0 && todo.state == state;
                spare -= usize::from(cut);
                !cut
            });
            todos.reverse();
        }
    }
    Ok(Steps {
        unread: found - todos.len(),
        todos,
        invalid,
        unreadable: false,
    })
}

struct NativePlan {
    status: String,
    /// None when the stored text is too large or no JSON.
    payload: Option<Value>,
}

/// The plan of the latest run that has one, else the active plan without a run.
fn latest_plan(
    main: &Reader<'_>,
    thread_id: &str,
    kind: &'static str,
) -> Result<Option<NativePlan>, ReadError> {
    // The inner query reads ids only, so at most one payload is read; `+` keeps `max` off the id index.
    let plan = |newest: &str| {
        format!(
            "SELECT CAST(chosen.status AS TEXT),
               CASE WHEN octet_length(chosen.payload_json) <= {MAX_PAYLOAD_BYTES} THEN CAST(chosen.payload_json AS TEXT) END
             FROM orchestration_v2_projection_plans AS chosen WHERE chosen.plan_id = ({newest})"
        )
    };
    let by_run = plan(
        "SELECT max(+plan.plan_id) FROM orchestration_v2_projection_runs AS owner
           CROSS JOIN orchestration_v2_projection_plans AS plan
           ON plan.run_id = owner.run_id AND plan.thread_id = owner.thread_id
         WHERE owner.thread_id = ?1 AND plan.kind = ?2 AND plan.status <> 'superseded'
           AND owner.ordinal IS (
             SELECT max(latest.ordinal) FROM orchestration_v2_projection_runs AS latest
             WHERE latest.thread_id = ?1 AND EXISTS (
               SELECT 1 FROM orchestration_v2_projection_plans AS plan
               WHERE plan.run_id = latest.run_id AND plan.thread_id = latest.thread_id
                 AND plan.kind = ?2 AND plan.status <> 'superseded'))",
    );
    let without_run = plan(
        "SELECT max(+plan.plan_id) FROM orchestration_v2_projection_plans AS plan
         WHERE plan.thread_id = ?1 AND plan.kind = ?2 AND +plan.run_id IS NULL
           AND plan.status = 'active'",
    );
    // Without this check a thread that has no such plan would look up a plan for each of its runs.
    let any = Query {
        name: "umcode_plan_any",
        sql: "SELECT 1 FROM orchestration_v2_projection_plans
              WHERE thread_id = ?1 AND kind = ?2 AND status <> 'superseded' LIMIT 1",
    };
    match main.one(any, &[&thread_id, &kind], |_| Ok(())) {
        Ok(None) => return Ok(None),
        // Without a thread index the lookup by run may still work; the reader has warned.
        Ok(Some(())) | Err(ReadError::NoIndex(_)) => {}
        Err(err) => return Err(err),
    }
    for (name, sql) in [
        ("umcode_plan_by_run", &by_run),
        ("umcode_plan_without_run", &without_run),
    ] {
        let row = main.one(Query { name, sql }, &[&thread_id, &kind], |row| {
            Ok((text_at(row, 0)?.unwrap_or_default(), text_at(row, 1)?))
        })?;
        if let Some((status, payload)) = row {
            let payload = payload.and_then(|text| serde_json::from_str(&text).ok());
            return Ok(Some(NativePlan { status, payload }));
        }
    }
    Ok(None)
}

/// Text of a column of any type; broken UTF-8 is replaced and never fails the read.
pub(super) fn text_at(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        ValueRef::Integer(value) => Some(value.to_string()),
        ValueRef::Null | ValueRef::Real(_) => None,
    })
}

pub(super) fn report_json(main: &Reader<'_>, source: &'static str, count: usize) {
    main.report()
        .lost("umcode_json_unreadable", Some(source), count);
}

fn todo_title(raw: &str) -> String {
    let title = clip_clean(&scrub_title(raw), MAX_TODO_TITLE_BYTES);
    if title.is_empty() {
        UNTITLED.to_owned()
    } else {
        title
    }
}

fn note(raw: String) -> Option<String> {
    let scrubbed = scrub_session_text(raw.trim());
    if !scrubbed.fully_scrubbed {
        return Some(UNSCRUBBED_MIGRATION_REDACTED.to_owned());
    }
    Some(clip(scrubbed.text, MAX_NOTE_BYTES)).filter(|text| !text.is_empty())
}
