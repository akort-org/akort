//! The event log: change identity and ordered reads.

use akort_proto::v1;
use akort_proto::v1::event::Change;
use prost::Message;
use rusqlite::{Connection, params};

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

pub fn read_events(
    conn: &Connection,
    env: &str,
    epoch: &str,
    after: u64,
    through: u64,
    limit: usize,
) -> Result<Vec<(u64, v1::Event, Option<EventScope>)>, DaemonError> {
    let mut stmt = conn.prepare(
        "SELECT cursor, body, scope FROM event_log WHERE environment_id = ?1 AND stream_epoch = ?2 AND cursor > ?3 AND cursor <= ?4 ORDER BY cursor LIMIT ?5",
    )?;
    let mut rows = stmt.query(params![
        env,
        epoch,
        after as i64,
        through as i64,
        limit as i64
    ])?;
    let mut events = Vec::new();
    while let Some(row) = rows.next()? {
        let cursor: i64 = row.get(0)?;
        let body: Vec<u8> = row.get(1)?;
        let scope: Option<Vec<u8>> = row.get(2)?;
        let scope = scope
            .map(|bytes| EventScope::decode(bytes.as_slice()))
            .transpose()?;
        events.push((cursor as u64, v1::Event::decode(body.as_slice())?, scope));
    }
    Ok(events)
}
