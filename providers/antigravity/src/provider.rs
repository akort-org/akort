//! What Antigravity is and how its runtime is built; held where nothing can keep it away from the keyring.

use std::path::Path;
use std::sync::Arc;

use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_kernel::login_files::{LocalLoginCommand, LoginStyle};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, HomeContract, ProviderBadge, ProviderMeta,
};
use akort_proto::v1::CapabilitySupport::{Partial as P, Supported as S, Unavailable as U};
use akort_providers::Observed;
use akort_providers::pool::RuntimeAdapter;
use akort_providers::provider::{
    AuthImport, BrowserLogin, EndpointProvider, IdentityExtractor, Lifecycle, ModelCatalog,
    Provider, ProviderSettings, ProviderUnavailable, RuntimeWiring,
};

use crate::account_home::{LaunchPlace, ManagedLaunch};
use crate::binary::{BinaryLookup, resolve_binary};
use crate::covers::Desktop;
use crate::host_files::HostRoot;
use crate::isolation::KeyringIsolation;
use crate::lifecycle::AbandonedHosts;
use crate::login::{APP_DATA, LoginAccount, TRACES};
use crate::models::AntigravityModels;
use crate::{AcpConfig, AcpRuntime};

const HOME_FLAG: &str = "--gemini-dir";
const SHARED_HOSTS: ProviderMeta = ProviderMeta {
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
    uncopyable_traces: TRACES,
};
pub static META: ProviderMeta = SHARED_HOSTS;
/// Where launches go into their project's memory group.
static OWN_HOSTS: ProviderMeta = ProviderMeta {
    turn_support: [S, S, S, S, P, S, S, P, U],
    turn_notes: &[(
        "low_memory",
        "Runs one ACP server per active agent (about 500 MB each), so that the memory limit of each project holds.",
    )],
    ..SHARED_HOSTS
};

pub struct AntigravityProvider {
    config: AcpConfig,
    launch: ManagedLaunch,
    containment: ContainmentPolicy,
    /// The own hosts of a held provider, whose runtime adopts none of them.
    abandoned: Option<AbandonedHosts>,
}

impl AntigravityProvider {
    /// Finds out whether this machine can keep the CLI away from the keyring; if not, the provider is held.
    pub fn detected(settings: &ProviderSettings) -> Self {
        let keyring = KeyringIsolation::detect(&settings.containment);
        if let KeyringIsolation::Unavailable(reason) = &keyring {
            tracing::warn!(
                code = "antigravity_isolation_unavailable",
                %reason,
                "Antigravity is held: no sign-in, no import and no launch"
            );
        }
        Self::new(settings, keyring)
    }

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
            desktop: Desktop::of_this_process(),
        };
        let abandoned = settings
            .state_dir
            .as_ref()
            .filter(|_| launch.keyring.held().is_some())
            .map(|state_dir| {
                let root = HostRoot::sealed(state_dir, META.harness_key);
                AbandonedHosts::new(root, config.term_grace)
            });
        Self {
            config,
            launch,
            containment: settings.containment.clone(),
            abandoned,
        }
    }

    fn adapter(&self, wiring: &RuntimeWiring) -> AcpRuntime {
        AcpRuntime::managed(
            wiring.host.clone(),
            self.config.clone(),
            self.launch.clone(),
        )
        .observed(wiring.observer.as_ref())
        .with_permissions(wiring.permissions.clone())
        .placed_by(&self.containment)
    }
}

impl Provider for AntigravityProvider {
    fn meta(&self) -> &ProviderMeta {
        match self.containment.places_launches() {
            true => &OWN_HOSTS,
            false => &META,
        }
    }

    fn home(&self) -> HomeContract {
        HomeContract::Argument(HOME_FLAG)
    }

    fn runtime(&self, wiring: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        Arc::new(self.adapter(wiring))
    }

    fn keyless(&self) -> Option<akort_providers::provider::KeylessAccount> {
        None
    }

    fn auth_import(&self) -> Option<&dyn AuthImport> {
        match self.launch.keyring {
            KeyringIsolation::Unavailable(_) => None,
            KeyringIsolation::Bwrap(_) => Some(&LoginAccount),
        }
    }

    fn identity(&self) -> Option<&dyn IdentityExtractor> {
        Some(&LoginAccount)
    }

    fn browser_login(&self) -> Option<&dyn BrowserLogin> {
        match self.launch.keyring {
            KeyringIsolation::Unavailable(_) => None,
            KeyringIsolation::Bwrap(_) => Some(self),
        }
    }

    fn endpoint(&self) -> Option<&dyn EndpointProvider> {
        None
    }

    fn lifecycle(&self) -> Option<&dyn Lifecycle> {
        self.abandoned.as_ref().map(|hosts| hosts as _)
    }

    fn held(&self) -> Option<&str> {
        self.launch.keyring.held()
    }

    fn models(&self) -> &dyn ModelCatalog {
        &AntigravityModels
    }
}

/// The sign-in runs under the same isolation as a host, or it could write into the user's keyring.
impl BrowserLogin for AntigravityProvider {
    fn style(&self) -> LoginStyle {
        LoginStyle::PasteCode {
            url_hosts: &["accounts.google.com"],
        }
    }

    fn command(&self, home: &Path) -> Result<LocalLoginCommand, ProviderUnavailable> {
        self.launch.keyring.bwrap().map_err(ProviderUnavailable)?;
        let binary = resolve_binary(&self.launch.lookup)?;
        let mut command = self
            .launch
            .agent_on(binary, &self.config, home, &LaunchPlace::default())
            .map_err(ProviderUnavailable)?;
        command.args.push("--login".into());
        Ok(command)
    }

    fn available(&self) -> Result<(), ProviderUnavailable> {
        self.launch.check_available(&self.config)
    }
}

#[cfg(all(test, unix))]
#[path = "provider_tests.rs"]
mod tests;
