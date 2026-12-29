// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded per-thread message loader.

use rusqlite::Connection;
use serde_json::Value;

use super::schema::Schema;
use super::sqlite::sql_failed;
use crate::error::Rejection;
use crate::import::snapshots::{LoadedThreadTurns, MAX_RECORD_BYTES, scrubbed_turn};

#[allow(dead_code)]
pub(super) fn load_one_thread(
    sql: &Connection,
    schema: &Schema,
    thread_id: &str,
    max_messages: usize,
) -> Result<LoadedThreadTurns, Rejection> {
    for (table, body_col, stream_col, is_payload) in [
        (
            "orchestration_v2_projection_messages",
            "payload_json",
            "streaming",
            true,
        ),
        ("projection_thread_messages", "text", "is_streaming", false),
    ] {
        if !(schema.has(table, "thread_id")
            && schema.has(table, "role")
            && schema.has(table, body_col))
        {
            continue;
        }
        let stream_filter = if schema.has(table, stream_col) {
            format!(" AND COALESCE(\"{stream_col}\", 0) = 0")
        } else {
            String::new()
        };
        let count_sql = format!(
            "SELECT COUNT(*) FROM \"{table}\"
                 WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant'){stream_filter}"
        );
        let total_i64: i64 = sql
            .query_row(&count_sql, [thread_id], |row| row.get(0))
            .map_err(sql_failed)?;
        let total = usize::try_from(total_i64).unwrap_or(0);
        if total == 0 {
            continue;
        }
        if max_messages == 0 {
            return Ok(LoadedThreadTurns {
                turns: Vec::new(),
                truncated_earlier: total,
            });
        }
        let desc = total > max_messages;
        let dir_kw = if desc { "DESC" } else { "ASC" };
        let order = match (
            schema.has(table, "created_at"),
            schema.has(table, "message_id"),
        ) {
            (true, true) => format!("created_at {dir_kw}, message_id {dir_kw}"),
            (true, false) => format!("created_at {dir_kw}, rowid {dir_kw}"),
            (false, true) => format!("message_id {dir_kw}"),
            (false, false) => format!("rowid {dir_kw}"),
        };
        let query = format!(
            "SELECT CAST(role AS TEXT), {created},
                        CASE WHEN length(CAST(\"{body_col}\" AS BLOB)) > {max_rec}
                             THEN NULL ELSE CAST(\"{body_col}\" AS TEXT) END
                 FROM \"{table}\"
                 WHERE thread_id = ?1 AND lower(role) IN ('user', 'assistant'){stream_filter}
                 ORDER BY {order}
                 LIMIT ?2",
            created = schema.text(table, "created_at"),
            max_rec = MAX_RECORD_BYTES,
        );
        let mut stmt = sql.prepare(&query).map_err(sql_failed)?;
        let limit = i64::try_from(max_messages).unwrap_or(i64::MAX);
        let mut rows = stmt
            .query(rusqlite::params![thread_id, limit])
            .map_err(sql_failed)?;
        let mut fetched = 0usize;
        let mut turns = Vec::new();
        while let Some(row) = rows.next().map_err(sql_failed)? {
            fetched += 1;
            let role: Option<String> = row.get(0).map_err(sql_failed)?;
            let created_at: Option<String> = row.get(1).map_err(sql_failed)?;
            let body: Option<String> = row.get(2).map_err(sql_failed)?;
            let (Some(role), Some(body)) = (role, body) else {
                continue;
            };
            let text = if is_payload {
                match serde_json::from_str::<Value>(&body) {
                    Ok(Value::Object(map)) => map
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    _ => continue,
                }
            } else {
                body
            };
            let role = role.to_ascii_lowercase();
            if let Some(turn) = scrubbed_turn(&role, &text, created_at) {
                turns.push(turn);
            }
        }
        if desc {
            turns.reverse();
        }
        let truncated_earlier = total.saturating_sub(fetched);
        return Ok(LoadedThreadTurns {
            turns,
            truncated_earlier,
        });
    }
    Ok(LoadedThreadTurns {
        turns: Vec::new(),
        truncated_earlier: 0,
    })
}
