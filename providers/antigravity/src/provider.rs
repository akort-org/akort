//! What Antigravity is: its login files, its account home and why it is held for now.

use std::sync::Arc;

use akort_daemon_kernel::login_files::{
    CandidateFolder, LoginConflict, LoginFile, LoginFiles, LoginLayout, SideFile, UncopyableTrace,
};
use akort_daemon_kernel::login_shape::{LoginShape, NestedShape};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, HomeContract, ProviderBadge, ProviderMeta,
};
use akort_proto::upstream_identity::UpstreamIdentity;
use akort_proto::v1::CapabilitySupport::{Partial as P, Supported as S};
use akort_providers::Observed;
use akort_providers::pool::RuntimeAdapter;
use akort_providers::provider::{
    AuthImport, BrowserLogin, EndpointProvider, IdentityExtractor, Lifecycle, Provider,
    ProviderSettings, RuntimeWiring,
};

use crate::account_home::{KeyringIsolation, ManagedLaunch};
use crate::binary::BinaryLookup;
use crate::identity::login_keys;
use crate::lifecycle::UnisolatedHosts;
use crate::{AcpConfig, AcpRuntime};

const HOME_FLAG: &str = "--gemini-dir";
const APP_DATA: &str = "antigravity-acp";
const OAUTH_FILE: &str = "antigravity-oauth-token";
const ACP_FILE: &str = "acp_token.json";
const MAX_LOGIN_BYTES: usize = 1024 * 1024;
const T3_PROFILES: &[&str] = &[".t3", "userdata", "providers", "antigravity"];
const MAX_T3_PROFILES: usize = 64;

const GEMINI_ACP: CandidateFolder = CandidateFolder::Fixed(&[".gemini", APP_DATA]);
const GEMINI_CLI: CandidateFolder = CandidateFolder::Fixed(&[".gemini", "antigravity-cli"]);
const T3_ACP: CandidateFolder = t3_profile(&[APP_DATA]);
const T3_CLI: CandidateFolder = t3_profile(&["antigravity-cli"]);

const fn t3_profile(then: &'static [&'static str]) -> CandidateFolder {
    CandidateFolder::EachChild {
        parent: T3_PROFILES,
        max_children: MAX_T3_PROFILES,
        then,
    }
}

const fn trace(folder: CandidateFolder) -> UncopyableTrace {
    UncopyableTrace {
        folder,
        files: &[OAUTH_FILE, ACP_FILE, "auth.json", "credentials.json"],
    }
}

pub static META: ProviderMeta = ProviderMeta {
    harness_key: "antigravity",
    account_key: "antigravity",
    label: "Antigravity",
    account_label: "Antigravity",
    subscription: None,
    terminal_command: Some("antigravity"),
    badge: ProviderBadge {
        letters: "Ag",
        fill: 0x271F3F,
        edge: 0x3D2F60,
        text: 0xA78BFA,
    },
    family: AdapterFamily::NativeCli,
    turn_support: [S, S, S, S, P, S, S, P, S],
    turn_notes: &[(
        "low_memory",
        "Single shared ACP server per account multiplexes concurrent sessions.",
    )],
    seals_agent_bearer: true,
    uncopyable_traces: &[
        trace(GEMINI_ACP),
        trace(GEMINI_CLI),
        trace(CandidateFolder::Fixed(&[".gemini", "antigravity"])),
        trace(CandidateFolder::Fixed(&[".antigravity"])),
        trace(CandidateFolder::Fixed(&[".config", "antigravity"])),
        trace(T3_ACP),
        trace(T3_CLI),
    ],
};

static LAYOUT: LoginLayout = LoginLayout {
    folder: Some(APP_DATA),
    files: &[
        LoginFile {
            name: OAUTH_FILE,
            max_bytes: MAX_LOGIN_BYTES,
        },
        LoginFile {
            name: ACP_FILE,
            max_bytes: MAX_LOGIN_BYTES,
        },
    ],
};

static CANDIDATES: [CandidateFolder; 4] = [GEMINI_ACP, GEMINI_CLI, T3_ACP, T3_CLI];

const TOKEN_KEYS: &[&str] = &["access_token", "refresh_token"];

const fn shape(missing: &'static str) -> LoginShape {
    LoginShape {
        keys: TOKEN_KEYS,
        nested: Some(NestedShape {
            key: "token",
            keys: TOKEN_KEYS,
            all: false,
        }),
        missing,
    }
}

/// The refusal names the file, whatever is wrong with it.
const SHAPES: [(&str, LoginShape); 2] = [
    (
        OAUTH_FILE,
        shape("antigravity-oauth-token is not a JSON object with an access or refresh token"),
    ),
    (
        ACP_FILE,
        shape("acp_token.json is not a JSON object with an access or refresh token"),
    ),
];

struct LoginAccount;

impl AuthImport for LoginAccount {
    fn layout(&self) -> &'static LoginLayout {
        &LAYOUT
    }

    fn candidates(&self) -> &'static [CandidateFolder] {
        &CANDIDATES
    }

    fn check(&self, files: &LoginFiles) -> Result<(), &'static str> {
        if files.is_empty() {
            return Err("neither antigravity-oauth-token nor acp_token.json is there");
        }
        SHAPES
            .iter()
            .filter_map(|(name, shape)| Some((files.get(name)?, shape)))
            .try_for_each(|(bytes, shape)| shape.check(bytes).map_err(|_| shape.missing))
    }
}

impl IdentityExtractor for LoginAccount {
    fn side_files(&self) -> &'static [SideFile] {
        &[]
    }

    fn identify(
        &self,
        files: &LoginFiles,
        _side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        login_keys(files)
    }
}

pub struct AntigravityProvider {
    config: AcpConfig,
    launch: ManagedLaunch,
    old_hosts: UnisolatedHosts,
}

impl AntigravityProvider {
    pub fn new(settings: &ProviderSettings, keyring: KeyringIsolation) -> Self {
        let config = AcpConfig {
            adapter_key: META.harness_key,
            state_dir: settings.state_dir.clone(),
            mcp_bridge: settings.mcp_bridge.clone(),
            ..AcpConfig::default()
        };
        let launch = ManagedLaunch {
            lookup: BinaryLookup {
                explicit: settings.binaries.get(META.harness_key).cloned(),
                search_path: settings.search_path.clone(),
                user_home: settings.user_home.clone(),
            },
            home_flag: HOME_FLAG,
            app_data: APP_DATA,
            keyring,
        };
        let old_hosts = UnisolatedHosts::new(settings.state_dir.as_deref(), META.harness_key);
        Self {
            config,
            launch,
            old_hosts,
        }
    }

    fn adapter(&self, wiring: &RuntimeWiring) -> AcpRuntime {
        AcpRuntime::managed(
            wiring.host.clone(),
            self.config.clone(),
            self.launch.clone(),
        )
        .observed(wiring.observer.as_ref())
    }
}

impl Provider for AntigravityProvider {
    fn meta(&self) -> &ProviderMeta {
        &META
    }

    fn home(&self) -> HomeContract {
        HomeContract::Argument(HOME_FLAG)
    }

    fn runtime(&self, wiring: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        Arc::new(self.adapter(wiring))
    }

    fn auth_import(&self) -> Option<&dyn AuthImport> {
        match self.launch.keyring {
            KeyringIsolation::Unproven => None,
            KeyringIsolation::Proven => Some(&LoginAccount),
        }
    }

    fn identity(&self) -> Option<&dyn IdentityExtractor> {
        Some(&LoginAccount)
    }

    /// The CLI signs in with a pasted code, which no hook can carry yet.
    fn browser_login(&self) -> Option<&dyn BrowserLogin> {
        None
    }

    fn endpoint(&self) -> Option<&dyn EndpointProvider> {
        None
    }

    fn lifecycle(&self) -> Option<&dyn Lifecycle> {
        Some(&self.old_hosts)
    }
}

#[cfg(all(test, unix))]
#[path = "provider_tests.rs"]
mod tests;
