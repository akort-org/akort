//! Whether a launch may use its account, and the settings file that points Claude at the account's proxy.

use std::path::{Path, PathBuf};

use akort_daemon_kernel::session::SessionKey;
use akort_daemon_routing::routing::accounts::launch_source_kind;
use akort_proto::v1::AccountSourceKind;
use akort_providers::pool::{PoolError, UpstreamGrant};

fn refused(reason: impl std::fmt::Display) -> PoolError {
    PoolError::LaunchRefused(format!("claude: {reason}"))
}

/// Refuses a launch its account's row does not allow now: only an enabled, verified Local row runs without `grant`, and a grant must be of the row's current generation.
pub(crate) fn check_account(
    state_dir: &Path,
    key: &SessionKey,
    grant: Option<&UpstreamGrant>,
) -> Result<(), PoolError> {
    let account = &key.account_key;
    if let Some(grant) = grant.filter(|grant| grant.account_key != *account) {
        return Err(refused(format!(
            "the proxy access of account {} cannot serve account {account}",
            grant.account_key
        )));
    }
    let Some(row) = launch_source_kind(state_dir, account).map_err(refused)? else {
        if grant.is_some() {
            return Err(refused(format!(
                "there is no account database to check the proxy access of account {account} against"
            )));
        }
        tracing::warn!(
            code = "claude_launch_without_account_database",
            agent_id = %key.agent_id,
            account_id = %account,
            "no account database: claude runs on the login of its own home"
        );
        return Ok(());
    };
    if !row.enabled {
        return Err(refused(format!("account {account} is disabled")));
    }
    if !row.verified {
        return Err(refused(format!(
            "account {account} is being moved or has no recorded home, so it cannot be used now"
        )));
    }
    match (row.kind, grant) {
        (AccountSourceKind::Local, None) => Ok(()),
        (AccountSourceKind::Local, Some(_)) => Err(refused(format!(
            "account {account} has its own login, but this launch carries a proxy access"
        ))),
        (AccountSourceKind::Cliproxy, None) => Err(refused(format!(
            "account {account} runs through CLIProxy, and this launch has no client key for it"
        ))),
        (AccountSourceKind::Cliproxy, Some(grant)) if grant.generation == row.generation => Ok(()),
        (AccountSourceKind::Cliproxy, Some(_)) => Err(refused(format!(
            "account {account} changed while this launch was prepared; send the message again"
        ))),
        (kind, _) => Err(refused(format!(
            "claude cannot run on account {account} of kind {}",
            kind.as_str_name()
        ))),
    }
}

/// Writes the grant into `file` and returns its real path for `--settings`. It holds the proxy's client key, so the path may be shown but never the content. The sandbox mounts it read-only; an agent without a sandbox can still write it, as all that its owner can.
#[cfg(unix)]
pub(crate) fn write_settings(file: &Path, grant: &UpstreamGrant) -> Result<PathBuf, PoolError> {
    let settings = serde_json::json!({
        "env": {
            "ANTHROPIC_BASE_URL": base_url(&grant.base_url)?,
            "ANTHROPIC_AUTH_TOKEN": grant.client_key.as_str(),
        }
    });
    let settings = settings.to_string();
    akort_daemon_kernel::fsutil::atomic_write_secure_file(file, settings.as_bytes())
        .map_err(|error| refused(format!("{}: {error}", file.display())))?;
    file.canonicalize().map_err(refused)
}

#[cfg(not(unix))]
pub(crate) fn write_settings(_file: &Path, _grant: &UpstreamGrant) -> Result<PathBuf, PoolError> {
    Err(refused(
        "a CLIProxy client key can only be stored privately on Unix",
    ))
}

/// Claude appends `/v1/messages` itself, so the base must not end in `/v1`.
#[cfg(unix)]
fn base_url(base: &str) -> Result<String, PoolError> {
    let uri = akort_accounts::endpoint_uri::local_v1_uri(base, "messages")
        .map_err(|reason| refused(format!("the proxy address cannot be used: {reason}")))?
        .to_string();
    uri.strip_suffix("/v1/messages")
        .map(str::to_owned)
        .ok_or_else(|| refused("the proxy address cannot be used"))
}

#[cfg(all(test, unix))]
#[path = "upstream_tests.rs"]
mod tests;
