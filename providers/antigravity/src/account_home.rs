//! Starts managed hosts on their account's own home, and only after the account ledger verified it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_daemon_routing::routing::accounts::resolve_and_verify_launch_home;
use akort_providers::pool::{LaunchSpec, PoolError, SessionKey};
use akort_providers::provider::ProviderUnavailable;
use parking_lot::Mutex;

use crate::AcpConfig;
use crate::binary::{BinaryLookup, find_available, resolve_binary};
use crate::covers::{Covers, Desktop, text};
use crate::isolation::KeyringIsolation;
use crate::login::check_home;

const CLI: &str = "the Antigravity CLI";

/// How a host is started on an account home instead of the user's own login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedLaunch {
    pub lookup: BinaryLookup,
    /// The flag that takes the account home.
    pub home_flag: &'static str,
    /// The folder below the home that holds the login, passed as `--app-data-dir`.
    pub app_data: &'static str,
    pub keyring: KeyringIsolation,
    pub desktop: Desktop,
}

impl ManagedLaunch {
    /// What to cover for a launch on `home`; refused when that would hide something the launch needs.
    pub(crate) fn covers(
        &self,
        config: &AcpConfig,
        home: &Path,
        launch: &LaunchPlace,
    ) -> Result<Covers, String> {
        let covers = self.covers_here(config, launch)?;
        covers.check_visible("the account home", home)?;
        if let Some(worktree) = &launch.worktree {
            covers.check_visible("the worktree", worktree)?;
        }
        Ok(covers)
    }

    /// What `covers` finds before there is an account home.
    fn covers_here(&self, config: &AcpConfig, launch: &LaunchPlace) -> Result<Covers, String> {
        let covers = Covers::find(&self.desktop, &self.user_homes(config, launch))?;
        if let Some(state_dir) = &config.state_dir {
            covers.check_visible("Akort's state folder", state_dir)?;
        }
        Ok(covers)
    }

    /// Why no sign-in can start here, whatever its home; asked for every account listing, so it logs nothing.
    pub(crate) fn check_available(&self, config: &AcpConfig) -> Result<(), ProviderUnavailable> {
        self.keyring.bwrap().map_err(ProviderUnavailable)?;
        let binary = find_available(&self.lookup)?;
        self.covers_here(config, &LaunchPlace::default())
            .and_then(|covers| covers.check_visible(CLI, &binary))
            .map_err(ProviderUnavailable)
    }

    fn user_homes<'a>(&'a self, config: &'a AcpConfig, launch: &'a LaunchPlace) -> Vec<&'a Path> {
        let launch_home = launch.home.as_deref();
        launch_home
            .into_iter()
            .chain(config.env.get("HOME").map(Path::new))
            .chain(self.lookup.user_home.as_deref())
            .collect()
    }

    /// `binary` on the account's home, and out of reach of the keyring.
    pub(crate) fn agent_on(
        &self,
        binary: PathBuf,
        config: &AcpConfig,
        home: &Path,
        launch: &LaunchPlace,
    ) -> Result<LocalLoginCommand, String> {
        self.agent_under(binary, config, home, launch)
            .map(|(command, _)| command)
    }

    /// `agent_on`, with the covers it runs under.
    fn agent_under(
        &self,
        binary: PathBuf,
        config: &AcpConfig,
        home: &Path,
        launch: &LaunchPlace,
    ) -> Result<(LocalLoginCommand, Covers), String> {
        let covers = self.covers(config, home, launch)?;
        covers.check_visible(CLI, &binary)?;
        let shown = text(home)?;
        let own = [self.home_flag, &shown, "--app-data-dir", self.app_data];
        let args = config.args.iter().cloned();
        let command = LocalLoginCommand {
            binary,
            args: args.chain(own.map(str::to_owned)).collect(),
        };
        let wrapped = self.keyring.wrap(command, home, &covers)?;
        Ok((wrapped, covers))
    }
}

/// Where the launch itself runs, apart from the account.
#[derive(Debug, Clone, Default)]
pub(crate) struct LaunchPlace {
    /// Its `HOME`, whose live CLI folders the account home must not overlap.
    home: Option<PathBuf>,
    worktree: Option<PathBuf>,
}

pub(crate) struct ManagedHosts {
    launch: ManagedLaunch,
    /// Whose home a slot's next host starts on; the home itself is verified again for every start.
    admitted: Mutex<BTreeMap<String, Admitted>>,
}

#[derive(Clone)]
struct Admitted {
    account_key: String,
    place: LaunchPlace,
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
            place: LaunchPlace {
                home: spec.env.get("HOME").map(PathBuf::from),
                worktree: Some(spec.cwd.clone()).filter(|cwd| cwd.is_absolute()),
            },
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
        let user_homes = self.launch.user_homes(config, &admitted.place);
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
        self.launch
            .covers(config, &home, &admitted.place)
            .map_err(refused)?;
        Ok(home)
    }

    /// The wrapped agent to start for `slot`, bubblewrap's own options first, and the folders it will find empty.
    /// Called under the slot's lock right before the start, so an account disabled since `admit` is refused.
    pub(crate) fn command(
        &self,
        slot: &str,
        config: &AcpConfig,
    ) -> Result<(LocalLoginCommand, Vec<PathBuf>), PoolError> {
        let admitted = self.admitted.lock().get(slot).cloned().ok_or_else(|| {
            PoolError::LaunchRefused(format!("acp: no verified account home for host {slot}"))
        })?;
        let home = self.verify(slot, config, &admitted)?;
        let binary = resolve_binary(&self.launch.lookup)
            .map_err(|missing| PoolError::LaunchRefused(missing.0))?;
        self.launch
            .agent_under(binary, config, &home, &admitted.place)
            .map(|(command, covers)| (command, covers.into_folders()))
            .map_err(PoolError::LaunchRefused)
    }
}

#[cfg(all(test, unix))]
#[path = "account_home_tests.rs"]
mod tests;
