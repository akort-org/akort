// SPDX-License-Identifier: AGPL-3.0-only
//! SQL expressions shared by every read of an Umcode thread row.

use super::super::reader::{id_sql, id_too_long_sql};
use super::super::schema::Schema;

pub(in super::super) const V2_THREADS: &str = "orchestration_v2_projection_threads";

/// The string at `path` in the payload; NULL when it is absent, no string, or the JSON is broken.
pub(in super::super) fn payload_text(path: &str) -> String {
    json_text("payload_json", path)
}

/// Like `payload_text`, for the JSON in any expression.
pub(in super::super) fn json_text(json: &str, path: &str) -> String {
    format!(
        "CASE WHEN json_valid({json}) THEN CASE json_type({json}, '{path}') WHEN 'text' THEN json_extract({json}, '{path}') END END"
    )
}

/// 1 when the expression holds a JSON object, else 0.
pub(in super::super) fn is_object_sql(json: &str) -> String {
    format!("CASE WHEN json_valid({json}) THEN json_type({json}) = 'object' ELSE 0 END")
}

/// What the lineage in a V2 row says a thread is: `top`, `fork`, `side_chat`, `subagent`, or NULL when it says nothing.
pub(in super::super) fn relation_sql() -> String {
    let at = |path: &str| format!("json_extract(payload_json, '$.lineage.{path}')");
    let (relation, parent, side_chat, root) = (
        at("relationshipToParent"),
        at("parentThreadId"),
        at("sideChat"),
        at("rootThreadId"),
    );
    let is_named = |value: &str| format!("trim(COALESCE({value}, '')) <> ''");
    format!(
        "CASE WHEN json_valid(payload_json) THEN CASE
           WHEN {relation} = 'fork' THEN CASE WHEN COALESCE({side_chat}, 0) = 0 THEN 'fork' ELSE 'side_chat' END
           WHEN {} OR {} THEN 'subagent'
           WHEN json_type(payload_json, '$.lineage.rootThreadId') = 'text' AND {}
             THEN CASE WHEN {root} = CAST(thread_id AS TEXT) THEN 'top' ELSE 'subagent' END
         END END",
        is_named(&relation),
        is_named(&parent),
        is_named(&root),
    )
}

/// Cuts a word of a closed set, where a cut one is unknown; never for an identity or shown text.
pub(in super::super) fn clip_sql(text: &str, chars: usize) -> String {
    format!("substr({text}, 1, {chars})")
}

/// One select expression per id, and the check that flags a row holding an over-long one.
pub(in super::super) fn id_columns<const N: usize>(ids: [String; N]) -> ([String; N], String) {
    let too_long = id_too_long_sql(&ids);
    (ids.map(|id| id_sql(&id)), too_long)
}

pub(in super::super) fn column(schema: &Schema, table: &str, column: &str) -> String {
    if schema.has(table, column) {
        format!("\"{column}\"")
    } else {
        "NULL".to_owned()
    }
}

/// True when the timestamp in `column` was never set.
pub(in super::super) fn unset_sql(column: &str) -> String {
    format!("({column} IS NULL OR trim(CAST({column} AS TEXT)) = '')")
}

/// 1 when a V2 payload marks the thread as settled, else 0.
pub(in super::super) fn settled_sql() -> &'static str {
    "CASE WHEN json_valid(payload_json) THEN \
       COALESCE(json_extract(payload_json, '$.settledOverride') = 'settled', 0) \
       OR (json_extract(payload_json, '$.settledAt') IS NOT NULL \
           AND trim(CAST(json_extract(payload_json, '$.settledAt') AS TEXT)) <> '') \
     ELSE 0 END"
}

/// Rows are read one past `cap`, so the real number may be higher than `found_at_least`.
pub(in super::super) fn warn_capped(
    reason: &'static str,
    query: &'static str,
    found_at_least: usize,
    kept: usize,
) {
    tracing::warn!(reason, query, found_at_least, kept);
}
