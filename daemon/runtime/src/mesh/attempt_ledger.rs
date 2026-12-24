use rusqlite::params;

use crate::Io;
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, issue};
use crate::mesh::QuarantineState;
use crate::mesh::quarantine::{
    AttemptBinding, AttemptKey, AttemptLedger, decode_packs, encode_packs, reject, ttl_ms,
};

impl AttemptLedger for AkortDaemon {
    fn begin<'a>(
        &'a self,
        key: &'a AttemptKey,
        binding: &'a AttemptBinding,
    ) -> Io<'a, Result<bool, DaemonError>> {
        let (d, a, dir) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
        );
        let binding = binding.clone();
        Box::pin(async move {
            let (Ok(epoch), Ok(fence)) = (
                i64::try_from(binding.owner_epoch),
                i64::try_from(binding.dispatch_fence),
            ) else {
                return Err(reject("attempt binding exceeds i64"));
            };
            host_write(self, move |sql| {
                sql.execute(
                    "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state,
                       origin_env_id, repo_id, owner_epoch, dispatch_fence, ref_name)
                     VALUES (?1, ?2, ?3, 'receiving', ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (dispatch_id, attempt_id) DO NOTHING",
                    params![
                        d,
                        a,
                        dir,
                        binding.origin_env_id,
                        binding.repo_id,
                        epoch,
                        fence,
                        binding.ref_name
                    ],
                )
            })
            .await
            .map(|rows| rows == 1)
        })
    }

    fn transition<'a>(
        &'a self,
        key: &'a AttemptKey,
        from: QuarantineState,
        to: QuarantineState,
        tip_sha: Option<&'a str>,
    ) -> Io<'a, Result<bool, DaemonError>> {
        let (d, a, dir) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
        );
        let (from, to) = (from.as_str(), to.as_str());
        let tip = tip_sha.map(str::to_owned);
        Box::pin(async move {
            if to == QuarantineState::Staged.as_str() {
                return Err(reject("an attempt is staged only by mark_staged"));
            }
            host_write(self, move |sql| {
                sql.execute(
                    "UPDATE quarantine_attempts SET state = ?5, tip_sha = COALESCE(?6, tip_sha)
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3 AND state = ?4
                       AND (?6 IS NULL OR tip_sha IS NULL OR tip_sha = ?6)",
                    params![d, a, dir, from, to, tip],
                )
            })
            .await
            .map(|rows| rows == 1)
        })
    }

    fn mark_staged<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        pin: &'a [u8],
    ) -> Io<'a, Result<bool, DaemonError>> {
        let (d, a, dir, tip, pin) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
            tip_sha.to_owned(),
            pin.to_vec(),
        );
        let clock = self.mesh().clock().clone();
        Box::pin(async move {
            host_write(self, move |sql| {
                // Staging stamps the A2 clock; a peer attempt needs its origin still pinned under `pin` (#11, B7).
                let wnow = clock.now_ms();
                sql.execute(
                    "UPDATE quarantine_attempts SET state = 'staged', pin_ed25519 = ?5, staged_at_ms = ?6,
                       gc_due_at_ms = CASE WHEN direction = 'peer_receive' THEN ?6 + ?7 ELSE gc_due_at_ms END
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3
                       AND state = 'imported_unreferenced' AND tip_sha = ?4
                       AND (direction <> 'peer_receive'
                            OR EXISTS (SELECT 1 FROM mesh_peer_pins p
                                       WHERE p.env_id = quarantine_attempts.origin_env_id AND p.revoked = 0
                                         AND p.ed25519_pub = ?5))",
                    params![d, a, dir, tip, pin, wnow, ttl_ms()],
                )
            })
            .await
            .map(|rows| rows == 1)
        })
    }

    fn imported<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        packs: &'a [String],
    ) -> Io<'a, Result<bool, DaemonError>> {
        let (d, a, dir, tip) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
            tip_sha.to_owned(),
        );
        let packs = encode_packs(packs);
        Box::pin(async move {
            host_write(self, move |sql| {
                sql.execute(
                    "UPDATE quarantine_attempts SET state = 'imported_unreferenced', tip_sha = ?4,
                       pack_names = ?5
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3 AND state = 'verified'
                       AND (tip_sha IS NULL OR tip_sha = ?4) AND pack_names IS NULL",
                    params![d, a, dir, tip, packs],
                )
            })
            .await
            .map(|rows| rows == 1)
        })
    }

    fn packs<'a>(
        &'a self,
        key: &'a AttemptKey,
    ) -> Io<'a, Result<Option<Vec<String>>, DaemonError>> {
        let (d, a, dir) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
        );
        Box::pin(async move {
            self.query_ledger(move |sql| {
                let names: Option<Option<String>> = sql
                    .query_row(
                        "SELECT pack_names FROM quarantine_attempts
                         WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3",
                        params![d, a, dir],
                        |row| row.get(0),
                    )
                    .map(Some)
                    .or_else(|error| match error {
                        rusqlite::Error::QueryReturnedNoRows => Ok(None),
                        other => Err(other),
                    })?;
                Ok(names.flatten().as_deref().map(decode_packs))
            })
            .await
            .map_err(|status| DaemonError::Invalid(status.message().to_owned()))
        })
    }

    fn mark_published<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        at_ms: i64,
    ) -> Io<'a, Result<(), DaemonError>> {
        let (d, a, dir, tip) = (
            key.dispatch_id.clone(),
            key.attempt_id.clone(),
            key.direction.as_str(),
            tip_sha.to_owned(),
        );
        Box::pin(async move {
            let rows = host_write(self, move |sql| {
                sql.execute(
                    "UPDATE quarantine_attempts SET published_at = ?4
                     WHERE dispatch_id = ?1 AND attempt_id = ?2 AND direction = ?3 AND state = 'staged'
                       AND tip_sha = ?5",
                    params![d, a, dir, at_ms, tip],
                )
            })
            .await?;
            if rows != 1 {
                return Err(DaemonError::Invalid(format!(
                    "attempt {} is not staged; published_at not recorded",
                    key.attempt_id
                )));
            }
            Ok(())
        })
    }
}

async fn host_write(
    daemon: &AkortDaemon,
    write: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<usize> + Send + 'static,
) -> Result<usize, DaemonError> {
    daemon
        .host(move |tx| write(tx.sql()).map_err(|_| issue(akort_proto::v1::IssueCode::Unsupported)))
        .await
        .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
        .map_err(|_| DaemonError::Invalid("quarantine_attempts write rejected".into()))
}

#[cfg(all(test, target_os = "linux"))]
mod tests;
