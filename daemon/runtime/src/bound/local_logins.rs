// SPDX-License-Identifier: AGPL-3.0-only
//! The login scan of this host as the wire carries it; the scan engine applies every bound.

use std::io;
use std::path::Path;

use akort_accounts::upstream_identity::{IdentityStrength, UpstreamIdentity};
use akort_daemon_routing::routing::login_scan::{LoginIssue, LoginScan, ScannedLogin, scan_logins};
use akort_daemon_routing::routing::provider_port::AccountProviders;
use akort_proto::v1;

/// Blocking. Only files owned by the owner of `state_dir` are read.
pub(crate) fn scan_local_logins(
    port: &dyn AccountProviders,
    user_home: Option<&Path>,
    state_dir: &Path,
) -> io::Result<v1::LocalLoginScan> {
    let scan = scan_logins(port, user_home, owner_uid(state_dir)?);
    let refused = scan.issues.iter().filter(|issue| !issue.uncopyable).count();
    if refused > 0 {
        tracing::warn!(
            code = "local_login_scan_incomplete",
            refused,
            "some logins of this host were not read"
        );
    }
    Ok(to_wire(scan))
}

#[cfg(unix)]
fn owner_uid(state_dir: &Path) -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(state_dir)?.uid())
}

/// The scan refuses every read here, so no uid is compared.
#[cfg(not(unix))]
fn owner_uid(_: &Path) -> io::Result<u32> {
    Ok(0)
}

fn to_wire(scan: LoginScan) -> v1::LocalLoginScan {
    v1::LocalLoginScan {
        logins: scan.logins.into_iter().map(login).collect(),
        issues: scan.issues.into_iter().map(issue).collect(),
    }
}

fn login(login: ScannedLogin) -> v1::DetectedLogin {
    v1::DetectedLogin {
        provider_key: login.provider.to_owned(),
        source_path: login.source_path,
        keys: login.keys.into_iter().map(key).collect(),
    }
}

fn key(identity: UpstreamIdentity) -> v1::DetectedLoginKey {
    let strength = match identity.strength {
        IdentityStrength::Account => v1::LoginKeyStrength::Account,
        IdentityStrength::ApiKey => v1::LoginKeyStrength::ApiKey,
        IdentityStrength::Token => v1::LoginKeyStrength::Token,
    };
    v1::DetectedLoginKey {
        key: identity.key,
        strength: Some(strength as i32),
    }
}

fn issue(issue: LoginIssue) -> v1::LocalLoginIssue {
    v1::LocalLoginIssue {
        provider_key: issue.provider.to_owned(),
        source_path: issue.source_path,
        reason: issue.reason,
        uncopyable: issue.uncopyable,
    }
}

#[cfg(all(test, unix))]
mod tests;
