//! One fake provider port: `claude` has every login hook, `opencode` none and `local_v1` only an endpoint.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use akort_accounts::upstream_identity::{IdentityStrength, UpstreamIdentity};
use akort_daemon_kernel::login_files::{
    CandidateFolder, LocalLoginCommand, LoginConflict, LoginFile, LoginFiles, LoginLayout,
    LoginStyle, SideFile,
};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, CatalogEntry, EndpointRules, HomeContract, ProviderBadge, ProviderCapabilities,
    ProviderCatalog, ProviderMeta,
};
use akort_daemon_routing::routing::provider_port::{AccountProviders, KeylessEntry};
use akort_proto::v1::CapabilitySupport;

/// Copied into `kept`; every word `key=<k>` in a file names an account, and two files that differ contradict.
pub static LAYOUT: LoginLayout = LoginLayout {
    folder: &["kept"],
    files: &[
        LoginFile {
            name: "first",
            max_bytes: 1024,
        },
        LoginFile {
            name: "second",
            max_bytes: 1024,
        },
    ],
};

pub struct FakeAccountPort {
    catalog: Arc<ProviderCatalog>,
    login: Result<LocalLoginCommand, String>,
}

impl FakeAccountPort {
    /// `login` is what the `claude` sign-in answers.
    pub fn new(login: Result<LocalLoginCommand, String>) -> Self {
        let login_hooks = ProviderCapabilities::from_hooks(true, true, true, false, true);
        let no_hooks = ProviderCapabilities::from_hooks(false, false, false, false, false);
        let endpoint_only = ProviderCapabilities::from_hooks(false, false, false, true, false);
        let claude_home = HomeContract::Env("CLAUDE_CONFIG_DIR");
        let keyless = EndpointRules {
            accepts_stored_key: false,
            custom: true,
            cliproxy: false,
        };
        let catalog = ProviderCatalog::new(vec![
            entry("claude", "claude", login_hooks, claude_home, None),
            entry("opencode", "opencode", no_hooks, HomeContract::None, None),
            entry(
                "local-v1",
                "local_v1",
                endpoint_only,
                HomeContract::None,
                Some(keyless),
            ),
        ]);
        Self {
            catalog: Arc::new(catalog.expect("the keys differ")),
            login,
        }
    }

    /// A `claude` sign-in that runs `script` in a shell.
    pub fn signing_in(script: &str) -> Self {
        Self::new(Ok(LocalLoginCommand {
            binary: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
        }))
    }
}

fn entry(
    harness_key: &'static str,
    account_key: &'static str,
    capabilities: ProviderCapabilities,
    home: HomeContract,
    endpoint: Option<EndpointRules>,
) -> CatalogEntry {
    CatalogEntry {
        meta: ProviderMeta {
            harness_key,
            account_key,
            label: account_key,
            account_label: account_key,
            subscription: None,
            terminal_command: None,
            badge: ProviderBadge {
                letters: "Fa",
                fill: 0,
                edge: 0,
                text: 0,
            },
            family: AdapterFamily::NativeCli,
            turn_support: [CapabilitySupport::Unknown; 9],
            turn_notes: &[],
            seals_agent_bearer: true,
            uncopyable_traces: &[],
        },
        capabilities,
        home,
        endpoint,
        held: None,
        preferred_models: &[],
    }
}

impl AccountProviders for FakeAccountPort {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        &self.catalog
    }

    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout> {
        (provider == "claude").then_some(&LAYOUT)
    }

    fn login_candidates(&self, provider: &str) -> &'static [CandidateFolder] {
        match provider {
            "claude" => &[CandidateFolder::Fixed(&[".claude"])],
            _ => &[],
        }
    }

    fn check_login(&self, _: &str, files: &LoginFiles) -> Result<(), &'static str> {
        match files.iter().any(|(_, bytes)| bytes.is_empty()) {
            true => Err("a login file is empty"),
            false => Ok(()),
        }
    }

    fn side_files(&self, _: &str) -> &'static [SideFile] {
        &[]
    }

    fn identify(
        &self,
        _: &str,
        files: &LoginFiles,
        _: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        let keys: BTreeSet<&str> = files
            .iter()
            .filter_map(|(_, bytes)| std::str::from_utf8(bytes).ok())
            .flat_map(str::split_whitespace)
            .filter_map(|word| word.strip_prefix("key="))
            .collect();
        if keys.len() > 1 {
            return Err(LoginConflict("the files name two accounts"));
        }
        let named = keys.into_iter().map(|key| UpstreamIdentity {
            key: key.to_owned(),
            strength: IdentityStrength::Account,
        });
        Ok(named.collect())
    }

    fn login_style(&self, provider: &str) -> Option<LoginStyle> {
        (provider == "claude").then_some(LoginStyle::OpensBrowser)
    }

    fn login_command(&self, provider: &str, _: &Path) -> Option<Result<LocalLoginCommand, String>> {
        (provider == "claude").then(|| self.login.clone())
    }

    fn login_blocker(&self, provider: &str) -> Option<String> {
        self.login_command(provider, Path::new(""))?.err()
    }

    fn keyless(&self, _: &str) -> Option<KeylessEntry> {
        None
    }
}
