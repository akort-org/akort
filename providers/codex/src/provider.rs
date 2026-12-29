//! What Codex is: its login files, its sign-in and how its runtime is built.

use std::sync::Arc;

use akort_accounts::upstream_identity::{LoginKeys, UpstreamIdentity};
use akort_daemon_containment::process::ProcessHost;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::login_files::{
    CandidateFolder, LoginConflict, LoginFile, LoginFiles, LoginLayout, SideFile,
};
use akort_daemon_kernel::login_shape::{LoginShape, NestedShape};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, HomeContract, ProviderBadge, ProviderMeta,
};
use akort_daemon_kernel::session::{PoolError, SessionBinding, SessionKey};
use akort_proto::v1::CapabilitySupport::Supported as S;
use akort_providers::Observed;
use akort_providers::cli_login::CliLogin;
use akort_providers::pool::{RuntimeAdapter, TerminateOutcome};
use akort_providers::provider::{
    AuthImport, BrowserLogin, EndpointProvider, IdentityExtractor, Lifecycle, ModelCatalog,
    Provider, ProviderSettings, RuntimeWiring,
};

use crate::models::CodexModels;
use crate::{CodexAppServer, CodexConfig, ENV_CODEX_HOME, retire_unverified_binding_for_owner};

#[path = "identity.rs"]
mod identity;

const LOGIN_FILE: &str = "auth.json";

pub static META: ProviderMeta = ProviderMeta {
    harness_key: "codex",
    account_key: "codex",
    label: "Codex",
    account_label: "Codex",
    subscription: Some("ChatGPT subscription"),
    terminal_command: Some("codex"),
    badge: ProviderBadge {
        letters: "Cx",
        fill: 0x11342C,
        edge: 0x1D5245,
        text: 0x6EE7B7,
    },
    family: AdapterFamily::NativeCli,
    turn_support: [S, S, S, S, S, S, S, S, S],
    turn_notes: &[(
        "low_memory",
        "Single shared codex app-server multiplexes concurrent threads in one process.",
    )],
    seals_agent_bearer: true,
    uncopyable_traces: &[],
};

static LAYOUT: LoginLayout = LoginLayout {
    folder: &[],
    files: &[LoginFile {
        name: LOGIN_FILE,
        max_bytes: 1024 * 1024,
    }],
};

static CANDIDATES: [CandidateFolder; 1] = [CandidateFolder::Fixed(&[".codex"])];

const SHAPE: LoginShape = LoginShape {
    keys: &["OPENAI_API_KEY"],
    nested: Some(NestedShape {
        key: "tokens",
        keys: &["access_token", "refresh_token", "id_token"],
        all: true,
    }),
    missing: "codex auth.json lacks a non-empty OPENAI_API_KEY or complete OAuth tokens",
};

struct LoginAccount;

impl AuthImport for LoginAccount {
    fn layout(&self) -> &'static LoginLayout {
        &LAYOUT
    }

    fn candidates(&self) -> &'static [CandidateFolder] {
        &CANDIDATES
    }

    fn check(&self, files: &LoginFiles) -> Result<(), &'static str> {
        SHAPE.check(files.get(LOGIN_FILE).ok_or(SHAPE.missing)?)
    }
}

impl IdentityExtractor for LoginAccount {
    fn side_files(&self) -> &'static [SideFile] {
        &[]
    }

    /// Never a [`LoginConflict`]: there is only one file.
    fn identify(
        &self,
        files: &LoginFiles,
        _side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        let keys = files.get(LOGIN_FILE).and_then(identity::login_keys);
        Ok(keys.map(LoginKeys::into_vec).unwrap_or_default())
    }
}

struct UnverifiedHosts;

impl Lifecycle for UnverifiedHosts {
    fn retire_for_owner<'a>(
        &'a self,
        host: &'a dyn ProcessHost,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
        external_session_id: &'a str,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(retire_unverified_binding_for_owner(
            host,
            key,
            binding,
            external_session_id,
        ))
    }
}

pub struct CodexProvider {
    config: CodexConfig,
    login: CliLogin,
    models: CodexModels,
}

impl CodexProvider {
    pub fn new(settings: &ProviderSettings) -> Self {
        let mut config = CodexConfig {
            daemon_state_dir: settings.state_dir.clone(),
            containment: settings.containment.clone(),
            mcp_bridge: settings.mcp_bridge.clone(),
            egress_proxy: settings.egress_proxy,
            bridge_path: settings.bridge_path.clone(),
            shim_binary: settings.shim_binary.clone(),
            ..CodexConfig::default()
        };
        match &settings.state_dir {
            Some(state_dir) => config.state_dir = state_dir.join("codex"),
            None => tracing::warn!(
                provider = META.harness_key,
                state_dir = %config.state_dir.display(),
                "provider_state_dir_missing: using the default state folder"
            ),
        }
        if let Some(binary) = settings.binaries.get(META.harness_key) {
            config.binary = binary.clone();
        }
        let login = CliLogin {
            harness_key: META.harness_key,
            product: "Codex",
            args: &["login"],
            binary: config.binary.clone(),
            search_path: settings.search_path.clone(),
        };
        Self {
            config,
            models: CodexModels::new(login.clone()),
            login,
        }
    }

    fn adapter(&self, wiring: &RuntimeWiring) -> CodexAppServer {
        CodexAppServer::new(wiring.host.clone(), self.config.clone())
            .observed(wiring.observer.as_ref())
    }
}

impl Provider for CodexProvider {
    fn meta(&self) -> &ProviderMeta {
        &META
    }

    fn home(&self) -> HomeContract {
        HomeContract::Env(ENV_CODEX_HOME)
    }

    fn runtime(&self, wiring: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        Arc::new(self.adapter(wiring))
    }

    fn auth_import(&self) -> Option<&dyn AuthImport> {
        Some(&LoginAccount)
    }

    fn identity(&self) -> Option<&dyn IdentityExtractor> {
        Some(&LoginAccount)
    }

    fn browser_login(&self) -> Option<&dyn BrowserLogin> {
        Some(&self.login)
    }

    fn endpoint(&self) -> Option<&dyn EndpointProvider> {
        None
    }

    fn lifecycle(&self) -> Option<&dyn Lifecycle> {
        Some(&UnverifiedHosts)
    }

    fn held(&self) -> Option<&str> {
        None
    }

    fn models(&self) -> &dyn ModelCatalog {
        &self.models
    }
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;
