//! Single-owner durable OAuth refresh lease and atomic validated credential write-back for OpenCode.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use akort_providers::pool::PoolError;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::auth::LOGIN_FILE;
use crate::{HostPid, ServeBackend, create_private_dir, digest_hex, write_durably};

const OAUTH_OWNERS_SUBDIR: &str = "oauth-owners";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OAuthOwnerRecord {
    slot: String,
    runtime_home: PathBuf,
    pid: Option<HostPid>,
}

/// Active OAuth refresh ownership held by a live or starting host instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OAuthLease {
    pub(crate) account_home: PathBuf,
    pub(crate) runtime_home: PathBuf,
    pub(crate) slot: String,
}

/// Coordinates single-owner OAuth refresh leases per canonical account home across hosts and restarts.
pub(crate) struct OAuthLeaseTable {
    dir: PathBuf,
    /// Serializes lease transitions and tracks in-flight starts that do not yet have a pid.
    in_flight: Mutex<BTreeSet<String>>,
}

impl OAuthLeaseTable {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self { dir: state_dir.join(OAUTH_OWNERS_SUBDIR), in_flight: Mutex::new(BTreeSet::new()) }
    }

    fn lease_key(account_home: &Path) -> String {
        let canon = std::fs::canonicalize(account_home).unwrap_or_else(|_| account_home.to_path_buf());
        digest_hex(&[&canon.to_string_lossy()])[..16].to_owned()
    }

    fn file_name(key: &str) -> String {
        format!("{key}.json")
    }

    fn read_record(&self, key: &str) -> Result<Option<OAuthOwnerRecord>, PoolError> {
        match std::fs::read(self.dir.join(Self::file_name(key))) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| PoolError::Launch(format!("opencode: corrupt OAuth lease: {e}"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PoolError::Launch(format!("opencode: reading OAuth lease: {e}"))),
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

    /// Acquires exclusive OAuth refresh ownership before seeding or spawning; recovers rotated tokens from dead owners.
    pub(crate) fn acquire(
        &self,
        backend: &dyn ServeBackend,
        slot: &str,
        account_home: &Path,
        runtime_home: &Path,
    ) -> Result<OAuthLease, PoolError> {
        let mut in_flight = self.in_flight.lock();
        let key = Self::lease_key(account_home);
        if let Some(existing) = self.read_record(&key)? {
            let live = existing
                .pid
                .as_ref()
                .map_or_else(|| in_flight.contains(&key), |pid| backend.is_alive(pid));
            if live {
                tracing::warn!(
                    code = "opencode_oauth_refresh_owner_busy",
                    owner_slot = %existing.slot,
                    requester_slot = %slot,
                    "refusing concurrent OAuth host; another host owns refresh for this account"
                );
                return Err(PoolError::LaunchRefused(
                    "opencode: OAuth account already has an active refresh owner; concurrent isolated agents cannot share a rotating refresh token".into(),
                ));
            }
            sync_rotated_oauth_to_account_home(&existing.runtime_home, account_home)?;
            self.remove_record(&key);
        }
        self.write_record(&key, &OAuthOwnerRecord { slot: slot.to_owned(), runtime_home: runtime_home.to_path_buf(), pid: None })?;
        in_flight.insert(key);
        Ok(OAuthLease { account_home: account_home.to_path_buf(), runtime_home: runtime_home.to_path_buf(), slot: slot.to_owned() })
    }

    pub(crate) fn bind_pid(&self, lease: &OAuthLease, pid: &HostPid) -> Result<(), PoolError> {
        let mut in_flight = self.in_flight.lock();
        let key = Self::lease_key(&lease.account_home);
        self.write_record(&key, &OAuthOwnerRecord { slot: lease.slot.clone(), runtime_home: lease.runtime_home.clone(), pid: Some(pid.clone()) })?;
        in_flight.remove(&key);
        Ok(())
    }

    pub(crate) fn abort_pending(&self, lease: &OAuthLease) {
        let mut in_flight = self.in_flight.lock();
        let key = Self::lease_key(&lease.account_home);
        in_flight.remove(&key);
        if let Ok(Some(existing)) = self.read_record(&key)
            && existing.slot == lease.slot
            && existing.runtime_home == lease.runtime_home
        {
            self.remove_record(&key);
        }
    }

    pub(crate) fn release_after_stop(&self, lease: &OAuthLease) -> Result<(), PoolError> {
        let mut in_flight = self.in_flight.lock();
        let key = Self::lease_key(&lease.account_home);
        in_flight.remove(&key);
        sync_rotated_oauth_to_account_home(&lease.runtime_home, &lease.account_home)?;
        if let Ok(Some(existing)) = self.read_record(&key)
            && existing.slot == lease.slot
            && existing.runtime_home == lease.runtime_home
        {
            self.remove_record(&key);
        }
        Ok(())
    }

    pub(crate) fn lease_for_reattached(
        &self,
        account_home: &Path,
        runtime_home: &Path,
        fallback_slot: &str,
    ) -> Option<OAuthLease> {
        let _guard = self.in_flight.lock();
        let key = Self::lease_key(account_home);
        if let Ok(Some(existing)) = self.read_record(&key)
            && existing.runtime_home == runtime_home
        {
            return Some(OAuthLease { account_home: account_home.to_path_buf(), runtime_home: runtime_home.to_path_buf(), slot: existing.slot });
        }
        crate::home::read_account_auth_bytes(account_home)
            .ok()
            .flatten()
            .is_some_and(|b| auth_has_oauth(&b))
            .then(|| OAuthLease { account_home: account_home.to_path_buf(), runtime_home: runtime_home.to_path_buf(), slot: fallback_slot.to_owned() })
    }
}

/// True iff `bytes` is a JSON object containing at least one `"type": "oauth"` provider entry.
pub(crate) fn auth_has_oauth(bytes: &[u8]) -> bool {
    let Ok(map) = serde_json::from_slice::<Map<String, Value>>(bytes) else {
        return false;
    };
    map.values().any(|entry| {
        entry.as_object().and_then(|o| o.get("type")).and_then(Value::as_str) == Some("oauth")
    })
}

struct OAuthFields<'a> {
    refresh: &'a str,
    expires: f64,
}

fn parse_valid_oauth(value: &Value) -> Option<OAuthFields<'_>> {
    let obj = value.as_object()?;
    if obj.get("type").and_then(Value::as_str)? != "oauth" {
        return None;
    }
    let access = obj.get("access").and_then(Value::as_str)?;
    let refresh = obj.get("refresh").and_then(Value::as_str)?;
    let expires = obj.get("expires").and_then(Value::as_f64).filter(|e| e.is_finite())?;
    if access.trim().is_empty() || refresh.trim().is_empty() {
        return None;
    }
    for opt in ["accountId", "enterpriseUrl"] {
        if let Some(val) = obj.get(opt)
            && !val.is_null()
            && !val.is_string()
        {
            return None;
        }
    }
    Some(OAuthFields { refresh, expires })
}

fn pick_best_candidate<'a>(
    existing: &OAuthFields<'_>,
    db_cand: Option<&'a Value>,
    json_cand: Option<&'a Value>,
) -> Option<&'a Value> {
    let qualify = |val: &'a Value| {
        let f = parse_valid_oauth(val)?;
        (f.expires > existing.expires || f.refresh != existing.refresh).then_some((val, f.expires))
    };
    match (db_cand.and_then(qualify), json_cand.and_then(qualify)) {
        (Some((db_val, db_exp)), Some((json_val, json_exp))) => {
            Some(if db_exp >= json_exp { db_val } else { json_val })
        }
        (Some((val, _)), None) | (None, Some((val, _))) => Some(val),
        (None, None) => None,
    }
}

/// Syncs fresher or rotated OAuth entries from `owner_runtime_home` back to `account_home/.xdg/data/opencode/auth.json` atomically.
pub(crate) fn sync_rotated_oauth_to_account_home(
    owner_runtime_home: &Path,
    account_home: &Path,
) -> Result<bool, PoolError> {
    #[cfg(not(unix))]
    {
        let _ = (owner_runtime_home, account_home);
        return Err(PoolError::LaunchRefused("opencode: OAuth write-back requires Unix pinned directory enforcement".into()));
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        use crate::home::{
            MAX_AUTH_FILE_BYTES, OPENCODE_DATA_COMPONENTS, open_pinned_private_dir,
            read_db_credentials_at, read_private_file_at, write_private_file_at,
        };

        let Some(acct_fd) = open_pinned_private_dir(account_home, &OPENCODE_DATA_COMPONENTS, false)?
        else {
            return Ok(false);
        };
        let mut acct_map = match read_private_file_at(acct_fd.as_fd(), LOGIN_FILE, MAX_AUTH_FILE_BYTES)? {
            Some(bytes) => match serde_json::from_slice::<Map<String, Value>>(&bytes) {
                Ok(map) => map,
                Err(_) => return Ok(false),
            },
            None => match read_db_credentials_at(acct_fd.as_fd())? {
                Some(map) => map,
                None => return Ok(false),
            },
        };
        let rt_fd = match open_pinned_private_dir(owner_runtime_home, &OPENCODE_DATA_COMPONENTS, false) {
            Ok(Some(fd)) => fd,
            Ok(None) => return Ok(false),
            Err(err) => {
                tracing::warn!(code = "opencode_oauth_sync_back_skipped", reason = %err, "skipping OAuth sync-back from unverified runtime home");
                return Ok(false);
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
            return Ok(false);
        }
        let bytes = serde_json::to_vec(&Value::Object(acct_map))
            .map_err(|e| PoolError::Launch(format!("opencode: encoding synced auth: {e}")))?;
        write_private_file_at(acct_fd.as_fd(), LOGIN_FILE, &bytes)?;
        Ok(true)
    }
}
