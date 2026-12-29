// SPDX-License-Identifier: AGPL-3.0-only
//! Reads fork todos, with the native todo list as the fallback, and the proposed plan of a root.
#![allow(dead_code)]

#[cfg(test)]
mod tests;

use akort_proto::v1::TodoState;
use rusqlite::Row;
use rusqlite::types::ValueRef;
use serde_json::Value;

use super::reader::{Query, ReadError, Reader};
use crate::import::UNSCRUBBED_MIGRATION_REDACTED;
use crate::import::snapshots::{MigrationTurn, clip_clean, scrub_title, scrubbed_turn};
use crate::import::source::{clip, scrub_session_text};
use crate::import::umcode::{AgentSlot, LoadedTodo, SYSTEM_ROLE};

/// A larger JSON payload is reported and not parsed.
pub(super) const MAX_PAYLOAD_CHARS: usize = 4 * 1024 * 1024;
const MAX_TODOS: usize = 1_000;
const MAX_TODO_TITLE_BYTES: usize = 200;
const MAX_NOTE_BYTES: usize = 4_096;
const TITLE_READ_CHARS: usize = 512;
const NOTE_READ_CHARS: usize = 4_608;
const MAX_PLAN_TEXT_BYTES: usize = 32 * 1024;
const UNTITLED: &str = "Untitled todo";

const FORK_TODOS_FILTER: &str = "FROM fork_orch_todos WHERE thread_id = ?1 AND NOT (status = 'dropped' AND close_reason IS 'handed_up')";

/// Todos of one V2 thread; `fork` is None when the fork database or its todo table is missing.
pub(super) fn read_todos(
    fork: Option<&Reader<'_>>,
    main: &Reader<'_>,
    thread_id: &str,
    agent: AgentSlot,
) -> Result<Vec<LoadedTodo>, ReadError> {
    let rows = match fork {
        Some(fork) => fork_rows(fork, thread_id)?,
        None => Vec::new(),
    };
    let native = rows.iter().all(|row| row.status == "dropped");
    let stored = rows.len();
    let mut todos: Vec<_> = rows
        .into_iter()
        .filter_map(|row| row.into_todo(agent))
        .collect();
    let mut invalid = stored - todos.len();
    if native {
        let (steps, bad) = native_todos(main, thread_id, agent)?;
        todos.extend(steps);
        invalid += bad;
    }
    if invalid > 0 {
        tracing::warn!(reason = "umcode_todo_invalid", count = invalid);
    }
    Ok(todos)
}

/// The newest proposed plan of a V2 thread as one system turn, if it is still a draft or active.
pub(super) fn read_proposed_plan(
    main: &Reader<'_>,
    thread_id: &str,
) -> Result<Option<MigrationTurn>, ReadError> {
    let Some(plan) = latest_plan(main, thread_id, "proposed_plan")? else {
        return Ok(None);
    };
    if !matches!(plan.status.as_str(), "draft" | "active") {
        return Ok(None);
    }
    let Some(markdown) = plan.payload.get("markdown").and_then(Value::as_str) else {
        warn_json("umcode_proposed_plan", 1);
        return Ok(None);
    };
    let Some(mut turn) = scrubbed_turn(SYSTEM_ROLE, markdown, None) else {
        return Ok(None);
    };
    if !turn.fully_scrubbed {
        turn.text = UNSCRUBBED_MIGRATION_REDACTED.to_owned();
        tracing::warn!(reason = "umcode_text_redacted", count = 1);
    } else if turn.text.len() > MAX_PLAN_TEXT_BYTES {
        let found = markdown.len();
        let note = format!("\n\n[Plan cut on import; it had {found} bytes in Umcode.]");
        turn.text = clip(turn.text, MAX_PLAN_TEXT_BYTES - note.len()) + &note;
        tracing::warn!(
            reason = "umcode_plan_text_capped",
            found,
            kept = turn.text.len()
        );
    }
    Ok(Some(turn))
}

struct ForkRow {
    sort_key: i64,
    id: String,
    title: String,
    status: String,
    front: Option<String>,
    why: Option<String>,
    unpark: Option<String>,
    close_reason: Option<String>,
}

fn fork_rows(fork: &Reader<'_>, thread_id: &str) -> Result<Vec<ForkRow>, ReadError> {
    // Open rows come first, so a cut never hides one and `native` stays exact.
    let sql = format!(
        "SELECT sort_key, substr(CAST(id AS TEXT), 1, 256), substr(CAST(title AS TEXT), 1, {TITLE_READ_CHARS}),
           CAST(status AS TEXT), CAST(front_state AS TEXT), substr(CAST(why AS TEXT), 1, {NOTE_READ_CHARS}),
           substr(CAST(unpark_condition AS TEXT), 1, {NOTE_READ_CHARS}),
           substr(CAST(close_reason AS TEXT), 1, {NOTE_READ_CHARS})
         {FORK_TODOS_FILTER}
         ORDER BY status = 'dropped', status = 'done', sort_key, id LIMIT {}",
        MAX_TODOS + 1
    );
    let query = Query {
        name: "umcode_todos",
        sql: &sql,
    };
    let mut rows = fork.rows(query, &[&thread_id], |row| {
        Ok(ForkRow {
            sort_key: match row.get_ref(0)? {
                ValueRef::Integer(key) => key,
                _ => i64::MAX,
            },
            id: text_at(row, 1)?.unwrap_or_default(),
            title: text_at(row, 2)?.unwrap_or_default(),
            status: text_at(row, 3)?.unwrap_or_default(),
            front: text_at(row, 4)?,
            why: text_at(row, 5)?,
            unpark: text_at(row, 6)?,
            close_reason: text_at(row, 7)?,
        })
    })?;
    if rows.len() > MAX_TODOS {
        let count = Query {
            name: "umcode_todos_count",
            sql: &format!("SELECT COUNT(*) {FORK_TODOS_FILTER}"),
        };
        let found = fork.one(count, &[&thread_id], |row| row.get::<_, i64>(0))?;
        rows.truncate(MAX_TODOS);
        tracing::warn!(reason = "umcode_todos_capped", found, kept = rows.len());
    }
    rows.sort_by(|a, b| (a.sort_key, &a.id).cmp(&(b.sort_key, &b.id)));
    Ok(rows)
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
            title: todo_title(whole_words(self.title, TITLE_READ_CHARS)),
            state,
            reason,
            unblock_when,
        })
    }
}

/// The steps of the native list and the number of steps left out as invalid.
fn native_todos(
    main: &Reader<'_>,
    thread_id: &str,
    agent: AgentSlot,
) -> Result<(Vec<LoadedTodo>, usize), ReadError> {
    let Some(plan) = latest_plan(main, thread_id, "todo_list")? else {
        return Ok((Vec::new(), 0));
    };
    let Some(steps) = plan.payload.get("steps").and_then(Value::as_array) else {
        warn_json("umcode_native_todos", 1);
        return Ok((Vec::new(), 0));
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
                title: todo_title(step.get("text")?.as_str()?.to_owned()),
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
        tracing::warn!(reason = "umcode_todos_capped", found, kept = todos.len());
    }
    Ok((todos, invalid))
}

struct NativePlan {
    status: String,
    payload: Value,
}

/// The plan of the latest run that has one, else the active plan without a run.
fn latest_plan(
    main: &Reader<'_>,
    thread_id: &str,
    kind: &'static str,
) -> Result<Option<NativePlan>, ReadError> {
    let columns = format!(
        "SELECT CAST(plan.status AS TEXT),
           CASE WHEN length(plan.payload_json) <= {MAX_PAYLOAD_CHARS} THEN CAST(plan.payload_json AS TEXT) END
         FROM orchestration_v2_projection_plans AS plan"
    );
    let by_run = format!(
        "{columns} CROSS JOIN orchestration_v2_projection_runs AS owner
           ON owner.run_id = plan.run_id AND owner.thread_id = plan.thread_id
         WHERE plan.thread_id = ?1 AND plan.kind = ?2 AND plan.status <> 'superseded'
         ORDER BY owner.ordinal DESC, plan.plan_id DESC LIMIT 1"
    );
    let without_run = format!(
        "{columns} WHERE plan.thread_id = ?1 AND plan.kind = ?2 AND +plan.run_id IS NULL
           AND plan.status = 'active' ORDER BY plan.plan_id DESC LIMIT 1"
    );
    for (name, sql) in [
        ("umcode_plan_by_run", &by_run),
        ("umcode_plan_without_run", &without_run),
    ] {
        let row = main.one(Query { name, sql }, &[&thread_id, &kind], |row| {
            Ok((text_at(row, 0)?.unwrap_or_default(), text_at(row, 1)?))
        })?;
        if let Some((status, payload)) = row {
            let payload = payload.and_then(|text| serde_json::from_str(&text).ok());
            if payload.is_none() {
                warn_json(name, 1);
            }
            return Ok(payload.map(|payload| NativePlan { status, payload }));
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

pub(super) fn warn_json(source: &'static str, count: usize) {
    if count > 0 {
        tracing::warn!(reason = "umcode_json_unreadable", source, count);
    }
}

/// Drops the last word of a text SQLite cut, since half a credential no longer looks like one.
fn whole_words(mut text: String, read_chars: usize) -> String {
    if text.chars().count() >= read_chars {
        text.truncate(text.rfind(char::is_whitespace).unwrap_or(0));
    }
    text
}

fn todo_title(raw: String) -> String {
    let title = clip_clean(&scrub_title(&raw), MAX_TODO_TITLE_BYTES);
    if title.is_empty() {
        UNTITLED.to_owned()
    } else {
        title
    }
}

fn note(raw: String) -> Option<String> {
    let raw = whole_words(raw, NOTE_READ_CHARS);
    let scrubbed = scrub_session_text(raw.trim());
    if !scrubbed.fully_scrubbed {
        return Some(UNSCRUBBED_MIGRATION_REDACTED.to_owned());
    }
    Some(clip(scrubbed.text, MAX_NOTE_BYTES)).filter(|text| !text.is_empty())
}
