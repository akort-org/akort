//! The only list of the installed providers, and the account engine's view of them.

use std::path::Path;
use std::sync::Arc;

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFiles, LoginLayout, LoginStyle,
    SideFile,
};
use akort_daemon_kernel::provider_catalog::ProviderCatalog;
use akort_daemon_routing::routing::live_homes::LIVE_CLI_DIRS;
use akort_daemon_routing::routing::provider_port::{AccountProviders, KeylessEntry};
use akort_proto::ACCOUNT_PROVIDERS;
use akort_provider_antigravity::provider::AntigravityProvider;
use akort_provider_claude::provider::ClaudeProvider;
use akort_provider_codex::provider::CodexProvider;
use akort_provider_local_v1::provider::LocalV1Provider;
use akort_provider_opencode::provider::OpenCodeProvider;
use akort_providers::provider::{
    AuthImport, BrowserLogin, Provider, ProviderSettings, ProviderUnavailable,
};
use akort_providers::registry::{ProviderBuildError, ProviderFactory, ProviderRegistry};

pub const PRODUCTION: [ProviderFactory; 5] =
    factories(|settings| Ok(Arc::new(AntigravityProvider::detected(settings))));

/// In display order.
const fn factories(antigravity: ProviderFactory) -> [ProviderFactory; 5] {
    [
        |settings| Ok(Arc::new(ClaudeProvider::new(settings))),
        |settings| Ok(Arc::new(CodexProvider::new(settings))),
        antigravity,
        |settings| Ok(Arc::new(OpenCodeProvider::new(settings))),
        |settings| Ok(Arc::new(LocalV1Provider::new(settings))),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProviderWiringError {
    #[error(transparent)]
    Build(#[from] ProviderBuildError),
    #[error(
        "provider {provider:?} imports logins from ~/{folder}, which no live CLI folder covers"
    )]
    UnguardedCandidate {
        provider: &'static str,
        folder: String,
    },
    #[error("provider {provider:?} stores accounts under {account_key:?}, which the store refuses")]
    UnknownAccountKey {
        provider: &'static str,
        account_key: &'static str,
    },
}

pub fn production(
    settings: &ProviderSettings,
) -> Result<Arc<ProviderRegistry>, ProviderWiringError> {
    let mut settings = settings.clone();
    settings.search_path = akort_providers::cli_path::effective_cli_path(
        settings.search_path.as_deref(),
        settings.user_home.as_deref(),
    );
    assemble(&settings, &PRODUCTION)
}

/// `production` with an Antigravity whose isolation is given, not detected on this machine.
pub fn production_with_antigravity(
    settings: &ProviderSettings,
    antigravity: ProviderFactory,
) -> Result<Arc<ProviderRegistry>, ProviderWiringError> {
    assemble(settings, &factories(antigravity))
}

fn assemble(
    settings: &ProviderSettings,
    factories: &[ProviderFactory],
) -> Result<Arc<ProviderRegistry>, ProviderWiringError> {
    let registry = ProviderRegistry::build(settings, factories)?;
    check_account_rules(&registry)?;
    Ok(Arc::new(registry))
}

/// What the account engine relies on and the provider core cannot see: its key list and its live-home guard.
fn check_account_rules(registry: &ProviderRegistry) -> Result<(), ProviderWiringError> {
    for entry in registry.catalog().entries() {
        let (provider, account_key) = (entry.meta.harness_key, entry.meta.account_key);
        if !ACCOUNT_PROVIDERS.contains(&account_key) {
            return Err(ProviderWiringError::UnknownAccountKey {
                provider,
                account_key,
            });
        }
        let import = registry
            .by_harness(provider)
            .and_then(|provider| provider.auth_import());
        for candidate in import.map_or(&[][..], |import| import.candidates()) {
            let known_part = match candidate {
                CandidateFolder::Fixed(path) => *path,
                CandidateFolder::EachChild { parent, .. } => *parent,
            };
            if !LIVE_CLI_DIRS.iter().any(|dir| known_part.starts_with(dir)) {
                return Err(ProviderWiringError::UnguardedCandidate {
                    provider,
                    folder: known_part.join("/"),
                });
            }
        }
    }
    Ok(())
}

const MAX_BLOCKER_BYTES: usize = 1024;

/// Answers the account engine from the registry; a provider without the asked hook is refused, never guessed.
pub struct AccountPort(pub Arc<ProviderRegistry>);

impl AccountPort {
    fn provider(&self, account_key: &str) -> Option<&dyn Provider> {
        self.0.by_account(account_key).map(AsRef::as_ref)
    }

    fn import(&self, account_key: &str) -> Option<&dyn AuthImport> {
        self.provider(account_key)?.auth_import()
    }
}

impl AccountProviders for AccountPort {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        self.0.catalog()
    }

    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout> {
        self.import(provider).map(AuthImport::layout)
    }

    fn login_candidates(&self, provider: &str) -> &'static [CandidateFolder] {
        self.import(provider).map_or(&[], AuthImport::candidates)
    }

    fn check_login(&self, provider: &str, files: &LoginFiles) -> Result<(), &'static str> {
        self.import(provider)
            .ok_or("logins of this provider cannot be copied")?
            .check(files)
    }

    #[cfg(unix)]
    fn derived_login(
        &self,
        provider: &str,
        folder: std::os::fd::BorrowedFd<'_>,
    ) -> Result<Option<(LoginFiles, [u8; 32])>, &'static str> {
        match self.import(provider) {
            Some(import) => Ok(import
                .derived(folder)?
                .map(|login| (login.files, login.mark))),
            None => Ok(None),
        }
    }

    fn side_files(&self, provider: &str) -> &'static [SideFile] {
        self.provider(provider)
            .and_then(Provider::identity)
            .map_or(&[], |identity| identity.side_files())
    }

    fn identify(
        &self,
        provider: &str,
        files: &LoginFiles,
        side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        self.provider(provider)
            .and_then(Provider::identity)
            .ok_or(LoginConflict(
                "logins of this provider cannot be told apart",
            ))?
            .identify(files, side)
    }

    fn login_style(&self, provider: &str) -> Option<LoginStyle> {
        self.provider(provider)?
            .browser_login()
            .map(BrowserLogin::style)
    }

    fn login_command(
        &self,
        provider: &str,
        home: &Path,
    ) -> Option<Result<LocalLoginCommand, String>> {
        let login = self.provider(provider)?.browser_login()?;
        Some(
            login
                .command(home)
                .map_err(|ProviderUnavailable(reason)| reason),
        )
    }

    fn login_blocker(&self, provider: &str) -> Option<String> {
        let provider = self.provider(provider)?;
        let mut reason = match provider.held() {
            Some(held) => held.to_owned(),
            None => provider.browser_login()?.available().err()?.0,
        };
        reason.truncate(reason.floor_char_boundary(MAX_BLOCKER_BYTES));
        Some(reason)
    }

    fn keyless(&self, provider: &str) -> Option<KeylessEntry> {
        self.provider(provider)?
            .keyless()
            .map(|keyless| KeylessEntry {
                account_id: keyless.account_id,
                label: keyless.label,
            })
    }
}

#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;
