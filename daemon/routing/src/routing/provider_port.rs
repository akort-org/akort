// SPDX-License-Identifier: AGPL-3.0-only
//! What the account engine asks of the providers, in plain data only.

use std::path::Path;
use std::sync::{Arc, LazyLock};

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile,
};
use akort_daemon_kernel::provider_catalog::ProviderCatalog;

/// The provider's account that needs no sign-in, as its provider names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeylessEntry {
    pub account_id: &'static str,
    pub label: &'static str,
}

pub trait AccountProviders: Send + Sync + 'static {
    fn catalog(&self) -> &Arc<ProviderCatalog>;
    /// `None`: the provider has no import hook.
    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout>;
    fn login_candidates(&self, provider: &str) -> &'static [CandidateFolder];
    fn check_login(&self, provider: &str, files: &LoginFiles) -> Result<(), &'static str>;
    /// The login in `folder` and its sign-in mark, when the files alone do not decide it; `Ok(None)` when they do.
    #[cfg(unix)]
    fn derived_login(
        &self,
        _provider: &str,
        _folder: std::os::fd::BorrowedFd<'_>,
    ) -> Result<Option<(LoginFiles, [u8; 32])>, &'static str> {
        Ok(None)
    }
    fn side_files(&self, provider: &str) -> &'static [SideFile];
    fn identify(
        &self,
        provider: &str,
        files: &LoginFiles,
        side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict>;
    /// `None`: no browser login hook.
    fn login_style(&self, provider: &str) -> Option<LoginStyle>;
    /// `None`: no browser login hook. `Some(Err)`: it has one, but this machine cannot run it.
    fn login_command(
        &self,
        provider: &str,
        home: &Path,
    ) -> Option<Result<LocalLoginCommand, String>>;
    /// Why this machine cannot use the provider's accounts or run its browser login, at most 1024 bytes.
    fn login_blocker(&self, provider: &str) -> Option<String>;
    /// `None`: every account of this provider needs a login.
    fn keyless(&self, provider: &str) -> Option<KeylessEntry>;
}

/// Stands in until a registry is wired: every call refuses and logs, and it never guesses a provider.
pub struct NoAccountProviders;

const MISSING: &str = "this daemon was started without its provider registry";

static NO_PROVIDERS: LazyLock<Arc<ProviderCatalog>> = LazyLock::new(Arc::default);

fn missing(call: &'static str, provider: Option<&str>) {
    tracing::warn!(
        code = "provider_registry_missing",
        call,
        provider,
        "{MISSING}"
    );
}

impl AccountProviders for NoAccountProviders {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        missing("catalog", None);
        &NO_PROVIDERS
    }

    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout> {
        missing("login_layout", Some(provider));
        None
    }

    fn login_candidates(&self, provider: &str) -> &'static [CandidateFolder] {
        missing("login_candidates", Some(provider));
        &[]
    }

    fn check_login(&self, provider: &str, _files: &LoginFiles) -> Result<(), &'static str> {
        missing("check_login", Some(provider));
        Err(MISSING)
    }

    fn side_files(&self, provider: &str) -> &'static [SideFile] {
        missing("side_files", Some(provider));
        &[]
    }

    fn identify(
        &self,
        provider: &str,
        _files: &LoginFiles,
        _side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        missing("identify", Some(provider));
        Err(LoginConflict(MISSING))
    }

    fn login_style(&self, provider: &str) -> Option<LoginStyle> {
        missing("login_style", Some(provider));
        None
    }

    fn login_command(
        &self,
        provider: &str,
        _home: &Path,
    ) -> Option<Result<LocalLoginCommand, String>> {
        missing("login_command", Some(provider));
        Some(Err(MISSING.to_owned()))
    }

    fn login_blocker(&self, provider: &str) -> Option<String> {
        missing("login_blocker", Some(provider));
        Some(MISSING.to_owned())
    }

    fn keyless(&self, provider: &str) -> Option<KeylessEntry> {
        missing("keyless", Some(provider));
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_registry_refuses_every_provider() {
        let port: Arc<dyn AccountProviders> = Arc::new(NoAccountProviders);
        let files = LoginFiles::new(Vec::new());
        for provider in ["claude", "codex", "unknown"] {
            assert!(port.login_layout(provider).is_none());
            assert!(port.login_candidates(provider).is_empty());
            assert!(port.side_files(provider).is_empty());
            assert_eq!(port.check_login(provider, &files), Err(MISSING));
            assert_eq!(
                port.identify(provider, &files, None),
                Err(LoginConflict(MISSING))
            );
            assert_eq!(port.login_style(provider), None);
            assert_eq!(
                port.login_command(provider, Path::new("/nonexistent")),
                Some(Err(MISSING.to_owned()))
            );
            assert_eq!(port.login_blocker(provider).as_deref(), Some(MISSING));
            assert_eq!(port.keyless(provider), None);
        }
        assert!(port.catalog().entries().is_empty());
    }
}
