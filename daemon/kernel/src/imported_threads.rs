//! Where a copied thread came from: the only writer of `imported_threads` and `imported_sessions`.

use akort_accounts::provider_name;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::session::MigratedThreadMeta;

#[cfg(test)]
mod tests;

const ORIGINS: &str = "SELECT t.agent_id, t.source, t.thread_id, t.provider, t.model, t.imported_through, s.session_id
     FROM imported_threads t
     LEFT JOIN imported_sessions s ON s.agent_id = t.agent_id AND s.ordinal = 0";

fn origin(row: &Row<'_>) -> rusqlite::Result<(String, MigratedThreadMeta)> {
    let through: i64 = row.get(5)?;
    let meta = MigratedThreadMeta {
        source_flavor: row.get(1)?,
        source_thread_id: row.get(2)?,
        source_provider: row.get(3)?,
        source_model: row.get(4)?,
        native_session_id: row.get(6)?,
        imported_through_ordinal: u64::try_from(through)
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(5, through))?,
    };
    Ok((row.get(0)?, meta))
}

/// The origin of one agent, `None` when it was not copied.
pub fn origin_of(
    sql: &Connection,
    agent_id: &str,
) -> Result<Option<MigratedThreadMeta>, rusqlite::Error> {
    sql.prepare_cached(&format!("{ORIGINS} WHERE t.agent_id = ?1"))?
        .query_row([agent_id], origin)
        .optional()
        .map(|found| found.map(|(_, meta)| meta))
}

/// Every copied agent with its origin, by agent id.
pub fn all_origins(sql: &Connection) -> Result<Vec<(String, MigratedThreadMeta)>, rusqlite::Error> {
    sql.prepare(&format!("{ORIGINS} ORDER BY t.agent_id"))?
        .query_map([], origin)?
        .collect()
}

/// The first agent that is a copy of this thread of `source`.
pub fn copy_of(
    sql: &Connection,
    source: &str,
    thread_id: &str,
) -> Result<Option<String>, rusqlite::Error> {
    sql.query_row(
        "SELECT agent_id FROM imported_threads WHERE source = ?1 AND thread_id = ?2
         ORDER BY agent_id LIMIT 1",
        [source, thread_id],
        |row| row.get(0),
    )
    .optional()
}

/// The first agent copied from a source other than `source` that holds this session, in use or not; any spelling of `provider` finds it.
pub fn held_by_other_source(
    sql: &Connection,
    source: &str,
    provider: &str,
    session_id: &str,
) -> Result<Option<String>, rusqlite::Error> {
    sql.query_row(
        "SELECT s.agent_id FROM imported_sessions s
         JOIN imported_threads t ON t.agent_id = s.agent_id
         WHERE s.provider = ?1 AND s.session_id = ?2 AND t.source <> ?3
         ORDER BY s.agent_id LIMIT 1",
        params![provider_name(provider), session_id, source],
        |row| row.get(0),
    )
    .optional()
}

/// Like [`origin_of`], but an unreadable origin is logged and counts as none.
pub fn read_migrated_thread_meta(sql: &Connection, agent_id: &str) -> Option<MigratedThreadMeta> {
    origin_of(sql, agent_id).unwrap_or_else(|error| {
        tracing::error!(agent_id, %error, "the origin of a copied thread is unreadable; it is treated as not copied");
        None
    })
}

/// One session a copied thread ran in, under the provider name its source gave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopiedSession<'a> {
    pub provider: Option<&'a str>,
    pub session_id: &'a str,
}

/// A copied thread with every session it ran in.
#[derive(Debug, Clone, Copy)]
pub struct CopiedThread<'a> {
    pub source: &'a str,
    pub thread_id: &'a str,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub imported_through: u64,
    /// The session in use first, then the earlier ones.
    pub sessions: &'a [CopiedSession<'a>],
}

/// Replaces the agent's origin inside the caller's transaction; other agents may hold the same sessions. Providers are stored under Akort's own names.
pub fn write_origin(
    sql: &Connection,
    agent_id: &str,
    thread: &CopiedThread<'_>,
) -> Result<(), rusqlite::Error> {
    let through = i64::try_from(thread.imported_through)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    delete_migrated_thread_meta(sql, agent_id)?;
    sql.execute(
        "INSERT INTO imported_threads (agent_id, source, thread_id, provider, model, imported_through)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            agent_id,
            thread.source,
            thread.thread_id,
            thread.provider.and_then(provider_name),
            thread.model,
            through
        ],
    )?;
    for (ordinal, session) in (0_i64..).zip(thread.sessions) {
        sql.execute(
            "INSERT INTO imported_sessions (agent_id, ordinal, provider, session_id)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                agent_id,
                ordinal,
                session.provider.and_then(provider_name),
                session.session_id
            ],
        )?;
    }
    Ok(())
}

/// [`write_origin`] for a thread with no earlier sessions.
pub fn write_migrated_thread_meta(
    sql: &Connection,
    agent_id: &str,
    meta: &MigratedThreadMeta,
) -> Result<(), rusqlite::Error> {
    let provider = meta.source_provider.as_deref();
    let in_use = meta
        .native_session_id
        .as_deref()
        .map(|session_id| CopiedSession {
            provider,
            session_id,
        });
    let thread = CopiedThread {
        source: &meta.source_flavor,
        thread_id: &meta.source_thread_id,
        provider,
        model: meta.source_model.as_deref(),
        imported_through: meta.imported_through_ordinal,
        sessions: in_use.as_slice(),
    };
    write_origin(sql, agent_id, &thread)
}

pub fn delete_migrated_thread_meta(
    sql: &Connection,
    agent_id: &str,
) -> Result<(), rusqlite::Error> {
    sql.execute(
        "DELETE FROM imported_sessions WHERE agent_id = ?1",
        [agent_id],
    )?;
    sql.execute(
        "DELETE FROM imported_threads WHERE agent_id = ?1",
        [agent_id],
    )?;
    Ok(())
}
