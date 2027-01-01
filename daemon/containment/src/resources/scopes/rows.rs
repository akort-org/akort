//! The rows of `resource_scopes`: everything Akort started, and when its group was seen gone.

use std::collections::BTreeSet;

use akort_proto::v1;
use chrono::{DateTime, SecondsFormat, Utc};
use prost::Message;
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::clock::from_ts;

/// Set once the sessions from before this table have their `unplaced` rows.
const BACKFILLED: &str = "resource_scopes_backfilled";
/// Runs inside akortd, so none of its sessions outlives a restart.
const IN_PROCESS_HARNESS: &str = "local-v1";
/// A `session_handles` row whose runtime may still be alive.
const LIVE_SESSION_HANDLE: &str = "(state NOT IN ('hibernated', 'closed') OR launch_marker_state <> 'idle' OR control_channel_uri IS NOT NULL)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeKind {
    Session,
    Verify,
    /// Ran inside akortd and started no process.
    InProcess,
    /// Ran outside a scope.
    Unplaced,
}

impl ScopeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Verify => "verify",
            Self::InProcess => "in_process",
            Self::Unplaced => "unplaced",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        [Self::Session, Self::Verify, Self::InProcess, Self::Unplaced]
            .into_iter()
            .find(|kind| kind.as_str() == raw)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRow {
    pub launch_id: String,
    pub kind: ScopeKind,
    pub project_id: String,
    pub agent_id: Option<String>,
    pub attempt_id: Option<String>,
    pub generation: Option<u64>,
    pub index: Option<u32>,
    pub unit: Option<String>,
    /// The kernel boot it was launched in; `None` proves nothing.
    pub boot_id: Option<String>,
    pub started_at: DateTime<Utc>,
    /// Set only once the group was seen gone.
    pub ended_at: Option<DateTime<Utc>>,
}

const COLUMNS: &str = "launch_id, kind, project_id, agent_id, attempt_id, generation, command_index, unit, boot_id, \
                       started_at, ended_at";

/// Fixed width, so text order is time order.
fn text(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn invalid(column: usize, what: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(column, Type::Text, what.into())
}

fn time(column: usize, raw: &str) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|error| invalid(column, format!("{raw:?}: {error}")))
}

fn decode(row: &Row<'_>) -> rusqlite::Result<ScopeRow> {
    let kind: String = row.get(1)?;
    let started: String = row.get(9)?;
    let ended: Option<String> = row.get(10)?;
    Ok(ScopeRow {
        launch_id: row.get(0)?,
        kind: ScopeKind::parse(&kind).ok_or_else(|| invalid(1, format!("scope kind {kind:?}")))?,
        project_id: row.get(2)?,
        agent_id: row.get(3)?,
        attempt_id: row.get(4)?,
        generation: row
            .get::<_, Option<i64>>(5)?
            .map(|value| {
                u64::try_from(value).map_err(|_| invalid(5, format!("generation {value}")))
            })
            .transpose()?,
        index: row.get(6)?,
        unit: row.get(7)?,
        boot_id: row.get(8)?,
        started_at: time(9, &started)?,
        ended_at: ended.map(|raw| time(10, &raw)).transpose()?,
    })
}

fn select(
    sql: &Connection,
    filter: &str,
    args: impl rusqlite::Params,
) -> rusqlite::Result<Vec<ScopeRow>> {
    sql.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM resource_scopes WHERE {filter} ORDER BY started_at, launch_id"
    ))?
    .query_map(args, decode)?
    .collect()
}

pub fn insert(sql: &Connection, row: &ScopeRow) -> rusqlite::Result<()> {
    let generation = row
        .generation
        .map(i64::try_from)
        .transpose()
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    sql.prepare_cached(&format!(
        "INSERT INTO resource_scopes ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
    ))?
    .execute(params![
        row.launch_id,
        row.kind.as_str(),
        row.project_id,
        row.agent_id,
        row.attempt_id,
        generation,
        row.index,
        row.unit,
        row.boot_id,
        text(row.started_at),
        row.ended_at.map(text),
    ])?;
    Ok(())
}

/// Writes an agent's `unplaced` row unless this boot already has an open one, which says the same. Rows whose permit
/// is still out (`undecided`) do not count: they may be deleted.
pub fn insert_unplaced(
    sql: &Connection,
    row: &ScopeRow,
    undecided: &BTreeSet<String>,
) -> rusqlite::Result<()> {
    if let Some(agent) = &row.agent_id
        && row.boot_id.is_some()
    {
        let known = select(
            sql,
            "agent_id = ?1 AND ended_at IS NULL AND kind = 'unplaced' AND boot_id = ?2",
            params![agent, row.boot_id],
        )?;
        if known
            .iter()
            .any(|known| !undecided.contains(&known.launch_id))
        {
            return Ok(());
        }
    }
    insert(sql, row)
}

/// For an unused permit: nothing was started under this row.
pub fn delete(sql: &Connection, launch_id: &str) -> rusqlite::Result<()> {
    sql.prepare_cached("DELETE FROM resource_scopes WHERE launch_id = ?1")?
        .execute([launch_id])?;
    Ok(())
}

pub fn end(sql: &Connection, launch_ids: &[String], at: DateTime<Utc>) -> rusqlite::Result<()> {
    let mut statement = sql.prepare_cached(
        "UPDATE resource_scopes SET ended_at = ?2 WHERE launch_id = ?1 AND ended_at IS NULL",
    )?;
    for launch_id in launch_ids {
        statement.execute(params![launch_id, text(at)])?;
    }
    Ok(())
}

pub fn open(sql: &Connection) -> rusqlite::Result<Vec<ScopeRow>> {
    select(sql, "ended_at IS NULL", [])
}

/// Open unplaced verify runs, plus open unplaced sessions whose handle is still live and not replaced by a placed session.
pub fn live_unplaced(sql: &Connection) -> rusqlite::Result<Vec<ScopeRow>> {
    let filter = format!(
        "kind = 'unplaced' AND ended_at IS NULL AND (
            agent_id IS NULL
            OR (
                EXISTS (
                    SELECT 1 FROM session_handles AS handle
                    WHERE handle.agent_id = resource_scopes.agent_id
                      AND handle.harness_key <> ?1
                      AND {LIVE_SESSION_HANDLE}
                )
                AND NOT EXISTS (
                    SELECT 1 FROM resource_scopes AS later
                    WHERE later.agent_id = resource_scopes.agent_id
                      AND later.kind = 'session'
                      AND later.started_at > resource_scopes.started_at
                )
            )
        )"
    );
    select(sql, &filter, params![IN_PROCESS_HARNESS])
}

/// Every row of the agent that is open or ended at or after `since`, whenever it started.
pub fn of_agent(
    sql: &Connection,
    agent_id: &str,
    since: DateTime<Utc>,
) -> rusqlite::Result<Vec<ScopeRow>> {
    select(
        sql,
        "agent_id = ?1 AND (ended_at IS NULL OR ended_at >= ?2)",
        params![agent_id, text(since)],
    )
}

pub fn open_of_attempt(sql: &Connection, attempt_id: &str) -> rusqlite::Result<Vec<ScopeRow>> {
    select(
        sql,
        "attempt_id = ?1 AND ended_at IS NULL",
        params![attempt_id],
    )
}

/// Ends every open row of an earlier kernel boot, since no process survives one.
pub fn end_earlier_boots(
    sql: &Connection,
    boot_id: Option<&str>,
    at: DateTime<Utc>,
) -> rusqlite::Result<()> {
    let ended = match boot_id {
        Some(boot) => sql.execute(
            "UPDATE resource_scopes SET ended_at = ?2 WHERE ended_at IS NULL AND boot_id <> ?1",
            params![boot, text(at)],
        )?,
        None => 0,
    };
    let unknown: i64 = sql.query_row(
        "SELECT COUNT(*) FROM resource_scopes WHERE ended_at IS NULL AND (boot_id IS NULL OR ?1 IS NULL)",
        params![boot_id],
        |row| row.get(0),
    )?;
    if ended > 0 {
        tracing::info!(ended, "scopes of an earlier boot are gone");
    }
    if unknown > 0 {
        tracing::warn!(
            code = "scope_boot_unknown",
            rows = unknown,
            "launches whose kernel boot is not known stay recorded as running"
        );
    }
    Ok(())
}

/// Once per database: every live session or host from before this table gets an `unplaced` row.
pub fn backfill(
    sql: &Connection,
    boot_id: Option<&str>,
    at: DateTime<Utc>,
) -> rusqlite::Result<()> {
    let done = sql
        .query_row(
            "SELECT 1 FROM meta WHERE key = ?1",
            [BACKFILLED],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if done {
        return Ok(());
    }
    let added = sql.execute(
        &format!(
            "INSERT INTO resource_scopes (launch_id, kind, project_id, agent_id, boot_id, started_at)
             SELECT DISTINCT 'unplaced:' || agent_id, 'unplaced', '', agent_id, ?1, ?2 FROM session_handles AS handle
             WHERE harness_key <> ?3
               AND {LIVE_SESSION_HANDLE}
               AND NOT EXISTS (SELECT 1 FROM resource_scopes AS row WHERE row.agent_id = handle.agent_id)"
        ),
        params![boot_id, text(at), IN_PROCESS_HARNESS],
    )?;
    sql.execute(
        "INSERT INTO meta (key, value) VALUES (?1, '1') ON CONFLICT (key) DO NOTHING",
        [BACKFILLED],
    )?;
    if added > 0 {
        tracing::info!(
            added,
            "sessions from before memory groups are recorded as unplaced"
        );
    }
    Ok(())
}

/// Deletes the ended rows no proof can ask for: those that ended before the grant of the oldest live lease. Without
/// a live lease all of them, since any later grant comes after them. Age alone never deletes one.
pub fn prune(sql: &Connection) -> rusqlite::Result<()> {
    let mut oldest: Option<DateTime<Utc>> = None;
    let mut statement =
        sql.prepare_cached("SELECT id, body FROM entities WHERE kind = 'leases'")?;
    let mut leases = statement.query([])?;
    while let Some(row) = leases.next()? {
        let id: String = row.get(0)?;
        let body: Vec<u8> = row.get(1)?;
        let granted = v1::Lease::decode(body.as_slice())
            .ok()
            .and_then(|lease| from_ts(lease.acquired_at.as_ref()?));
        let Some(granted) = granted else {
            tracing::warn!(
                code = "lease_grant_time_unknown",
                lease = %id,
                "a lease has no readable grant time; no ended scope row is deleted"
            );
            return Ok(());
        };
        oldest = Some(oldest.map_or(granted, |oldest| oldest.min(granted)));
    }
    sql.execute(
        "DELETE FROM resource_scopes WHERE ended_at IS NOT NULL AND (?1 IS NULL OR ended_at < ?1)",
        params![oldest.map(text)],
    )?;
    Ok(())
}
