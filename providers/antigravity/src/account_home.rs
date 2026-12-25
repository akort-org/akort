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

pub(crate) struct ManagedHosts {
    launch: ManagedLaunch,
    /// Whose home a slot's next host starts on; the home itself is verified again for every start.
    admitted: Mutex<BTreeMap<String, Admitted>>,
}

#[derive(Clone)]
struct Admitted {
    account_key: String,
    /// `HOME` of the launch, whose live CLI folders the account home must not overlap.
    launch_home: Option<PathBuf>,
}

impl ManagedHosts {
    pub(crate) fn new(launch: ManagedLaunch) -> Self {
        Self {
            launch,
            admitted: Mutex::default(),
        }
    }

    pub(crate) fn launch(&self) -> &ManagedLaunch {
        &self.launch
    }

    pub(crate) fn check_isolation(&self) -> Result<(), PoolError> {
        self.launch
            .keyring
            .bwrap()
            .map(drop)
            .map_err(PoolError::LaunchRefused)
    }

    /// Refuses at once what `command` would refuse, even while a host already runs in `slot`.
    pub(crate) fn admit(
        &self,
        slot: &str,
        config: &AcpConfig,
        key: &SessionKey,
        spec: &LaunchSpec,
    ) -> Result<(), PoolError> {
        let admitted = Admitted {
            account_key: key.account_key.clone(),
            launch_home: spec.env.get("HOME").map(PathBuf::from),
        };
        self.verify(slot, config, &admitted)?;
        self.admitted.lock().insert(slot.to_owned(), admitted);
        Ok(())
    }

    /// A refusal withdraws the slot, so that nothing starts there before the next successful `admit`.
    fn verify(
        &self,
        slot: &str,
        config: &AcpConfig,
        admitted: &Admitted,
    ) -> Result<PathBuf, PoolError> {
        self.verified_home(config, admitted).inspect_err(|_| {
            self.admitted.lock().remove(slot);
        })
    }

    fn verified_home(&self, config: &AcpConfig, admitted: &Admitted) -> Result<PathBuf, PoolError> {
        self.check_isolation()?;
        let provider = config.adapter_key;
        let refused = |reason: String| PoolError::LaunchRefused(format!("{provider}: {reason}"));
        let state_dir = config
            .state_dir
            .as_deref()
            .ok_or_else(|| refused("state_dir is not configured".into()))?;
        let user_homes: Vec<&Path> = admitted
            .launch_home
            .as_deref()
            .into_iter()
            .chain(config.env.get("HOME").map(Path::new))
            .chain(self.launch.lookup.user_home.as_deref())
            .collect();
        let account = &admitted.account_key;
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

    /// The wrapped agent to start for `slot`, bubblewrap's own options first.
    /// Called under the slot's lock right before the start, so an account disabled since `admit` is refused.
    pub(crate) fn command(
        &self,
        slot: &str,
        config: &AcpConfig,
    ) -> Result<LocalLoginCommand, PoolError> {
        let admitted = self.admitted.lock().get(slot).cloned().ok_or_else(|| {
            PoolError::LaunchRefused(format!("acp: no verified account home for host {slot}"))
        })?;
        let home = self.verify(slot, config, &admitted)?;
        let binary = resolve_binary(&self.launch.lookup)
            .map_err(|missing| PoolError::LaunchRefused(missing.0))?;
        self.launch
            .agent_on(binary, &config.args, &home)
            .map_err(PoolError::LaunchRefused)
    }
}

#[cfg(all(test, unix))]
#[path = "account_home_tests.rs"]
mod tests;
