// SPDX-License-Identifier: AGPL-3.0-only
//! SQL expressions shared by every read of an Umcode thread row.

use super::super::reader::{id_sql, id_too_long_sql};
use super::super::schema::Schema;

pub(in super::super) const V2_THREADS: &str = "orchestration_v2_projection_threads";

/// The string at `path` in the payload; NULL when it is absent, no string, or the JSON is broken.
pub(in super::super) fn payload_text(path: &str) -> String {
    format!(
        "CASE WHEN json_valid(payload_json) THEN CASE json_type(payload_json, '{path}') WHEN 'text' THEN json_extract(payload_json, '{path}') END END"
    )
}

/// What the lineage says a thread is: `top`, `fork`, `side_chat`, `subagent`, or NULL when it is missing or invalid.
pub(in super::super) fn relation_sql() -> String {
    let at = |path: &str| format!("json_extract(payload_json, '$.lineage.{path}')");
    let (relation, parent, side_chat) = (
        at("relationshipToParent"),
        at("parentThreadId"),
        at("sideChat"),
    );
    format!(
        "CASE WHEN json_valid(payload_json) THEN CASE
           WHEN {relation} = 'fork' THEN CASE WHEN COALESCE({side_chat}, 0) = 0 THEN 'fork' ELSE 'side_chat' END
           WHEN {relation} = 'subagent' OR {parent} IS NOT NULL THEN 'subagent'
           WHEN {relation} IS NULL AND json_type(payload_json, '$.lineage.rootThreadId') = 'text' THEN 'top'
         END END"
    )
}

/// Cuts display text inside SQLite; never used for an identity.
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

/// Rows are read one past `cap`, so the real number may be higher than `found_at_least`.
pub(in super::super) fn warn_capped(
    reason: &'static str,
    query: &'static str,
    found_at_least: usize,
    kept: usize,
) {
    tracing::warn!(reason, query, found_at_least, kept);
}
