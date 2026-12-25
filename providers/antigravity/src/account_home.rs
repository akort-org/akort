//! Starts managed hosts on their account's own home, and only after the account ledger verified it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use akort_daemon_routing::routing::accounts::resolve_and_verify_launch_home;
use akort_providers::pool::{LaunchSpec, PoolError, SessionKey};
use parking_lot::Mutex;

use crate::AcpConfig;
use crate::binary::{BinaryLookup, resolve_binary};

const KEYRING_HELD: &str = "Akort cannot yet keep Antigravity away from this computer's keyring, so it could run on another account's login.";

/// Whether a launch is known to be unable to reach a login in the user's keyring, which no account home shuts out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyringIsolation {
    /// Every launch is refused before anything is started.
    Unproven,
    Proven,
}

/// How a host is started on an account home instead of the user's own login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedLaunch {
    pub lookup: BinaryLookup,
    /// The flag that takes the account home.
    pub home_flag: &'static str,
    /// The folder below the home that holds the login, passed as `--app-data-dir`.
    pub app_data: &'static str,
    pub keyring: KeyringIsolation,
}

/// Apart from the hosts of older builds, which run on the user's own login and must never be adopted.
pub(crate) fn isolated_root(hosts: &Path, adapter_key: &str) -> PathBuf {
    hosts.join(format!("{adapter_key}-isolated"))
}

pub(crate) struct ManagedHosts {
    launch: ManagedLaunch,
    /// The verified home a slot's next host starts on.
    homes: Mutex<BTreeMap<String, PathBuf>>,
}

impl ManagedHosts {
    pub(crate) fn new(launch: ManagedLaunch) -> Self {
        Self {
            launch,
            homes: Mutex::default(),
        }
    }

    pub(crate) fn launch(&self) -> &ManagedLaunch {
        &self.launch
    }

    /// Verifies the account's home for `slot`; a refusal also withdraws the home an earlier call left there.
    pub(crate) fn admit(
        &self,
        slot: &str,
        config: &AcpConfig,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<(), PoolError> {
        let verified = self.verified_home(config, key, spec);
        let mut homes = self.homes.lock();
        match verified {
            Ok(home) => {
                homes.insert(slot.to_owned(), home);
                Ok(())
            }
            Err(refused) => {
                homes.remove(slot);
                Err(refused)
            }
        }
    }

    fn verified_home(
        &self,
        config: &AcpConfig,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<PathBuf, PoolError> {
        if self.launch.keyring == KeyringIsolation::Unproven {
            return Err(PoolError::LaunchRefused(KEYRING_HELD.into()));
        }
        let provider = config.adapter_key;
        let refused = |reason: String| PoolError::LaunchRefused(format!("{provider}: {reason}"));
        let state_dir = config
            .state_dir
            .as_deref()
            .ok_or_else(|| refused("state_dir is not configured".into()))?;
        let user_homes: Vec<&Path> = [&spec.env, &config.env]
            .into_iter()
            .filter_map(|env| env.get("HOME").map(Path::new))
            .chain(self.launch.lookup.user_home.as_deref())
            .collect();
        resolve_and_verify_launch_home(state_dir, provider, &key.account_key, None, &user_homes)
            .map_err(refused)?
            .ok_or_else(|| {
                refused(format!(
                    "account {} has no home of its own; add this account in Settings, Accounts",
                    key.account_key
                ))
            })
    }

    /// The binary to start for `slot`, and the arguments that keep it on the slot's home.
    pub(crate) fn command(&self, slot: &str) -> Result<(PathBuf, Vec<OsString>), PoolError> {
        let home = self.homes.lock().get(slot).cloned().ok_or_else(|| {
            PoolError::LaunchRefused(format!("acp: no verified account home for host {slot}"))
        })?;
        let binary = resolve_binary(&self.launch.lookup)
            .map_err(|missing| PoolError::LaunchRefused(missing.0))?;
        let args = vec![
            self.launch.home_flag.into(),
            home.into_os_string(),
            "--app-data-dir".into(),
            self.launch.app_data.into(),
        ];
        Ok((binary, args))
    }
}

#[cfg(all(test, unix))]
#[path = "account_home_tests.rs"]
mod tests;
