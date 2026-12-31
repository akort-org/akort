//! Single-owner durable OAuth refresh lease and atomic validated credential write-back for OpenCode.

use std::path::{Path, PathBuf};

use akort_daemon_containment::process::Liveness;
#[cfg(unix)]
use akort_daemon_routing::routing::accounts::{LocalLoginOutcome, local_logins};
use akort_providers::pool::PoolError;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::auth::LOGIN_FILE;
use crate::{HostPid, ServeBackend, create_private_dir, digest_hex, write_durably};

const OAUTH_OWNERS_SUBDIR: &str = "oauth-owners";

static OAUTH_LEASE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriteBackOutcome {
    Applied,
    SkippedChangedOrUnchanged,
    DeferredReloginActive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OAuthOwnerRecord {
    pub(crate) lease_id: String,
    pub(crate) slot: String,
    pub(crate) runtime_home: PathBuf,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) pid: Option<HostPid>,
    pub(crate) account_auth_sha256: [u8; 32],
    pub(crate) host_instance_id: String,
}

/// Active OAuth refresh ownership held by a live or starting host instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OAuthLease {
    pub(crate) lease_id: String,
    pub(crate) host_instance_id: String,
    pub(crate) account_home: PathBuf,
    pub(crate) runtime_home: PathBuf,
    pub(crate) slot: String,
    pub(crate) account_auth_sha256: [u8; 32],
}

/// Coordinates single-owner OAuth refresh leases per canonical account home across hosts and restarts.
pub(crate) struct OAuthLeaseTable {
    dir: PathBuf,
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

impl OAuthLeaseTable {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join(OAUTH_OWNERS_SUBDIR),
        }
    }

    pub(crate) fn lease_key(account_home: &Path) -> String {
        let canon =
            std::fs::canonicalize(account_home).unwrap_or_else(|_| account_home.to_path_buf());
        digest_hex(&[&canon.to_string_lossy()])[..16].to_owned()
    }

    fn file_name(key: &str) -> String {
        format!("{key}.json")
    }

    fn read_record(&self, key: &str) -> Result<Option<OAuthOwnerRecord>, PoolError> {
        match std::fs::read(self.dir.join(Self::file_name(key))) {
            Ok(bytes) => serde_json::from_slice::<OAuthOwnerRecord>(&bytes)
                .map_err(|e| e.to_string())
                .and_then(|record| {
                    match (
                        record.lease_id.is_empty(),
                        record.host_instance_id.is_empty(),
                    ) {
                        (true, _) => Err("empty lease_id".to_owned()),
                        (_, true) => Err("empty host_instance_id".to_owned()),
                        _ => Ok(Some(record)),
                    }
                })
                .map_err(|e| PoolError::Launch(format!("opencode: corrupt OAuth lease: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PoolError::Launch(format!(
                "opencode: reading OAuth lease: {e}"
            ))),
        }
    }

    fn write_record(&self, key: &str, record: &OAuthOwnerRecord) -> Result<(), PoolError> {
        create_private_dir(&self.dir)?;
        let bytes = serde_json::to_vec(record)
            .map_err(|e| PoolError::Launch(format!("opencode: encoding OAuth lease: {e}")))?;
        write_durably(&self.dir, &Self::file_name(key), &bytes)
    }

    fn remove_record(&self, key: &str) {
        if let Err(err) = std::fs::remove_file(self.dir.join(Self::file_name(key)))
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(code = "opencode_oauth_lease_remove_failed", %err, "failed to remove stale OAuth lease file");
        }
    }

    fn sync_and_release_locked(
        &self,
        key: &str,
        lease: &OAuthLease,
    ) -> Result<WriteBackOutcome, PoolError> {
        let current = self.read_record(key)?;
        if current.as_ref().map(|r| r.lease_id.as_str()) != Some(lease.lease_id.as_str()) {
            tracing::warn!(code = "opencode_oauth_writeback_lease_lost", slot = %lease.slot, lease_id = %lease.lease_id, "skipping OAuth write-back because lease ownership was lost");
            return Ok(WriteBackOutcome::SkippedChangedOrUnchanged);
        }
        let outcome = sync_rotated_oauth_to_account_home(
            &lease.runtime_home,
            &lease.account_home,
            &lease.account_auth_sha256,
        )?;
        if outcome != WriteBackOutcome::DeferredReloginActive {
            self.remove_record(key);
        }
        Ok(outcome)
    }

    /// Acquires exclusive OAuth refresh ownership before seeding or spawning; recovers rotated tokens only from proven-exited owners.
    pub(crate) fn acquire(
        &self,
        backend: &dyn ServeBackend,
        slot: &str,
        instance_id: &str,
        account_home: &Path,
        runtime_home: &Path,
    ) -> Result<OAuthLease, PoolError> {
        let _guard = OAUTH_LEASE_LOCK.lock();
        let key = Self::lease_key(account_home);
        if let Some(existing) = self.read_record(&key)? {
            let Some(pid) = existing.pid.as_ref() else {
                tracing::warn!(code = "opencode_oauth_refresh_owner_unverified", owner_slot = %existing.slot, requester_slot = %slot, "refusing OAuth takeover; prior refresh owner startup has no verifiable PID");
                return Err(PoolError::LaunchRefused(
                    "opencode: prior OAuth refresh owner startup did not record a verifiable PID"
                        .into(),
                ));
            };
            match backend.liveness(pid) {
                Liveness::Alive => {
                    tracing::warn!(code = "opencode_oauth_refresh_owner_busy", owner_slot = %existing.slot, requester_slot = %slot, "refusing concurrent OAuth host; another host owns refresh for this account");
                    return Err(PoolError::LaunchRefused("opencode: OAuth account already has an active refresh owner; concurrent isolated agents cannot share a rotating refresh token".into()));
                }
                Liveness::Unknown => {
                    tracing::warn!(code = "opencode_oauth_refresh_owner_unverified", owner_slot = %existing.slot, requester_slot = %slot, "refusing OAuth takeover; cannot prove prior refresh owner exited");
                    return Err(PoolError::LaunchRefused(
                        "opencode: cannot prove whether prior OAuth refresh owner exited".into(),
                    ));
                }
                Liveness::Exited | Liveness::Reused => {
                    let prev = OAuthLease {
                        lease_id: existing.lease_id,
                        host_instance_id: existing.host_instance_id,
                        account_home: account_home.to_path_buf(),
                        runtime_home: existing.runtime_home,
                        slot: existing.slot,
                        account_auth_sha256: existing.account_auth_sha256,
                    };
                    if self.sync_and_release_locked(&key, &prev)?
                        == WriteBackOutcome::DeferredReloginActive
                    {
                        return Err(PoolError::LaunchRefused(
                            "opencode: relogin is currently in progress for this account".into(),
                        ));
                    }
                }
            }
        }
        let current_bytes =
            crate::home::read_account_auth_bytes(account_home)?.ok_or_else(|| {
                PoolError::LaunchRefused(
                    "opencode: OAuth credentials missing during lease acquisition".into(),
                )
            })?;
        let account_auth_sha256 = sha256_bytes(&current_bytes);
        let lease_id = uuid::Uuid::now_v7().to_string();
        self.write_record(
            &key,
            &OAuthOwnerRecord {
                lease_id: lease_id.clone(),
                slot: slot.to_owned(),
                runtime_home: runtime_home.to_path_buf(),
                pid: None,
                account_auth_sha256,
                host_instance_id: instance_id.to_owned(),
            },
        )?;
        Ok(OAuthLease {
            lease_id,
            host_instance_id: instance_id.to_owned(),
            account_home: account_home.to_path_buf(),
            runtime_home: runtime_home.to_path_buf(),
            slot: slot.to_owned(),
            account_auth_sha256,
        })
    }

    pub(crate) fn bind_pid(&self, lease: &OAuthLease, pid: &HostPid) -> Result<(), PoolError> {
        let _guard = OAUTH_LEASE_LOCK.lock();
        let key = Self::lease_key(&lease.account_home);
        if self
            .read_record(&key)?
            .as_ref()
            .map(|r| r.lease_id.as_str())
            != Some(lease.lease_id.as_str())
        {
            return Err(PoolError::LaunchRefused(
                "opencode: OAuth refresh lease ownership was lost before host PID binding".into(),
            ));
        }
        self.write_record(
            &key,
            &OAuthOwnerRecord {
                lease_id: lease.lease_id.clone(),
                slot: lease.slot.clone(),
                runtime_home: lease.runtime_home.clone(),
                pid: Some(pid.clone()),
                account_auth_sha256: lease.account_auth_sha256,
                host_instance_id: lease.host_instance_id.clone(),
            },
        )
    }

    pub(crate) fn abort_lease(&self, lease: &OAuthLease) {
        let _guard = OAUTH_LEASE_LOCK.lock();
        let key = Self::lease_key(&lease.account_home);
        if let Ok(Some(existing)) = self.read_record(&key)
            && existing.lease_id == lease.lease_id
        {
            self.remove_record(&key);
        }
    }

    pub(crate) fn release_after_stop(
        &self,
        lease: &OAuthLease,
    ) -> Result<WriteBackOutcome, PoolError> {
        let _guard = OAUTH_LEASE_LOCK.lock();
        let key = Self::lease_key(&lease.account_home);
        self.sync_and_release_locked(&key, lease)
    }

    pub(crate) fn lease_record_for_runtime(
        &self,
        account_home: &Path,
        runtime_home: &Path,
        expected_instance_id: &str,
        pid: Option<&HostPid>,
    ) -> Result<Option<(OAuthLease, Option<HostPid>)>, PoolError> {
        let _guard = OAUTH_LEASE_LOCK.lock();
        let key = Self::lease_key(account_home);
        let Some(existing) = self.read_record(&key).inspect_err(|err| {
            tracing::warn!(code = "opencode_oauth_lease_read_failed", account_home = %account_home.display(), reason = %err, "failed to read OAuth lease during reattach");
        })? else {
            return Ok(None);
        };
        if existing.runtime_home != runtime_home {
            return Ok(None);
        }
        if existing.host_instance_id != expected_instance_id {
            return Ok(None);
        }
        if let Some(expected_pid) = pid
            && existing.pid.as_ref() != Some(expected_pid)
        {
            let recorded_pid = existing.pid.as_ref().map(|pid| pid.pid);
            tracing::warn!(code = "opencode_oauth_lease_pid_unproven", owner_slot = %existing.slot, instance_id = %expected_instance_id, ?recorded_pid, host_pid = expected_pid.pid, "refusing a host whose OAuth lease does not name its process");
            return Err(PoolError::Unverified(format!(
                "opencode: OAuth lease of host instance {expected_instance_id} does not prove pid {}",
                expected_pid.pid
            )));
        }
        let lease = OAuthLease {
            lease_id: existing.lease_id,
            host_instance_id: expected_instance_id.to_owned(),
            account_home: account_home.to_path_buf(),
            runtime_home: runtime_home.to_path_buf(),
            slot: existing.slot,
            account_auth_sha256: existing.account_auth_sha256,
        };
        Ok(Some((lease, existing.pid)))
    }

    pub(crate) fn lease_for_reattached(
        &self,
        account_home: &Path,
        runtime_home: &Path,
        expected_instance_id: &str,
        pid: &HostPid,
    ) -> Result<Option<OAuthLease>, PoolError> {
        Ok(self
            .lease_record_for_runtime(account_home, runtime_home, expected_instance_id, Some(pid))?
            .map(|(lease, _)| lease))
    }
}

/// True iff `bytes` is a JSON object containing at least one `"type": "oauth"` provider entry.
pub(crate) fn auth_has_oauth(bytes: &[u8]) -> bool {
    let Ok(map) = serde_json::from_slice::<Map<String, Value>>(bytes) else {
        return false;
    };
    map.values().any(|entry| {
        entry
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(Value::as_str)
            == Some("oauth")
    })
}

struct OAuthFields<'a> {
    expires: f64,
    account_id: Option<&'a str>,
    enterprise_url: Option<&'a str>,
}

fn parse_valid_oauth<'a>(value: &'a Value) -> Option<OAuthFields<'a>> {
    let obj = value.as_object()?;
    if obj.get("type").and_then(Value::as_str)? != "oauth" {
        return None;
    }
    let access = obj.get("access").and_then(Value::as_str)?;
    let refresh = obj.get("refresh").and_then(Value::as_str)?;
    let expires = obj
        .get("expires")
        .and_then(Value::as_f64)
        .filter(|e| e.is_finite())?;
    if access.trim().is_empty() || refresh.trim().is_empty() {
        return None;
    }
    let opt_str = |key: &str| -> Option<Option<&'a str>> {
        match obj.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.as_str())),
            Some(_) => None,
        }
    };
    Some(OAuthFields {
        expires,
        account_id: opt_str("accountId")?,
        enterprise_url: opt_str("enterpriseUrl")?,
    })
}

fn identity_matches(existing: &OAuthFields<'_>, candidate: &OAuthFields<'_>) -> bool {
    existing.account_id == candidate.account_id
        && existing.enterprise_url == candidate.enterprise_url
}

fn pick_best_candidate<'a>(
    existing: &OAuthFields<'_>,
    db_cand: Option<&'a Value>,
    json_cand: Option<&'a Value>,
) -> Option<&'a Value> {
    let qualify = |val: &'a Value| {
        let f = parse_valid_oauth(val)?;
        (f.expires > existing.expires && identity_matches(existing, &f)).then_some((val, f.expires))
    };
    match (db_cand.and_then(qualify), json_cand.and_then(qualify)) {
        (Some((db_val, db_exp)), Some((json_val, json_exp))) => {
            Some(if db_exp >= json_exp { db_val } else { json_val })
        }
        (Some((val, _)), None) | (None, Some((val, _))) => Some(val),
        (None, None) => None,
    }
}

/// Revision-pinned write-back of strictly fresher OAuth entries from `owner_runtime_home` to `account_home`.
fn sync_rotated_oauth_to_account_home(
    owner_runtime_home: &Path,
    account_home: &Path,
    expected_account_auth_sha256: &[u8; 32],
) -> Result<WriteBackOutcome, PoolError> {
    #[cfg(not(unix))]
    {
        let _ = (
            owner_runtime_home,
            account_home,
            expected_account_auth_sha256,
        );
        return Err(PoolError::LaunchRefused(
            "opencode: OAuth write-back requires Unix pinned directory enforcement".into(),
        ));
    }
    #[cfg(unix)]
    {
        use crate::home::{
            MAX_AUTH_FILE_BYTES, OPENCODE_DATA_COMPONENTS, open_account_opencode_dir,
            read_account_auth_at, read_db_credentials_at,
        };
        use akort_providers::private_dir::{
            open_pinned_private_dir, publish_staged_file_at, read_private_file_at,
            stage_private_file_at,
        };
        use rustix::fs::{AtFlags, Mode, fchmod, unlinkat};
        use std::os::fd::{AsFd, BorrowedFd};

        struct StagedGuard<'a> {
            dir_fd: BorrowedFd<'a>,
            temp: Option<String>,
        }
        impl Drop for StagedGuard<'_> {
            fn drop(&mut self) {
                if let Some(temp) = self.temp.take() {
                    let _ = unlinkat(self.dir_fd, &temp, AtFlags::empty());
                }
            }
        }

        let Some(acct_fd) = open_account_opencode_dir(account_home)? else {
            return Ok(WriteBackOutcome::SkippedChangedOrUnchanged);
        };
        let Some(current_bytes) = read_account_auth_at(acct_fd.as_fd())? else {
            tracing::warn!(
                code = "opencode_oauth_writeback_skipped_changed",
                "skipping OAuth write-back because account auth credentials disappeared"
            );
            return Ok(WriteBackOutcome::SkippedChangedOrUnchanged);
        };
        if sha256_bytes(&current_bytes) != *expected_account_auth_sha256 {
            tracing::warn!(
                code = "opencode_oauth_writeback_skipped_changed",
                "skipping OAuth write-back because account auth.json changed since lease acquisition"
            );
            return Ok(WriteBackOutcome::SkippedChangedOrUnchanged);
        }
        let Ok(mut acct_map) = serde_json::from_slice::<Map<String, Value>>(&current_bytes) else {
            return Ok(WriteBackOutcome::SkippedChangedOrUnchanged);
        };
        let rt_fd = match open_pinned_private_dir(
            owner_runtime_home,
            &OPENCODE_DATA_COMPONENTS,
            false,
        ) {
            Ok(Some(fd)) => fd,
            Ok(None) => return Ok(WriteBackOutcome::SkippedChangedOrUnchanged),
            Err(err) => {
                tracing::warn!(code = "opencode_oauth_sync_back_skipped", reason = %err, "skipping OAuth sync-back from unverified runtime home");
                return Ok(WriteBackOutcome::SkippedChangedOrUnchanged);
            }
        };
        let db_creds = read_db_credentials_at(rt_fd.as_fd())
            .inspect_err(|err| tracing::warn!(code = "opencode_oauth_sync_back_db_skipped", reason = %err, "skipping runtime opencode.db during OAuth sync-back"))
            .ok()
            .flatten();
        let json_creds = read_private_file_at(rt_fd.as_fd(), LOGIN_FILE, MAX_AUTH_FILE_BYTES)
            .inspect_err(|err| tracing::warn!(code = "opencode_oauth_sync_back_json_skipped", reason = %err, "skipping runtime auth.json during OAuth sync-back"))
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<Map<String, Value>>(&bytes).ok());
        let mut updated = false;
        for (pid, existing_val) in acct_map.iter_mut() {
            let Some(existing) = parse_valid_oauth(existing_val) else {
                continue;
            };
            if let Some(winner) = pick_best_candidate(
                &existing,
                db_creds.as_ref().and_then(|m| m.get(pid)),
                json_creds.as_ref().and_then(|m| m.get(pid)),
            ) {
                *existing_val = winner.clone();
                updated = true;
            }
        }
        if !updated {
            return Ok(WriteBackOutcome::SkippedChangedOrUnchanged);
        }
        let bytes = serde_json::to_vec(&Value::Object(acct_map))
            .map_err(|e| PoolError::Launch(format!("opencode: encoding synced auth: {e}")))?;
        let temp_name = stage_private_file_at(acct_fd.as_fd(), LOGIN_FILE, &bytes)?;
        let mut staged = StagedGuard {
            dir_fd: acct_fd.as_fd(),
            temp: Some(temp_name),
        };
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
            return Ok(WriteBackOutcome::SkippedChangedOrUnchanged);
        }
        fchmod(acct_fd.as_fd(), Mode::RWXU).map_err(|e| {
            PoolError::Launch(format!("opencode: chmod account opencode dir 0700: {e}"))
        })?;
        publish_staged_file_at(
            acct_fd.as_fd(),
            staged.temp.as_deref().unwrap_or(""),
            LOGIN_FILE,
        )?;
        staged.temp = None;
        drop(logins);
        Ok(WriteBackOutcome::Applied)
    }
}

#[cfg(unix)]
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
