//! What a host was started with, kept in its record: an agent's folders, or the account it serves and what it cannot see.

use std::path::{Path, PathBuf};

use akort_daemon_containment::containment::agent_socket_dir;
#[cfg(unix)]
use akort_providers::launch_record::LaunchRecord;
use akort_providers::pool::{AccountStamp, LaunchSpec, PoolError};
use serde::{Deserialize, Serialize};

use crate::covers::hiding;

const ATTACHMENTS_DIR: &str = "attachments";

/// Who a slot's next host is started for.
#[derive(Debug, Clone)]
pub(crate) enum NextStart {
    /// One agent, in its own slot.
    Agent {
        agent_id: String,
        spec: Box<LaunchSpec>,
    },
    /// Every agent of an account; none of them hands its folders or environment to the host.
    Account(Option<AccountStamp>),
}

/// Read before the process starts, so a change during the start shows as a difference later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HostStart {
    #[cfg(unix)]
    Agent(LaunchRecord),
    Account {
        #[serde(deserialize_with = "Option::deserialize")]
        account_generation: Option<u64>,
        #[serde(deserialize_with = "Option::deserialize")]
        credential_epoch: Option<u64>,
        /// The folders its sandbox empties; agents that join later are judged against them.
        hidden: Vec<PathBuf>,
    },
}

impl HostStart {
    /// `hidden` is what the sandbox of this start empties; without a sandbox there is nothing.
    pub(crate) fn capture(
        next: Option<&NextStart>,
        state_dir: &Path,
        hidden: Vec<PathBuf>,
    ) -> Result<Self, PoolError> {
        let account = match next {
            Some(NextStart::Agent { agent_id, spec }) => {
                let readable = check_attachments(state_dir, agent_id, &hidden);
                if let Err(reason) = &readable {
                    tracing::warn!(
                        code = "antigravity_attachments_hidden",
                        %agent_id,
                        reason,
                        "this agent will not be able to open attachments"
                    );
                }
                return started_on(spec, readable.is_ok());
            }
            Some(NextStart::Account(account)) => *account,
            None => None,
        };
        Ok(Self::Account {
            account_generation: account.map(|stamp| stamp.generation),
            credential_epoch: account.map(|stamp| stamp.credential_epoch),
            hidden,
        })
    }

    /// Whether other agents of the account may join this host.
    pub(crate) fn is_shared(&self) -> bool {
        matches!(self, Self::Account { .. })
    }

    /// Why the host cannot serve `spec` with the folders as they are now; a host shared by an account runs on no agent's folders.
    pub(crate) fn stale_for(&self, spec: &LaunchSpec) -> Result<Option<String>, PoolError> {
        #[cfg(not(unix))]
        let _ = spec;
        match self {
            #[cfg(unix)]
            Self::Agent(started) => {
                let now = LaunchRecord::capture(spec, started.attachments_readable)?;
                Ok(started.stale_mounts(&now))
            }
            Self::Account { .. } => Ok(None),
        }
    }

    /// Whether this host was started before the login `spec` was built for; a launch without numbers compares nothing.
    pub(crate) fn older_login(&self, spec: &LaunchSpec) -> bool {
        spec.account.is_some_and(|now| {
            self.account().is_none_or(|started| {
                started.generation < now.generation
                    || started.credential_epoch < now.credential_epoch
            })
        })
    }

    /// The error is the reason, shown to the owner.
    pub(crate) fn attachments_readable(
        &self,
        state_dir: &Path,
        agent_id: &str,
    ) -> Result<(), String> {
        match self {
            #[cfg(unix)]
            Self::Agent(started) => match started.attachments_readable {
                true => Ok(()),
                false => Err(
                    "Antigravity's sandbox hid this agent's attachments folder when it was started; restart this agent to open attachments"
                        .into(),
                ),
            },
            Self::Account { hidden, .. } => check_attachments(state_dir, agent_id, hidden),
        }
    }

    /// The account numbers read before the process started; `None` unless both are recorded.
    pub(crate) fn account(&self) -> Option<AccountStamp> {
        match self {
            #[cfg(unix)]
            Self::Agent(started) => started.account(),
            Self::Account {
                account_generation,
                credential_epoch,
                ..
            } => Some(AccountStamp {
                generation: (*account_generation)?,
                credential_epoch: (*credential_epoch)?,
            }),
        }
    }
}

#[cfg(unix)]
fn started_on(spec: &LaunchSpec, attachments_readable: bool) -> Result<HostStart, PoolError> {
    LaunchRecord::capture(spec, attachments_readable).map(HostStart::Agent)
}

#[cfg(not(unix))]
fn started_on(_spec: &LaunchSpec, _attachments_readable: bool) -> Result<HostStart, PoolError> {
    Err(PoolError::Unsupported("acp: a host needs Unix folders"))
}

fn check_attachments(state_dir: &Path, agent_id: &str, hidden: &[PathBuf]) -> Result<(), String> {
    let folder = agent_socket_dir(state_dir, agent_id)
        .map_err(|error| error.to_string())?
        .join(ATTACHMENTS_DIR);
    match hiding(hidden, &folder)? {
        None => Ok(()),
        Some(cover) => Err(format!(
            "Antigravity cannot open attachments: its sandbox hides {}, and this agent's attachments are in {}",
            cover.display(),
            folder.display()
        )),
    }
}

#[cfg(all(test, unix))]
#[path = "host_start_tests.rs"]
mod tests;
