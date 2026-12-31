//! Writes tokens that a host refreshed in its own home back into the account home, through pinned folders only.

use std::os::fd::AsFd;
use std::path::Path;

use akort_daemon_routing::routing::accounts::{LocalLoginOutcome, local_logins};
use akort_providers::pool::PoolError;
use akort_providers::private_dir::{
    open_pinned_private_dir, read_private_file_at, stage_private_file_at,
};
use rustix::fs::{Mode, fchmod};
use serde_json::{Map, Value};

use super::{WriteBackOutcome, sha256_bytes};
use crate::auth::LOGIN_FILE;
use crate::home::{OPENCODE_DATA_COMPONENTS, open_account_opencode_dir};
use crate::login_store::{
    DbLogin, MAX_AUTH_FILE_BYTES, is_rotation, read_account_auth_at, read_db,
};

/// The freshest of `candidates` that is `current` after a refresh.
fn freshest<'a>(
    current: &Value,
    candidates: impl IntoIterator<Item = Option<&'a Value>>,
) -> Option<&'a Value> {
    let mut best = None;
    for candidate in candidates.into_iter().flatten() {
        if is_rotation(best.unwrap_or(current), candidate) {
            best = Some(candidate);
        }
    }
    best
}

/// Revision-pinned write-back of strictly fresher OAuth entries from `owner_runtime_home` to `account_home`.
pub(super) fn sync_rotated_oauth_to_account_home(
    owner_runtime_home: &Path,
    account_home: &Path,
    expected_account_auth_sha256: &[u8; 32],
) -> Result<WriteBackOutcome, PoolError> {
    let Some(acct_fd) = open_account_opencode_dir(account_home)? else {
        return Ok(WriteBackOutcome::Settled);
    };
    let Some(current_bytes) = read_account_auth_at(acct_fd.as_fd())? else {
        tracing::warn!(
            code = "opencode_oauth_writeback_skipped_changed",
            "skipping OAuth write-back because account auth credentials disappeared"
        );
        return Ok(WriteBackOutcome::Settled);
    };
    if sha256_bytes(&current_bytes) != *expected_account_auth_sha256 {
        tracing::warn!(
            code = "opencode_oauth_writeback_skipped_changed",
            "skipping OAuth write-back because account auth.json changed since lease acquisition"
        );
        return Ok(WriteBackOutcome::Settled);
    }
    let Ok(mut acct_map) = serde_json::from_slice::<Map<String, Value>>(&current_bytes) else {
        return Ok(WriteBackOutcome::Settled);
    };
    let rt_fd = match open_pinned_private_dir(owner_runtime_home, &OPENCODE_DATA_COMPONENTS, false)
    {
        Ok(Some(fd)) => fd,
        Ok(None) => return Ok(WriteBackOutcome::Settled),
        Err(err) => {
            tracing::warn!(code = "opencode_oauth_sync_back_skipped", reason = %err, "skipping OAuth sync-back from unverified runtime home");
            return Ok(WriteBackOutcome::Settled);
        }
    };
    let db_creds = match read_db(rt_fd.as_fd()) {
        Ok(DbLogin::Present { entries, .. }) => entries,
        Ok(DbLogin::Absent) => Map::new(),
        Err(err) => {
            tracing::warn!(code = "opencode_oauth_sync_back_db_skipped", reason = %err, "skipping runtime opencode.db during OAuth sync-back");
            Map::new()
        }
    };
    let json_creds = read_private_file_at(rt_fd.as_fd(), LOGIN_FILE, MAX_AUTH_FILE_BYTES)
        .inspect_err(|err| tracing::warn!(code = "opencode_oauth_sync_back_json_skipped", reason = %err, "skipping runtime auth.json during OAuth sync-back"))
        .ok()
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<Map<String, Value>>(&bytes).ok());
    let mut updated = false;
    for (pid, existing_val) in acct_map.iter_mut() {
        let candidates = [
            db_creds.get(pid.trim_end_matches('/')),
            json_creds.as_ref().and_then(|m| m.get(pid)),
        ];
        if let Some(winner) = freshest(existing_val, candidates) {
            *existing_val = winner.clone();
            updated = true;
        }
    }
    if !updated {
        return Ok(WriteBackOutcome::Settled);
    }
    let bytes = serde_json::to_vec(&Value::Object(acct_map))
        .map_err(|e| PoolError::Launch(format!("opencode: encoding synced auth: {e}")))?;
    let staged = stage_private_file_at(acct_fd.as_fd(), LOGIN_FILE, &bytes)?;
    let canon_acct = std::fs::canonicalize(account_home).ok();

    // Publish critical section: serialized against relogin start/end in `local_logins()`.
    let logins = local_logins().0.lock();
    let relogin_active = logins.statuses.values().any(|status| {
        status.outcome == LocalLoginOutcome::Running
            && same_account_home(account_home, canon_acct.as_deref(), &status.isolated_home)
    });
    if relogin_active {
        drop(logins);
        drop(staged);
        tracing::warn!(
            code = "opencode_oauth_writeback_skipped_relogin_active",
            "deferring OAuth write-back because a local relogin is active for this account"
        );
        return Ok(WriteBackOutcome::DeferredReloginActive);
    }
    let latest = read_account_auth_at(acct_fd.as_fd())?;
    if latest.as_deref().map(sha256_bytes) != Some(*expected_account_auth_sha256) {
        drop(logins);
        drop(staged);
        tracing::warn!(
            code = "opencode_oauth_writeback_skipped_changed",
            "skipping OAuth write-back because account auth.json changed before publish"
        );
        return Ok(WriteBackOutcome::Settled);
    }
    fchmod(acct_fd.as_fd(), Mode::RWXU).map_err(|e| {
        PoolError::Launch(format!("opencode: chmod account opencode dir 0700: {e}"))
    })?;
    staged.publish()?;
    drop(logins);
    Ok(WriteBackOutcome::Settled)
}

fn same_account_home(acct: &Path, canon_acct: Option<&Path>, candidate: &Path) -> bool {
    if candidate.as_os_str().is_empty() {
        return false;
    }
    if acct == candidate {
        return true;
    }
    match (canon_acct, std::fs::canonicalize(candidate).ok()) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}
