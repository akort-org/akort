//! What OpenCode is and how its runtime is built; it has no account hooks because no agent sees a host login.

use std::sync::Arc;

use akort_daemon_kernel::login_files::{CandidateFolder, UncopyableTrace};
use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, HomeContract, ProviderBadge, ProviderMeta,
};
use akort_proto::v1::CapabilitySupport::{Partial as P, Supported as S};
use akort_providers::Observed;
use akort_providers::pool::RuntimeAdapter;
use akort_providers::provider::{
    AuthImport, BrowserLogin, EndpointProvider, IdentityExtractor, Lifecycle, ModelCatalog,
    Provider, ProviderSettings, RuntimeWiring,
};

use crate::models::OpenCodeModels;
use crate::{OpenCodeConfig, OpenCodeServe};

pub static META: ProviderMeta = ProviderMeta {
    harness_key: "opencode",
    account_key: "opencode",
    label: "OpenCode",
    account_label: "OpenCode",
    subscription: None,
    terminal_command: Some("opencode"),
    badge: ProviderBadge {
        letters: "Oc",
        fill: 0x162B4D,
        edge: 0x4B7BF5,
        text: 0x93C5FD,
    },
    family: AdapterFamily::NativeCli,
    turn_support: [S, S, P, S, S, P, P, P, S],
    turn_notes: &[(
        "low_memory",
        "Single shared opencode serve daemon serves unlimited concurrent sessions.",
    )],
    seals_agent_bearer: true,
    uncopyable_traces: &[
        UncopyableTrace {
            folder: CandidateFolder::Fixed(&[".local", "share", "opencode"]),
            files: &["auth.json"],
            reason: UNCOPYABLE,
        },
        UncopyableTrace {
            folder: CandidateFolder::Fixed(&[".config", "opencode"]),
            files: &["auth.json"],
            reason: UNCOPYABLE,
        },
    ],
};

const UNCOPYABLE: &str = "OpenCode logins only work inside OpenCode for now";

pub struct OpenCodeProvider {
    config: OpenCodeConfig,
    models: OpenCodeModels,
}

impl OpenCodeProvider {
    pub fn new(settings: &ProviderSettings) -> Self {
        let mut config = OpenCodeConfig {
            containment: settings.containment.clone(),
            mcp_bridge: settings.mcp_bridge.clone(),
            egress_proxy: settings.egress_proxy,
            bridge_path: settings.bridge_path.clone(),
            daemon_state_dir: settings.state_dir.clone(),
            shim_binary: settings.shim_binary.clone(),
            ..OpenCodeConfig::default()
        };
        match &settings.state_dir {
            Some(state_dir) => config.state_dir = state_dir.join("opencode"),
            None => tracing::warn!(
                provider = META.harness_key,
                state_dir = %config.state_dir.display(),
                "provider_state_dir_missing: using the default state folder"
            ),
        }
        if let Some(binary) = settings.binaries.get(META.harness_key) {
            config.binary = binary.clone();
        }
        Self {
            models: OpenCodeModels::new(config.binary.clone()),
            config,
        }
    }

    fn adapter(&self, wiring: &RuntimeWiring) -> OpenCodeServe {
        OpenCodeServe::new(wiring.host.clone(), self.config.clone())
            .observed(wiring.observer.as_ref())
    }
}

impl Provider for OpenCodeProvider {
    fn meta(&self) -> &ProviderMeta {
        &META
    }

    fn home(&self) -> HomeContract {
        HomeContract::None
    }

    fn runtime(&self, wiring: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        Arc::new(self.adapter(wiring))
    }

    fn auth_import(&self) -> Option<&dyn AuthImport> {
        None
    }

    fn identity(&self) -> Option<&dyn IdentityExtractor> {
        None
    }

    fn browser_login(&self) -> Option<&dyn BrowserLogin> {
        None
    }

    fn endpoint(&self) -> Option<&dyn EndpointProvider> {
        None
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
mod tests {
    use std::path::PathBuf;

    use akort_daemon_containment::containment::ContainmentPolicy;
    use akort_daemon_containment::process::ProcfsHost;
    use akort_daemon_kernel::Io;
    use akort_daemon_kernel::usage::{CommandSample, UsageSample};
    use akort_providers::pool::TurnObserver;
    use akort_providers::shim::McpBridge;

    use super::*;

    struct Silent;

    impl TurnObserver for Silent {
        fn on_usage<'a>(&'a self, _agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_file_edit<'a>(
            &'a self,
            _agent_id: &'a str,
            _path: &'a str,
            _changed_loc: u64,
        ) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
            Box::pin(async {})
        }
    }

    fn settings() -> ProviderSettings {
        ProviderSettings {
            state_dir: Some(PathBuf::from("/state")),
            mcp_bridge: Some(McpBridge {
                command: "bridge".into(),
                args: vec!["--stdio".into()],
            }),
            bridge_path: Some(PathBuf::from("/bin/bridge")),
            shim_binary: Some(PathBuf::from("/bin/shim")),
            containment: ContainmentPolicy::new().with_allow_uncontained_local_workers(true),
            egress_proxy: true,
            binaries: [
                ("codex".to_owned(), PathBuf::from("/bin/other")),
                ("opencode".to_owned(), PathBuf::from("/bin/own")),
            ]
            .into(),
            ..ProviderSettings::default()
        }
    }

    #[test]
    fn meta_keeps_its_published_values() {
        assert_eq!(
            (META.harness_key, META.account_key),
            ("opencode", "opencode")
        );
        assert_eq!(META.label, "OpenCode");
        assert_eq!(META.family, AdapterFamily::NativeCli);
        assert_eq!(META.turn_support, [S, S, P, S, S, P, P, P, S]);
        assert_eq!(
            META.turn_notes,
            [(
                "low_memory",
                "Single shared opencode serve daemon serves unlimited concurrent sessions."
            )]
        );
        assert!(META.seals_agent_bearer);
    }

    #[test]
    fn no_account_hook_is_claimed() {
        let provider = OpenCodeProvider::new(&settings());
        assert_eq!(provider.home(), HomeContract::None);
        assert!(provider.auth_import().is_none());
        assert!(provider.identity().is_none());
        assert!(provider.browser_login().is_none());
        assert!(provider.endpoint().is_none());
        assert!(provider.lifecycle().is_none());
    }

    #[test]
    fn settings_reach_the_launch_config() {
        let OpenCodeProvider { config, .. } = OpenCodeProvider::new(&settings());
        assert_eq!(config.binary, PathBuf::from("/bin/own"));
        assert_eq!(config.state_dir, PathBuf::from("/state/opencode"));
        assert_eq!(config.daemon_state_dir, Some(PathBuf::from("/state")));
        assert_eq!(config.mcp_bridge, settings().mcp_bridge);
        assert_eq!(config.bridge_path, Some(PathBuf::from("/bin/bridge")));
        assert_eq!(config.shim_binary, Some(PathBuf::from("/bin/shim")));
        assert!(config.containment.allow_uncontained_local_workers);
        assert!(config.egress_proxy);
    }

    #[test]
    fn default_settings_keep_the_default_binary() {
        let config = OpenCodeProvider::new(&ProviderSettings::default()).config;
        assert_eq!(config.binary, OpenCodeConfig::default().binary);
        assert_eq!(config.state_dir, OpenCodeConfig::default().state_dir);
    }

    #[test]
    fn runtime_answers_to_the_harness_key_and_keeps_the_observer() {
        let provider = OpenCodeProvider::new(&settings());
        let mut wiring = RuntimeWiring {
            host: Arc::new(ProcfsHost),
            observer: None,
            endpoints: None,
        };
        assert!(provider.adapter(&wiring).observer().is_none());
        wiring.observer = Some(Arc::new(Silent));
        assert!(provider.adapter(&wiring).observer().is_some());
        let runtime = provider.runtime(&wiring);
        assert_eq!(runtime.adapter_key(), META.harness_key);
        assert_eq!(runtime.seals_agent_bearer(), META.seals_agent_bearer);
    }
}
