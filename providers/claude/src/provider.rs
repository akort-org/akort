//! What Claude is: its login files, its sign-in and how its runtime is built.

use std::sync::Arc;

use akort_accounts::upstream_identity::{LoginKeys, UpstreamIdentity};
use akort_daemon_kernel::login_files::{
    CandidateFolder, LoginConflict, LoginFile, LoginFiles, LoginLayout, SideFile, SidePlace,
};
use akort_daemon_kernel::login_shape::{LoginShape, NestedShape};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, EndpointRules, HomeContract, ProviderBadge, ProviderMeta,
};
use akort_proto::v1::CapabilitySupport::{Supported as S, Unavailable as U};
use akort_providers::Observed;
use akort_providers::cli_login::CliLogin;
use akort_providers::pool::RuntimeAdapter;
use akort_providers::provider::{
    AuthImport, BrowserLogin, EndpointProvider, IdentityExtractor, Lifecycle, ModelCatalog,
    Provider, ProviderSettings, RuntimeWiring,
};

use crate::models::ClaudeModels;
use crate::{ClaudeCli, ClaudeConfig, ENV_CLAUDE_CONFIG_DIR};

#[path = "identity.rs"]
mod identity;

const LOGIN_FILE: &str = ".credentials.json";

pub static META: ProviderMeta = ProviderMeta {
    harness_key: "claude",
    account_key: "claude",
    label: "Claude",
    account_label: "Claude",
    subscription: Some("Claude subscription"),
    terminal_command: Some("claude"),
    badge: ProviderBadge {
        letters: "Cl",
        fill: 0x2E2311,
        edge: 0x4D3A1B,
        text: 0xFCD34D,
    },
    family: AdapterFamily::NativeCli,
    turn_support: [S, S, S, S, S, S, S, S, U],
    turn_notes: &[(
        "low_memory",
        "Spawns one Bun/Node CLI process per active agent (~350–800 MB each); cannot multiplex sessions in one process.",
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

static CANDIDATES: [CandidateFolder; 1] = [CandidateFolder::Fixed(&[".claude"])];

/// The account file also holds the whole project history, hence its size.
static SIDE_FILES: [SideFile; 2] = [
    SideFile {
        place: SidePlace::InsideFolder,
        name: ".claude.json",
        max_bytes: 16 * 1024 * 1024,
    },
    SideFile {
        place: SidePlace::BesideFolderNamed(".claude"),
        name: ".claude.json",
        max_bytes: 16 * 1024 * 1024,
    },
];

const SHAPE: LoginShape = LoginShape {
    keys: &["accessToken", "apiKey"],
    nested: Some(NestedShape {
        key: "claudeAiOauth",
        keys: &["accessToken", "refreshToken"],
        all: false,
    }),
    missing: "claude credentials lack a non-empty OAuth token or API key",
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
        &SIDE_FILES
    }

    /// Never a [`LoginConflict`]: the side file is only a hint, ignored when it names someone else.
    fn identify(
        &self,
        files: &LoginFiles,
        side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        let keys = files
            .get(LOGIN_FILE)
            .and_then(|login| identity::login_keys(login, side));
        Ok(keys.map(LoginKeys::into_vec).unwrap_or_default())
    }
}

/// Accounts may run through a CLIProxy, but name no endpoint of their own.
struct ProxyEndpoint;

impl EndpointProvider for ProxyEndpoint {
    fn rules(&self) -> EndpointRules {
        EndpointRules {
            accepts_stored_key: false,
            custom: false,
            cliproxy: true,
        }
    }
}

pub struct ClaudeProvider {
    config: ClaudeConfig,
    login: CliLogin,
    models: ClaudeModels,
}

impl ClaudeProvider {
    pub fn new(settings: &ProviderSettings) -> Self {
        let mut config = ClaudeConfig {
            state_dir: settings.state_dir.clone(),
            containment: settings.containment.clone(),
            mcp_bridge: settings.mcp_bridge.clone(),
            egress_proxy: settings.egress_proxy,
            bridge_path: settings.bridge_path.clone(),
            shim_binary: settings.shim_binary.clone(),
            search_path: settings.search_path.clone(),
            ..ClaudeConfig::default()
        };
        if let Some(binary) = settings.binaries.get(META.harness_key) {
            config.binary = binary.clone();
        }
        let login = CliLogin {
            harness_key: META.harness_key,
            product: "Claude Code",
            args: &["auth", "login"],
            binary: config.binary.clone(),
            search_path: settings.search_path.clone(),
        };
        Self {
            config,
            models: ClaudeModels::new(login.clone()),
            login,
        }
    }

    fn adapter(&self, wiring: &RuntimeWiring) -> ClaudeCli {
        ClaudeCli::new(wiring.host.clone(), self.config.clone())
            .with_permissions(wiring.permissions.clone())
            .observed(wiring.observer.as_ref())
    }
}

impl Provider for ClaudeProvider {
    fn meta(&self) -> &ProviderMeta {
        &META
    }

    fn home(&self) -> HomeContract {
        HomeContract::Env(ENV_CLAUDE_CONFIG_DIR)
    }

    fn runtime(&self, wiring: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        Arc::new(self.adapter(wiring))
    }

    fn keyless(&self) -> Option<akort_providers::provider::KeylessAccount> {
        None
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
        Some(&ProxyEndpoint)
    }

    fn lifecycle(&self) -> Option<&dyn Lifecycle> {
        None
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
