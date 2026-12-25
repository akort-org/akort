//! Starts managed hosts on their account's own home, and only after the account ledger verified it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_daemon_routing::routing::accounts::resolve_and_verify_launch_home;
use akort_providers::pool::{LaunchSpec, PoolError, SessionKey};
use parking_lot::Mutex;

use crate::AcpConfig;
use crate::binary::{BinaryLookup, resolve_binary};
use crate::isolation::KeyringIsolation;
use crate::login::check_home;

/// How a host is started on an account home instead of the user's own login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedLaunch {
    pub lookup: BinaryLookup,
    /// The flag that takes the account home.
    pub home_flag: &'static str,
    /// The folder below the home that holds the login, passed as `--app-data-dir`.
    pub app_data: &'static str,
    pub keyring: KeyringIsolation,
    /// The folder with this user's session bus.
    pub run_user: PathBuf,
}

impl ManagedLaunch {
    /// `binary` on the account's home, and out of reach of the keyring.
    pub(crate) fn agent_on(
        &self,
        binary: PathBuf,
        agent_args: &[String],
        home: &Path,
    ) -> Result<LocalLoginCommand, String> {
        let shown = home
            .to_str()
            .ok_or_else(|| format!("account home {} is not a UTF-8 path", home.display()))?;
        let own = [self.home_flag, shown, "--app-data-dir", self.app_data];
        let args = agent_args.iter().cloned();
        let command = LocalLoginCommand {
            binary,
            args: args.chain(own.map(str::to_owned)).collect(),
        };
        self.keyring.wrap(command, home, &self.run_user)
    }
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
        self.launch
            .keyring
            .bwrap()
            .map_err(PoolError::LaunchRefused)?;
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
        let account = &key.account_key;
        let home = resolve_and_verify_launch_home(state_dir, provider, account, None, &user_homes)
            .map_err(refused)?
            .ok_or_else(|| {
                refused(format!(
                    "account {account} has no home of its own; add this account in Settings, Accounts"
                ))
            })?;
        check_home(&home).map_err(|problem| {
            refused(format!(
                "account {account} is not signed in: {problem}; add this account again in Settings, Accounts"
            ))
        })?;
        Ok(home)
    }

    /// The wrapped agent to start for `slot`; bubblewrap's own options come first.
    pub(crate) fn command(
        &self,
        slot: &str,
        agent_args: &[String],
    ) -> Result<LocalLoginCommand, PoolError> {
        let home = self.homes.lock().get(slot).cloned().ok_or_else(|| {
            PoolError::LaunchRefused(format!("acp: no verified account home for host {slot}"))
        })?;
        let binary = resolve_binary(&self.launch.lookup)
            .map_err(|missing| PoolError::LaunchRefused(missing.0))?;
        self.launch
            .agent_on(binary, agent_args, &home)
            .map_err(PoolError::LaunchRefused)
    }
}

#[cfg(all(test, unix))]
#[path = "account_home_tests.rs"]
mod tests;
