use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::{OptionalExtension, params};

use super::guide::LANDING_INTENT_KINDS;
use crate::error::{invalid, issue, not_found};
use crate::ledger::{required, revision, target};
use crate::state::ref_id;
use crate::storage::Tx;

/// The PR a PR-mutating command addresses; its target names the PR and, when it names a lane, that lane must own it.
#[doc(hidden)]
pub fn pr_target(
    tx: &Tx,
    meta_field: &Option<v1::CommandMeta>,
) -> Result<v1::PullRequest, crate::error::Rejection> {
    let tgt = target(meta_field)?;
    let pr_id = required(tgt.entity_id.as_ref())?;
    let pr = tx
        .get::<v1::PullRequest>(&pr_id)
        .cloned()
        .ok_or_else(not_found)?;
    if tgt
        .node_id
        .as_deref()
        .is_some_and(|nid| !nid.is_empty() && nid != pr.lane_id)
    {
        return Err(invalid());
    }
    Ok(pr)
}

#[doc(hidden)]
pub fn merge_queue_state(pr: &v1::PullRequest) -> Option<v1::MergeQueueState> {
    pr.queue_state
        .and_then(|raw| v1::MergeQueueState::try_from(raw).ok())
}

#[doc(hidden)]
pub fn landing_prefix(pr: &v1::PullRequest, head_sha: Option<&str>) -> String {
    format!(
        "land:{}:{}:{}",
        pr.repo_id,
        pr.number,
        head_sha.unwrap_or_default()
    )
}

/// Landing intents of the PR's lane that have not finished, as `(intent_key, state)`; `head_sha` narrows them to one head.
#[doc(hidden)]
pub fn live_landing_intents(
    tx: &Tx,
    pr: &v1::PullRequest,
    head_sha: Option<&str>,
) -> Result<Vec<(String, String)>, crate::error::Rejection> {
    let prefix = landing_prefix(pr, head_sha);
    let mut stmt = tx
        .sql
        .prepare(&format!(
            "SELECT intent_key, state FROM outbox
             WHERE target_kind = 'plan_nodes' AND target_id = ?1 AND state != 'done'
               AND kind IN {LANDING_INTENT_KINDS} AND instr(intent_key, ?2) = 1
             ORDER BY intent_key"
        ))
        .map_err(|_| issue(IssueCode::Unsupported))?;
    stmt.query_map(params![pr.lane_id, prefix], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .and_then(|rows| rows.collect())
    .map_err(|_| issue(IssueCode::Unsupported))
}

/// Where a PR's review history waits while the PR is unlinked from `lane_id`; the id is length-prefixed and never starts with `pr-`, so no LinkPr id can equal it.
pub fn history_id(pr_id: &str, lane_id: &str) -> String {
    format!("{ARCHIVED_PR_PREFIX}{}/{pr_id}/{lane_id}", pr_id.len())
}

#[doc(hidden)]
pub const ARCHIVED_PR_PREFIX: &str = "archived-pr/";

const ARCHIVED_ROW_PREFIX: &str = "archived-row/";

/// Row key inside an archive: the archive id is length-prefixed, so no two (archive, original key) pairs share a key.
fn archived_key(archive_id: &str, original: &str) -> String {
    format!(
        "{ARCHIVED_ROW_PREFIX}{}:{archive_id}{original}",
        archive_id.len()
    )
}

fn unarchived_key(archive_id: &str, key: &str) -> Option<String> {
    let prefix = format!("{ARCHIVED_ROW_PREFIX}{}:{archive_id}", archive_id.len());
    key.strip_prefix(&prefix).map(str::to_owned)
}

fn rekey_rows<T: crate::state::TableEntity>(
    tx: &mut Tx,
    from: &str,
    to: &str,
    new_key: &dyn Fn(&str) -> Option<String>,
    parts: fn(&mut T) -> (&mut String, &mut Option<v1::Ref>),
) -> usize {
    let rows: Vec<T> = tx.rows::<T>().values().cloned().collect();
    let mut moved = 0;
    for mut row in rows {
        let (pr_id, row_ref) = parts(&mut row);
        if pr_id != from {
            continue;
        }
        let old = ref_id(row_ref);
        let Some(key) = new_key(&old) else { continue };
        if tx.get::<T>(&key).is_some_and(|existing| {
            let mut existing = existing.clone();
            *parts(&mut existing).0 != to
        }) {
            continue;
        }
        let kind = row_ref.as_ref().map(|r| r.kind.clone()).unwrap_or_default();
        let next = revision(row_ref) + 1;
        *pr_id = to.to_owned();
        *row_ref = Some(tx.make_ref(&kind, &key, next));
        tx.remove::<T>(&old);
        tx.put(row);
        moved += 1;
    }
    moved
}

/// Re-keys a PR's review threads and guide rows (the human history; forge checks are re-observed, never kept) from one PR id to another and returns how many moved.
fn move_history(
    tx: &mut Tx,
    from: &str,
    to: &str,
    new_key: &dyn Fn(&str) -> Option<String>,
) -> usize {
    rekey_rows::<v1::ReviewThread>(tx, from, to, new_key, |r| (&mut r.pr_id, &mut r.r#ref))
        + rekey_rows::<v1::GuideEntry>(tx, from, to, new_key, |r| (&mut r.pr_id, &mut r.r#ref))
}

#[doc(hidden)]
pub fn archive_history(tx: &mut Tx, pr_id: &str, lane_id: &str) -> usize {
    let archive_id = history_id(pr_id, lane_id);
    move_history(tx, pr_id, &archive_id, &|key| {
        Some(archived_key(&archive_id, key))
    })
}

#[doc(hidden)]
pub fn restore_history(tx: &mut Tx, pr_id: &str, lane_id: &str) -> usize {
    let archive_id = history_id(pr_id, lane_id);
    move_history(tx, &archive_id, pr_id, &|key| {
        unarchived_key(&archive_id, key)
    })
}

/// Cancels undelivered forge writes for the PR, optionally only of one kind.
#[doc(hidden)]
pub fn delete_pending_pr_outbox(
    tx: &mut Tx,
    pr_id: &str,
    kind: Option<&str>,
) -> Result<(), crate::error::Rejection> {
    tx.sql
        .execute(
            "DELETE FROM outbox WHERE target_kind = 'prs' AND target_id = ?1 AND state = 'pending'
             AND (?2 IS NULL OR kind = ?2)",
            params![pr_id, kind],
        )
        .map(|_| ())
        .map_err(|_| issue(IssueCode::Unsupported))
}

/// The newest red-before-green witness the PR's lane recorded at exactly `head_sha`.
pub(super) fn lane_witness_at(
    sql: &rusqlite::Connection,
    lane_id: &str,
    head_sha: &str,
) -> Result<Option<crate::storage::LaneCompletionWitness>, crate::error::Rejection> {
    let latest: Option<(String, i64)> = sql
        .query_row(
            "SELECT plan_id, attempt FROM lane_completion_witnesses
             WHERE node_id = ?1 AND head_sha = ?2 AND green_at_sha = ?2
             ORDER BY attempt DESC LIMIT 1",
            params![lane_id, head_sha],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| issue(IssueCode::Unsupported))?;
    match latest {
        Some((plan_id, attempt)) => {
            crate::storage::read_lane_completion_witness(sql, &plan_id, lane_id, attempt)
                .map_err(|_| issue(IssueCode::Unsupported))
        }
        None => Ok(None),
    }
}
