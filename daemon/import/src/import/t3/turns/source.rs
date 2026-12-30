// SPDX-License-Identifier: AGPL-3.0-only
//! The message tables, and the one from which a thread is both counted and loaded.

use super::MAX_HIDDEN_ROWS;
use super::order::message_order;
use crate::error::Rejection;
use crate::import::snapshots::MAX_RECORD_BYTES;
use crate::import::t3::reader::{Query, Reader, messages_unreadable};
use crate::import::t3::schema::Schema;
use crate::import::t3::threads::bounds::{whole_sql, window_sql};
use crate::import::t3::threads::sql::{is_object_sql, payload_text};

#[derive(Clone, Copy)]
struct MessageTable {
    name: &'static str,
    count_name: &'static str,
    table: &'static str,
    body: &'static str,
    streaming: &'static str,
}

/// V2 first.
const TABLES: [MessageTable; 2] = [
    MessageTable {
        name: "messages_v2",
        count_name: "message_count_v2",
        table: "orchestration_v2_projection_messages",
        body: "payload_json",
        streaming: "streaming",
    },
    MessageTable {
        name: "messages_v1",
        count_name: "message_count_v1",
        table: "projection_thread_messages",
        body: "text",
        streaming: "is_streaming",
    },
];

impl MessageTable {
    fn is_readable(&self, schema: &Schema) -> bool {
        ["thread_id", "role", self.body]
            .iter()
            .all(|column| schema.has(self.table, column))
    }
}

/// True for a settled user or assistant message; any other row is hidden.
fn visible_sql(schema: &Schema, table: &str, streaming: &str) -> String {
    let settled = if schema.has(table, streaming) {
        format!(" AND COALESCE({streaming}, 0) = 0")
    } else {
        String::new()
    };
    format!("CASE WHEN lower(role) IN ('user', 'assistant'){settled} THEN 1 ELSE 0 END")
}

/// One message table.
pub(in crate::import::t3) struct MessageSource {
    pub name: &'static str,
    /// Names the reads of the preview.
    pub count_name: &'static str,
    /// Every row of a thread, hidden ones too, so an index alone can count them.
    pub from: String,
    /// Row id and visible flag, newest first, in the order of an index; None when no index has one.
    pub newest: Option<String>,
    /// `newest` follows the insertion order.
    pub(super) by_rowid: bool,
    /// Role, time and text of one row; a message that cannot be read has no text.
    pub message: String,
    pub(super) turn_bytes: usize,
    /// The visible flag of rows in any order, one past the window of hidden ones.
    probe: String,
}

/// Every message table of this schema, V2 first; each text is cut to `turn_bytes` inside SQLite.
pub(in crate::import::t3) fn message_sources(
    schema: &Schema,
    turn_bytes: usize,
) -> Vec<MessageSource> {
    let v2_text = format!(
        "CASE WHEN octet_length(payload_json) <= {MAX_RECORD_BYTES} THEN
           CASE WHEN {} THEN COALESCE({}, x'') END END",
        is_object_sql("payload_json"),
        window_sql(&payload_text("$.text"), turn_bytes)
    );
    TABLES
        .into_iter()
        .filter(|table| table.is_readable(schema))
        .map(|spec| {
            let MessageTable {
                name,
                count_name,
                table,
                streaming,
                ..
            } = spec;
            let text = if spec.body == "text" {
                window_sql("text", turn_bytes)
            } else {
                v2_text.clone()
            };
            let visible = visible_sql(schema, table, streaming);
            let from = format!("FROM {table} WHERE thread_id = ?1");
            let order = message_order(schema, table);
            MessageSource {
                name,
                count_name,
                probe: format!("SELECT {visible} {from} LIMIT {}", MAX_HIDDEN_ROWS + 1),
                by_rowid: order.as_ref().is_some_and(|order| order.by_rowid),
                newest: order.map(|order| {
                    format!(
                        "SELECT rowid, {visible} {from} ORDER BY {} LIMIT ?2",
                        order.sql
                    )
                }),
                message: format!(
                    "SELECT lower(role), {created}, {text} FROM {table} WHERE rowid = ?1",
                    created = whole_sql(&schema.text(table, "created_at"), 64),
                ),
                from,
                turn_bytes,
            }
        })
        .collect()
}

/// True when a message table has no usable order, so `choose_source` refuses each thread with rows in it.
pub(in crate::import::t3) fn refuses_threads(schema: &Schema) -> bool {
    let mut tables = TABLES.iter().filter(|table| table.is_readable(schema));
    tables.any(|table| message_order(schema, table.table).is_none())
}

/// The table that holds the messages of one thread.
pub(in crate::import::t3) struct Chosen {
    pub source: MessageSource,
    /// The walk of `source` in the order of an index.
    pub newest: String,
    /// Only hidden rows were seen, more than the window holds.
    pub unsure: bool,
}

/// The one choice of preview and load: the first table with a visible message, or with more hidden rows than are read.
pub(in crate::import::t3) fn choose_source(
    reader: &Reader<'_>,
    schema: &Schema,
    thread_id: &str,
    turn_bytes: usize,
) -> Result<Option<Chosen>, Rejection> {
    for table in TABLES {
        let unreadable = schema.has(table.table, "thread_id") && !table.is_readable(schema);
        let report = reader.report();
        report.lost(
            "umcode_message_columns_missing",
            Some(table.name),
            usize::from(unreadable),
        );
    }
    for mut source in message_sources(schema, turn_bytes) {
        let name = source.name;
        let any = format!("SELECT 1 {} LIMIT 1", source.from);
        let any = Query { name, sql: &any };
        let found = reader.content_one(any, &[&thread_id], |_| Ok(()));
        if found.map_err(messages_unreadable)?.is_none() {
            continue;
        }
        // Without an order nobody can tell which of these rows are the newest.
        let Some(newest) = source.newest.take() else {
            return Err(messages_unreadable(reader.refused(name)));
        };
        let probe = Query {
            name,
            sql: &source.probe,
        };
        let (mut hidden, mut visible) = (0, false);
        reader
            .content_until(probe, &[&thread_id], |row| {
                visible = row.get(0)?;
                hidden += usize::from(!visible);
                Ok(!visible)
            })
            .map_err(messages_unreadable)?;
        if visible || hidden > MAX_HIDDEN_ROWS {
            return Ok(Some(Chosen {
                source,
                newest,
                unsure: !visible,
            }));
        }
    }
    Ok(None)
}
