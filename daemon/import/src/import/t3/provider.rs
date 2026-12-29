// SPDX-License-Identifier: AGPL-3.0-only
//! Provider, model, and native session resolution for T3 Code threads.

use serde_json::Value;

use super::reader::{Query, ReadError, Reader};
use super::schema::Schema;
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

/// A refused lookup leaves the provider of that thread empty; the reader has already warned.
fn optional<T>(read: Result<Option<T>, ReadError>) -> Result<Option<T>, Rejection> {
    match read {
        Ok(found) => Ok(found),
        Err(ReadError::NoIndex(_) | ReadError::Budget) => Ok(None),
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

    if let Some(pt_id) = active_provider_thread_id
        && !pt_id.is_empty()
        && schema.has(
            "orchestration_v2_projection_provider_threads",
            "provider_thread_id",
        )
    {
        const T: &str = "orchestration_v2_projection_provider_threads";
        let query = format!(
            "SELECT {driver}, {inst}, {prov}, {payload}
                 FROM \"{T}\" WHERE provider_thread_id = ?1 LIMIT 1",
            driver = schema.text(T, "driver"),
            inst = schema.text(T, "provider_instance_id"),
            prov = schema.text(T, "provider"),
            payload = schema.text(T, "payload_json"),
        );
        if let Some((driver, inst, prov, payload)) = optional(reader.one(
            Query {
                name: "provider_thread",
                sql: &query,
            },
            &[&pt_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        ))? {
            info.provider = driver.or(prov).or(inst).filter(|s| !s.trim().is_empty());
            if let Some(payload) = payload
                && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&payload)
            {
                info.native_session_id = obj
                    .get("nativeThreadRef")
                    .and_then(|r| non_empty_str(r.get("nativeId")))
                    .or_else(|| non_empty_str(obj.get("nativeSessionId")))
                    .map(str::to_owned);
                if info.model.is_none() {
                    info.model = non_empty_str(obj.get("model")).map(str::to_owned);
                }
            }
        }
    }

    if (info.provider.is_none() || info.model.is_none() || info.native_session_id.is_none())
        && schema.has("orchestration_v2_projection_provider_sessions", "thread_id")
    {
        const T: &str = "orchestration_v2_projection_provider_sessions";
        let order = if schema.has(T, "updated_at") {
            "ORDER BY updated_at DESC"
        } else {
            ""
        };
        let query = format!(
            "SELECT {prov}, {model}, {payload}
                 FROM \"{T}\" WHERE thread_id = ?1 {order} LIMIT 1",
            prov = schema.text(T, "provider"),
            model = schema.text(T, "model"),
            payload = schema.text(T, "payload_json"),
        );
        if let Some((prov, model, payload)) = optional(reader.one(
            Query {
                name: "provider_session",
                sql: &query,
            },
            &[&thread_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        ))? {
            if info.provider.is_none() {
                info.provider = prov.filter(|s| !s.trim().is_empty());
            }
            if info.model.is_none() {
                info.model = model.filter(|s| !s.trim().is_empty());
            }
            if info.native_session_id.is_none()
                && let Some(payload) = payload
                && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&payload)
            {
                info.native_session_id = non_empty_str(obj.get("nativeSessionId"))
                    .or_else(|| non_empty_str(obj.get("resume")))
                    .map(str::to_owned);
            }
        }
    }

    if (info.provider.is_none() || info.native_session_id.is_none())
        && schema.has("projection_thread_sessions", "thread_id")
    {
        const T: &str = "projection_thread_sessions";
        let query = format!(
            "SELECT {prov}, {sid}, {ptid} FROM \"{T}\" WHERE thread_id = ?1 LIMIT 1",
            prov = schema.text(T, "provider_name"),
            sid = schema.text(T, "provider_session_id"),
            ptid = schema.text(T, "provider_thread_id"),
        );
        if let Some((prov, sid, ptid)) = optional(reader.one(
            Query {
                name: "thread_session",
                sql: &query,
            },
            &[&thread_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        ))? {
            if info.provider.is_none() {
                info.provider = prov.filter(|s| !s.trim().is_empty());
            }
            if info.native_session_id.is_none() {
                info.native_session_id = sid
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| ptid.filter(|s| !s.trim().is_empty()));
            }
        }
    }

    if (info.provider.is_none() || info.native_session_id.is_none())
        && schema.has("provider_session_runtime", "thread_id")
    {
        const T: &str = "provider_session_runtime";
        let query = format!(
            "SELECT {prov}, {cursor} FROM \"{T}\" WHERE thread_id = ?1 LIMIT 1",
            prov = schema.text(T, "provider_name"),
            cursor = schema.text(T, "resume_cursor_json"),
        );
        if let Some((prov, cursor)) = optional(reader.one(
            Query {
                name: "session_runtime",
                sql: &query,
            },
            &[&thread_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        ))? {
            if info.provider.is_none() {
                info.provider = prov.filter(|s| !s.trim().is_empty());
            }
            if info.native_session_id.is_none()
                && let Some(cursor) = cursor
                && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&cursor)
            {
                info.native_session_id = non_empty_str(obj.get("resume"))
                    .or_else(|| non_empty_str(obj.get("sessionId")))
                    .or_else(|| non_empty_str(obj.get("threadId")))
                    .map(str::to_owned);
            }
        }
    }

    Ok(info)
}
