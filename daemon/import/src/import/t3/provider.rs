// SPDX-License-Identifier: AGPL-3.0-only
//! Provider, model, and native session resolution for T3 Code threads.

#[cfg(test)]
mod tests;

use serde_json::Value;

use super::reader::{Query, ReadError, Reader};
use super::schema::{IndexColumn, Schema};
use super::threads::sql::{id_columns, json_text};
use crate::error::{Rejection, invalid};
use crate::import::snapshots::non_empty_str;

pub(super) fn extract_model_from_selection(raw: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
        let provider = non_empty_str(obj.get("instanceId"))
            .or_else(|| non_empty_str(obj.get("provider")))
            .map(str::to_owned);
        let model = non_empty_str(obj.get("model")).map(str::to_owned);
        return (provider, model);
    }
    (None, Some(raw.to_owned()))
}

#[derive(Default)]
pub(super) struct ResolvedProvider {
    pub(super) provider: Option<String>,
    pub(super) model: Option<String>,
    pub(super) native_session_id: Option<String>,
}

impl ResolvedProvider {
    /// Fills what is still missing with the first value of each list.
    fn fill<const P: usize, const M: usize, const S: usize>(
        &mut self,
        provider: [Option<String>; P],
        model: [Option<String>; M],
        session: [Option<String>; S],
    ) {
        let first = |known: &mut Option<String>, found: &mut dyn Iterator<Item = String>| {
            if known.is_none() {
                *known = found.next();
            }
        };
        first(&mut self.provider, &mut provider.into_iter().flatten());
        first(&mut self.model, &mut model.into_iter().flatten());
        first(
            &mut self.native_session_id,
            &mut session.into_iter().flatten(),
        );
    }
}

/// A trimmed name, or None when it is blank.
pub(super) fn name(text: Option<String>) -> Option<String> {
    text.map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The names in the first row of `from`, which may start with more columns; one over the id limit is counted and left out, never cut.
fn names<const N: usize>(
    reader: &Reader<'_>,
    query: &'static str,
    columns: [String; N],
    from: &str,
    key: &str,
) -> Result<[Option<String>; N], Rejection> {
    let (columns, too_long) = id_columns(columns);
    let sql = format!("SELECT {too_long}, {} {from} LIMIT 1", columns.join(", "));
    let read = reader.one(
        Query {
            name: query,
            sql: &sql,
        },
        &[&key],
        |row| {
            let mut values = [const { None }; N];
            for (index, value) in values.iter_mut().enumerate() {
                *value = name(row.get(index + 1)?);
            }
            Ok((row.get::<_, bool>(0)?, values))
        },
    );
    match read {
        Ok(Some((too_long, values))) => {
            reader.ids_too_long(query, usize::from(too_long));
            Ok(values)
        }
        // The reader has already warned about a refused lookup; the thread stays without provider.
        Ok(None) | Err(ReadError::NoIndex(_) | ReadError::Budget) => Ok([const { None }; N]),
        Err(ReadError::Sql) => Err(invalid()),
    }
}

pub(super) fn resolve_provider_info(
    reader: &Reader<'_>,
    schema: &Schema,
    thread_id: &str,
    active_provider_thread_id: Option<&str>,
) -> Result<ResolvedProvider, Rejection> {
    let mut info = ResolvedProvider::default();

    const THREADS: &str = "orchestration_v2_projection_provider_threads";
    if let Some(id) = active_provider_thread_id.filter(|id| !id.is_empty())
        && schema.has(THREADS, "provider_thread_id")
    {
        let payload = schema.text(THREADS, "payload_json");
        let [driver, provider, instance, model, native, session] = names(
            reader,
            "provider_thread",
            [
                schema.text(THREADS, "driver"),
                schema.text(THREADS, "provider"),
                schema.text(THREADS, "provider_instance_id"),
                json_text(&payload, "$.model"),
                json_text(&payload, "$.nativeThreadRef.nativeId"),
                json_text(&payload, "$.nativeSessionId"),
            ],
            &format!("FROM \"{THREADS}\" WHERE provider_thread_id = ?1"),
            id,
        )?;
        info.fill([driver, provider, instance], [model], [native, session]);
    }

    const SESSIONS: &str = "orchestration_v2_projection_provider_sessions";
    if (info.provider.is_none() || info.model.is_none() || info.native_session_id.is_none())
        && schema.has(SESSIONS, "thread_id")
    {
        let by_time = |index: &Vec<IndexColumn>| matches!(index.as_slice(), [thread, at, ..] if thread.is("thread_id") && at.is("updated_at"));
        // Beside a lone `max` SQLite takes the other columns from the first row that holds it; NULL sorts below any time.
        let (newest, order) = if !schema.has(SESSIONS, "updated_at") {
            ("", "")
        } else if schema.indexes(SESSIONS).iter().any(by_time) {
            ("", " ORDER BY updated_at DESC")
        } else {
            (", max(ifnull(updated_at, -9e999)) ", "")
        };
        let payload = schema.text(SESSIONS, "payload_json");
        let [provider, model, session, resume] = names(
            reader,
            "provider_session",
            [
                schema.text(SESSIONS, "provider"),
                schema.text(SESSIONS, "model"),
                json_text(&payload, "$.nativeSessionId"),
                json_text(&payload, "$.resume"),
            ],
            &format!("{newest}FROM \"{SESSIONS}\" WHERE thread_id = ?1{order}"),
            thread_id,
        )?;
        info.fill([provider], [model], [session, resume]);
    }

    const V1_SESSIONS: &str = "projection_thread_sessions";
    if (info.provider.is_none() || info.native_session_id.is_none())
        && schema.has(V1_SESSIONS, "thread_id")
    {
        let [provider, session, thread] = names(
            reader,
            "thread_session",
            [
                schema.text(V1_SESSIONS, "provider_name"),
                schema.text(V1_SESSIONS, "provider_session_id"),
                schema.text(V1_SESSIONS, "provider_thread_id"),
            ],
            &format!("FROM \"{V1_SESSIONS}\" WHERE thread_id = ?1"),
            thread_id,
        )?;
        info.fill([provider], [], [session, thread]);
    }

    const RUNTIME: &str = "provider_session_runtime";
    if (info.provider.is_none() || info.native_session_id.is_none())
        && schema.has(RUNTIME, "thread_id")
    {
        let cursor = schema.text(RUNTIME, "resume_cursor_json");
        let [provider, resume, session, thread] = names(
            reader,
            "session_runtime",
            [
                schema.text(RUNTIME, "provider_name"),
                json_text(&cursor, "$.resume"),
                json_text(&cursor, "$.sessionId"),
                json_text(&cursor, "$.threadId"),
            ],
            &format!("FROM \"{RUNTIME}\" WHERE thread_id = ?1"),
            thread_id,
        )?;
        info.fill([provider], [], [resume, session, thread]);
    }

    Ok(info)
}
