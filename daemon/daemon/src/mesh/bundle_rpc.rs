use std::path::PathBuf;
use std::sync::Arc;

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::mesh::bundle::{
    GC_BATCH, GC_DUE, GcPass, GcRow, Received, Staged, answer_negotiation, check_candidates,
    check_claims, mesh_sender, missing_receipt, reject, stage_present_tip,
};
use crate::mesh::dispatch::{DispatchHost, receive_into_attempt};
use crate::mesh::quarantine::{AttemptKey, QuarantineRequest, remove_attempt};
use crate::mesh::{ConnCtx, QuarantineDirection, dispatch};
use crate::v1;

/// Peer side: answers only from the calling origin's own mirror of `repo_id` (never another origin's),
/// and never creates it; an origin with no mirror yet shares no base.
pub async fn negotiate_bundle_refs(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    request: v1::NegotiateBundleRefsRequest,
) -> Result<v1::NegotiateBundleRefsResponse, DaemonError> {
    let origin = mesh_sender(ctx)?.to_owned();
    dispatch::pinned_ed25519(daemon, &origin).await?;
    check_candidates(&request.candidate_tips)?;
    negotiate_with(&DispatchHost::for_daemon(daemon)?, &origin, &request).await
}

/// The pin-checked core: `origin`'s own mirror only; an absent mirror is answered, never created.
pub(crate) async fn negotiate_with(
    host: &DispatchHost,
    origin: &str,
    request: &v1::NegotiateBundleRefsRequest,
) -> Result<v1::NegotiateBundleRefsResponse, DaemonError> {
    let path = host.layout.mirror(origin, &request.repo_id)?;
    if !path.join("objects").is_dir() {
        return Ok(v1::NegotiateBundleRefsResponse::default());
    }
    let mirror = host.owned_repo(&path, Vec::new())?;
    answer_negotiation(&mirror, &request.candidate_tips).await
}

/// A dispatch this host already tombstoned at or past `fence` takes no more bundles.
async fn tombstoned(
    daemon: &AkortDaemon,
    dispatch_id: &str,
    fence: u64,
) -> Result<bool, DaemonError> {
    let id = dispatch_id.to_owned();
    daemon
        .query_ledger(move |sql| {
            Ok(sql.query_row(
                "SELECT EXISTS (SELECT 1 FROM dispatch_tombstones WHERE dispatch_id = ?1 AND dispatch_fence >= ?2)",
                rusqlite::params![id, fence as i64],
                |row| row.get(0),
            )?)
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))
}

/// Peer side of op A/B for a dispatch bundle: signed manifest against the origin's pin, digest, then
/// quarantine into the mirror. An `EmptyDeltaNotice` only stages a tip the mirror already holds.
/// §2.5: UNAVAILABLE until peer lanes finished boot reconcile (an embedded listener can serve before that).
pub async fn stream_git_bundle<S>(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    chunks: S,
) -> Result<v1::BundleReceipt, tonic::Status>
where
    S: tokio_stream::Stream<Item = Result<v1::BundleChunk, tonic::Status>> + Unpin,
{
    if !super::peer_lane::lanes_ready(daemon) {
        return Err(tonic::Status::unavailable("peer lanes are not ready"));
    }
    Ok(receive_dispatch_bundle(daemon, ctx, chunks).await?)
}

async fn receive_dispatch_bundle<S>(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    chunks: S,
) -> Result<v1::BundleReceipt, DaemonError>
where
    S: tokio_stream::Stream<Item = Result<v1::BundleChunk, tonic::Status>> + Unpin,
{
    let origin = mesh_sender(ctx)?.to_owned();
    let lanes = DispatchHost::for_daemon(daemon)?;
    let pinned = dispatch::pinned_ed25519(daemon, &origin).await?;
    receive_into_attempt(
        &lanes,
        chunks,
        async |received: Received, attempt_dir: PathBuf| {
            let claims = check_claims(&origin, &pinned, &received)?;
            let dispatch_id = claims.dispatch_id.clone();
            if tombstoned(daemon, &dispatch_id, claims.binding.dispatch_fence).await? {
                return Err(reject("late bundle for a tombstoned dispatch"));
            }
            let mirror = lanes.layout.mirror(&origin, &claims.binding.repo_id)?;
            lanes.owned_repo(&mirror, Vec::new())?;
            let attempt_id = attempt_dir
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| reject("attempt dir has no name"))?
                .to_owned();
            let request = QuarantineRequest {
                key: AttemptKey {
                    dispatch_id: dispatch_id.clone(),
                    attempt_id,
                    direction: QuarantineDirection::PeerReceive,
                },
                advertised_ref: claims.binding.ref_name.clone(),
                binding: claims.binding,
                attempt_dir: attempt_dir.clone(),
                bundle: received.path.clone(),
                mirror,
                mirror_alternates: Vec::new(),
                expected_prerequisites: claims.prerequisites,
                expected_tip: claims.expected_tip,
                ro_dir: lanes.layout.ro_dir(),
            };
            let quarantine = lanes.quarantine();
            let staged = match &claims.empty_delta_tip {
                Some(tip) => stage_present_tip(&quarantine, &request, tip, &pinned).await?,
                None => {
                    let missing = quarantine
                        .missing_prerequisites(&request, &request.expected_prerequisites)
                        .await?;
                    if !missing.is_empty() {
                        remove_attempt(&request.attempt_dir)?;
                        return Ok(missing_receipt(&dispatch_id, missing));
                    }
                    Staged::Done(quarantine.quarantine(&request, &pinned).await?)
                }
            };
            Ok(match staged {
                Staged::Missing(shas) => missing_receipt(&dispatch_id, shas),
                Staged::Done(staged) => v1::BundleReceipt {
                    dispatch_id,
                    accepted: true,
                    staging_ref: staged.staging_ref,
                    verified_tip_sha: staged.tip_sha,
                    ..Default::default()
                },
            })
        },
    )
    .await
}

async fn gc_write<R: Send + 'static>(
    daemon: &AkortDaemon,
    write: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<R> + Send + 'static,
) -> Result<R, DaemonError> {
    daemon
        .host(move |tx| {
            write(tx.sql())
                .map_err(|_| crate::error::issue(akort_proto::v1::IssueCode::Unsupported))
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
        .map_err(|_| DaemonError::Invalid("staged-attempt GC write rejected".into()))
}

/// A2 (§2.7): one bounded pass over staged peer attempts no Start pinned within the TTL. An unclaimed row is
/// claimed in a writer tx first (a pin that won the race keeps it); an already claimed row (a crash or failed
/// removal after its claim) resumes straight to removal. Removal deletes exactly `AttemptKey::staging_ref()`
/// at its tip under the `MirrorLock`; an absent ref is done. Objects are never reclaimed (N7).
pub async fn collect_staged_attempts(
    host: &DispatchHost,
    wnow: i64,
) -> Result<GcPass, DaemonError> {
    let daemon = &host.daemon;
    let selected: Vec<GcRow> = daemon
        .query_ledger(move |sql| {
            let mut statement = sql.prepare(&format!(
                "SELECT dispatch_id, attempt_id, origin_env_id, repo_id, tip_sha, gc_claimed_at_ms, staged_at_ms
                 FROM quarantine_attempts WHERE {GC_DUE} ORDER BY gc_due_at_ms LIMIT {GC_BATCH}"
            ))?;
            let rows = statement.query_map(rusqlite::params![wnow], |row| {
                let origin: Option<String> = row.get(2)?;
                let repo: Option<String> = row.get(3)?;
                Ok(GcRow {
                    key: AttemptKey {
                        dispatch_id: row.get(0)?,
                        attempt_id: row.get(1)?,
                        direction: QuarantineDirection::PeerReceive,
                    },
                    mirror: origin.zip(repo),
                    tip: row.get(4)?,
                    claimed: row.get::<_, Option<i64>>(5)?.is_some(),
                    staged_at_ms: row.get::<_, Option<i64>>(6)?.unwrap_or(0),
                })
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?;
    let processed = selected.len();
    let ttl = i64::try_from(super::quarantine::STAGED_ATTEMPT_TTL.as_millis()).unwrap_or(i64::MAX);
    let unclaimed: Vec<AttemptKey> = selected
        .iter()
        .filter(|row| !row.claimed)
        .map(|row| row.key.clone())
        .collect();
    let won: Vec<bool> = gc_write(daemon, move |sql| {
        unclaimed
            .iter()
            .map(|key| {
                let rows = sql.execute(
                    "UPDATE quarantine_attempts SET gc_claimed_at_ms = ?3
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = 'peer_receive'
                       AND state = 'staged' AND pinned_at_ms IS NULL AND gc_claimed_at_ms IS NULL
                       AND staged_at_ms <= ?3 - ?4",
                    rusqlite::params![key.dispatch_id, key.attempt_id, wnow, ttl],
                )?;
                Ok(rows == 1)
            })
            .collect()
    })
    .await?;
    let mut won = won.into_iter();
    let removable: Vec<GcRow> = selected
        .into_iter()
        .filter(|row| row.claimed || won.next() == Some(true))
        .collect();

    let mut groups: std::collections::BTreeMap<Option<(String, String)>, Vec<GcRow>> =
        Default::default();
    for row in removable {
        groups.entry(row.mirror.clone()).or_default().push(row);
    }
    let (mut done, mut failed) = (Vec::new(), Vec::new());
    for (mirror, rows) in groups {
        match remove_staging_refs(host, mirror.as_ref(), &rows).await {
            Ok(()) => done.extend(rows.into_iter().map(|row| row.key)),
            Err(error) => {
                tracing::warn!(%error, "staged-attempt GC removal failed; backing off");
                failed.extend(rows);
            }
        }
    }
    let sweep = i64::try_from(super::host_keys::SWEEP_INTERVAL.as_millis()).unwrap_or(60_000);
    let next_due = gc_write(daemon, move |sql| {
        for key in &done {
            sql.execute(
                "UPDATE quarantine_attempts SET gc_done_at_ms = ?3
                 WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = 'peer_receive'
                   AND gc_claimed_at_ms IS NOT NULL AND gc_done_at_ms IS NULL",
                rusqlite::params![key.dispatch_id, key.attempt_id, wnow],
            )?;
        }
        for row in &failed {
            // Doubling backoff without a counter: wait as long as the row has been overdue, capped at 64 sweeps.
            let overdue = wnow.saturating_sub(row.staged_at_ms.saturating_add(ttl));
            let delay = overdue.clamp(sweep, 64 * sweep);
            sql.execute(
                "UPDATE quarantine_attempts SET gc_due_at_ms = ?3
                 WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = 'peer_receive'
                   AND gc_done_at_ms IS NULL",
                rusqlite::params![row.key.dispatch_id, row.key.attempt_id, wnow + delay],
            )?;
        }
        sql.query_row(
            &format!(
                "SELECT gc_due_at_ms FROM quarantine_attempts WHERE {GC_DUE}
                 ORDER BY gc_due_at_ms LIMIT 1"
            ),
            rusqlite::params![wnow],
            |row| row.get::<_, i64>(0),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })
    })
    .await?;
    Ok(GcPass {
        processed,
        more: processed == GC_BATCH && next_due.is_some(),
    })
}

/// Deletes each row's staging ref at its recorded tip in one transaction; refs already gone count as done.
async fn remove_staging_refs(
    host: &DispatchHost,
    mirror: Option<&(String, String)>,
    rows: &[GcRow],
) -> Result<(), DaemonError> {
    let (origin, repo) = mirror.ok_or_else(|| reject("attempt has no recorded mirror"))?;
    let path = host.layout.mirror(origin, repo)?;
    if !path.join("objects").is_dir() {
        return Ok(());
    }
    let _lock = super::quarantine::MirrorLock::acquire(&path).await?;
    let git = host.owned_repo(&path, Vec::new())?;
    let listed = git
        .run(&[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/akort/staging/",
        ])
        .await?
        .ok("for-each-ref")?;
    let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
    let mut deletes = String::new();
    for row in rows {
        let staging = row.key.staging_ref();
        let Some(held) = listed.lines().find_map(|line| {
            line.split_once(' ')
                .filter(|(_, name)| *name == staging)
                .map(|(sha, _)| sha)
        }) else {
            continue;
        };
        if row.tip.as_deref() != Some(held) {
            return Err(reject(format!("{staging} moved off its staged tip")));
        }
        deletes.push_str(&format!("delete {staging} {held}\n"));
    }
    if deletes.is_empty() {
        return Ok(());
    }
    git.run_with_stdin(&["update-ref", "--stdin"], Some(deletes.as_bytes()))
        .await?
        .ok("update-ref -d")?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
