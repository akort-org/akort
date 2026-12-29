//! The event log: change identity and ordered reads.

use akort_proto::v1;
use akort_proto::v1::event::Change;
use prost::Message;
use rusqlite::{Connection, params};

use super::codec;
use crate::error::DaemonError;
use crate::state::Entity;
use crate::stream::EventScope;

pub fn change_identity(change: &Change) -> (String, String) {
    use crate::state::ref_id;
    let (kind, id) = match change {
        Change::Agent(v) => (v1::Agent::KIND, ref_id(&v.r#ref)),
        Change::Mission(v) => (v1::Mission::KIND, ref_id(&v.r#ref)),
        Change::Wave(v) => (v1::Wave::KIND, ref_id(&v.r#ref)),
        Change::QueueItem(v) => (v1::QueueItem::KIND, ref_id(&v.r#ref)),
        Change::TranscriptItem(v) => (v1::TranscriptItem::KIND, ref_id(&v.r#ref)),
        Change::OwnerRequest(v) => (v1::OwnerRequest::KIND, ref_id(&v.r#ref)),
        Change::PlanNode(v) => (v1::PlanNode::KIND, v.id.clone()),
        Change::Finding(v) => (v1::Finding::KIND, ref_id(&v.r#ref)),
        Change::Pin(v) => (v1::Pin::KIND, v.agent_id.clone()),
        Change::Account(v) => (v1::Account::KIND, ref_id(&v.r#ref)),
        Change::RouteEvent(v) => (v1::RouteEvent::KIND, ref_id(&v.r#ref)),
        Change::Environment(v) => (v1::Environment::KIND, ref_id(&v.r#ref)),
        Change::Receipt(v) => ("receipts", v.client_request_id.clone()),
        Change::RecoveryBatch(v) => (v1::RecoveryBatch::KIND, v.recovery_id.clone()),
        Change::RecoveryLead(v) => (v1::RecoveryLeadEntry::KIND, v.key()),
        Change::Edge(v) => (v1::Edge::KIND, ref_id(&v.r#ref)),
        Change::QuotaWindow(v) => (v1::QuotaWindow::KIND, ref_id(&v.r#ref)),
        Change::ConnectionRoute(v) => (v1::ConnectionRoute::KIND, ref_id(&v.r#ref)),
        Change::PullRequest(v) => (v1::PullRequest::KIND, ref_id(&v.r#ref)),
        Change::ScheduledTask(v) => (v1::ScheduledTask::KIND, v.id.clone()),
        Change::Project(v) => (v1::Project::KIND, ref_id(&v.r#ref)),
        Change::Deleted(r) | Change::Invalidated(r) => return (r.kind.clone(), r.id.clone()),
    };
    (kind.to_owned(), id)
}

/// A page ends once its decoded bodies reach this, so it holds at most this plus one body.
pub(super) const PAGE_BYTES: usize = 8 << 20;

/// One logged event with its cursor; the scope is `None` on events older than migration 0003.
pub type LoggedEvent = (u64, v1::Event, Option<EventScope>);

/// What one snapshot of `event_log` still answers for one stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogBounds {
    /// The highest cursor ever committed, even if its event is gone.
    pub head: u64,
    /// The highest cursor retention deleted, 0 when it deleted none.
    pub pruned_through: u64,
}

/// A ranged read of `event_log`.
#[derive(Debug)]
pub enum EventPage {
    /// Events past the asked cursor, up to this one, are gone: the reader must reload state instead.
    Pruned { pruned_through: u64 },
    /// The next events still logged, in cursor order; a skipped cursor was never logged, and only an empty page ends the range.
    Events(Vec<LoggedEvent>),
}

const BOUNDS: &str = "SELECT
     (SELECT MAX(cursor) FROM event_log WHERE environment_id = ?1 AND stream_epoch = ?2),
     (SELECT pruned_through FROM event_log_floor WHERE environment_id = ?1 AND stream_epoch = ?2)";

/// The only read of the head: one statement, so both bounds come from one snapshot.
pub fn log_bounds(conn: &Connection, env: &str, epoch: &str) -> Result<LogBounds, DaemonError> {
    let (newest, pruned_through): (Option<i64>, Option<i64>) = conn
        .prepare_cached(BOUNDS)?
        .query_row([env, epoch], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let cursor = |value: Option<i64>| {
        let value = value.unwrap_or(0);
        u64::try_from(value)
            .map_err(|_| DaemonError::Corrupt(format!("event log cursor {value} is negative")))
    };
    let pruned_through = cursor(pruned_through)?;
    Ok(LogBounds {
        head: cursor(newest)?.max(pruned_through),
        pruned_through,
    })
}

/// Runs `read` on one snapshot: the caller's open transaction, or a read transaction of its own.
#[doc(hidden)]
pub fn with_coherent_snapshot<R>(
    sql: &Connection,
    read: impl FnOnce(&Connection) -> Result<R, DaemonError>,
) -> Result<R, DaemonError> {
    if sql.is_autocommit() {
        let tx = sql.unchecked_transaction()?;
        let out = read(&tx);
        let _ = tx.rollback();
        out
    } else {
        read(sql)
    }
}

/// Up to `limit` events in `(after, through]`, fewer when their bodies are large but never none while one is left, or [`EventPage::Pruned`] when some past `after` were deleted.
pub fn read_events(
    conn: &Connection,
    env: &str,
    epoch: &str,
    after: u64,
    through: u64,
    limit: usize,
) -> Result<EventPage, DaemonError> {
    with_coherent_snapshot(conn, |conn| {
        let LogBounds { pruned_through, .. } = log_bounds(conn, env, epoch)?;
        if after < pruned_through {
            return Ok(EventPage::Pruned { pruned_through });
        }
        logged_events(conn, env, epoch, after, through, limit).map(EventPage::Events)
    })
}

fn logged_events(
    conn: &Connection,
    env: &str,
    epoch: &str,
    after: u64,
    through: u64,
    limit: usize,
) -> Result<Vec<LoggedEvent>, DaemonError> {
    let mut stmt = conn.prepare(
        "SELECT cursor, body, codec, scope FROM event_log WHERE environment_id = ?1 AND stream_epoch = ?2 AND cursor > ?3 AND cursor <= ?4 ORDER BY cursor LIMIT ?5",
    )?;
    let mut rows = stmt.query(params![
        env,
        epoch,
        after as i64,
        through as i64,
        limit as i64
    ])?;
    let (mut events, mut held) = (Vec::new(), 0);
    while held < PAGE_BYTES
        && let Some(row) = rows.next()?
    {
        let cursor: i64 = row.get(0)?;
        let stored = row.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
        let body = codec::decode(&format_args!("event {cursor}"), row.get(2)?, stored)?;
        let scope: Option<Vec<u8>> = row.get(3)?;
        let scope = scope
            .map(|bytes| EventScope::decode(bytes.as_slice()))
            .transpose()?;
        held += body.len();
        events.push((cursor as u64, v1::Event::decode(body.as_ref())?, scope));
    }
    Ok(events)
}
