// SPDX-License-Identifier: AGPL-3.0-only
//! Bounded per-thread message loader.

use serde_json::Value;

use super::reader::{Query, Reader, messages_unreadable};
use super::schema::Schema;
use crate::error::Rejection;
use crate::import::snapshots::{LoadedThreadTurns, MAX_RECORD_BYTES, scrubbed_turn};

#[allow(dead_code)]
pub(super) fn load_one_thread(
    reader: &Reader<'_>,
    schema: &Schema,
    thread_id: &str,
    max_messages: usize,
) -> Result<LoadedThreadTurns, Rejection> {
    for (name, table, body_col, stream_col, is_payload) in [
        (
            "messages_v2",
            "orchestration_v2_projection_messages",
            "payload_json",
            "streaming",
            true,
        ),
        (
            "messages_v1",
            "projection_thread_messages",
            "text",
            "is_streaming",
            false,
        ),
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
        let total_i64: Option<i64> = reader
            .content_one(
                Query {
                    name,
                    sql: &count_sql,
                },
                &[&thread_id],
                |row| row.get(0),
            )
            .map_err(messages_unreadable)?;
        let total = usize::try_from(total_i64.unwrap_or(0)).unwrap_or(0);
        if total == 0 {
            continue;
        }
        if max_messages == 0 {
            return Ok(LoadedThreadTurns {
                turns: Vec::new(),
                truncated_earlier: total,
                tree: None,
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
        let limit = i64::try_from(max_messages).unwrap_or(i64::MAX);
        let rows = reader
            .content_rows(Query { name, sql: &query }, &[&thread_id, &limit], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(messages_unreadable)?;
        let fetched = rows.len();
        let mut turns = Vec::new();
        for (role, created_at, body) in rows {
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
            tree: None,
        });
    }
    Ok(LoadedThreadTurns::default())
}
