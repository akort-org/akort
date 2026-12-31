//! What the local `/v1` endpoint is and how its runtime is built; its only account hook is a keyless endpoint.

use std::sync::Arc;

use akort_daemon_kernel::provider_catalog::{
    AdapterFamily, EndpointRules, HomeContract, ProviderBadge, ProviderMeta,
};
use akort_proto::v1::CapabilitySupport::{Partial as P, Supported as S, Unavailable as U};
use akort_providers::Observed;
use akort_providers::pool::RuntimeAdapter;
use akort_providers::provider::{
    AuthImport, BrowserLogin, EndpointProvider, EndpointSource, IdentityExtractor, Lifecycle,
    ModelCatalog, Provider, ProviderSettings, RuntimeWiring,
};

use crate::models::LocalV1Models;
use crate::{LocalOpenAiV1, LocalV1Config};

pub static META: ProviderMeta = ProviderMeta {
    harness_key: "local-v1",
    account_key: "local_v1",
    label: "Local /v1",
    account_label: "Local endpoint",
    subscription: None,
    terminal_command: None,
    badge: ProviderBadge {
        letters: "Lo",
        fill: 0x1E222D,
        edge: 0x32394B,
        text: 0xD5D9E4,
    },
    family: AdapterFamily::LocalOpenAiCompatible,
    turn_support: [S, S, P, P, P, S, U, P, S],
    turn_notes: &[
        ("tools", "Reported by the local server."),
        ("mcp", "Reported by the local server."),
        (
            "images",
            "Vision depends on the served /v1/models checkpoint.",
        ),
        (
            "plan",
            "Plan mode uses structured tool calls over OpenAI /v1.",
        ),
        (
            "resume",
            "Resume replays compacted transcript over local prefix cache.",
        ),
        ("subagents", "Reported by the local server."),
        (
            "effort",
            "Reasoning effort is not exposed by this endpoint.",
        ),
        (
            "cost",
            "Local GPU compute reports slot hours instead of cloud tokens.",
        ),
        (
            "low_memory",
            "Direct Rust HTTP streaming (~1 MB/agent in akortd; zero per-agent CLI subprocess).",
        ),
    ],
    seals_agent_bearer: true,
    uncopyable_traces: &[],
};

/// Why an account cannot launch without an endpoint, and the way out.
pub(crate) fn no_route(source: Option<&dyn EndpointSource>, account_key: &str) -> String {
    let way_out = source
        .and_then(|source| source.refusal(account_key))
        .unwrap_or("add one without a key, or start akortd with --route-endpoint");
    format!("account {account_key} has no route endpoint: {way_out}")
}

struct KeylessEndpoint;

impl EndpointProvider for KeylessEndpoint {
    fn rules(&self) -> EndpointRules {
        EndpointRules {
            accepts_stored_key: false,
            custom: true,
            cliproxy: false,
        }
    }
}

pub struct LocalV1Provider {
    config: LocalV1Config,
    models: LocalV1Models,
}

impl LocalV1Provider {
    pub fn new(settings: &ProviderSettings) -> Self {
        let config = LocalV1Config {
            state_dir: settings.state_dir.clone(),
            ..LocalV1Config::default()
        };
        Self {
            models: LocalV1Models::new(config.clone()),
            config,
        }
    }

    fn adapter(&self, wiring: &RuntimeWiring) -> LocalOpenAiV1 {
        let adapter = LocalOpenAiV1::new(self.config.clone()).observed(wiring.observer.as_ref());
        match &wiring.endpoints {
            Some(endpoints) => adapter.with_endpoints(endpoints.clone()),
            None => {
                tracing::warn!(
                    provider = META.harness_key,
                    "provider_endpoints_missing: every account is refused for want of a route"
                );
                adapter
            }
        }
    }
}

impl Provider for LocalV1Provider {
    fn meta(&self) -> &ProviderMeta {
        &META
    }

    fn home(&self) -> HomeContract {
        HomeContract::None
    }

    fn runtime(&self, wiring: &RuntimeWiring) -> Arc<dyn RuntimeAdapter> {
        Arc::new(self.adapter(wiring))
    }

    fn keyless(&self) -> Option<akort_providers::provider::KeylessAccount> {
        None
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
        Some(&KeylessEndpoint)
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

    use akort_daemon_containment::process::ProcfsHost;
    use akort_daemon_kernel::Io;
    use akort_daemon_kernel::provider_catalog::CAPABILITY_KEYS;
    use akort_daemon_kernel::state::AccountEndpoint;
    use akort_daemon_kernel::usage::{CommandSample, UsageSample};
    use akort_providers::pool::TurnObserver;

    use super::*;
    use crate::StaticEndpoints;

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

    fn provider() -> LocalV1Provider {
        LocalV1Provider::new(&ProviderSettings {
            state_dir: Some(PathBuf::from("/state")),
            ..ProviderSettings::default()
        })
    }

    #[test]
    fn meta_keeps_its_published_values() {
        assert_eq!(
            (META.harness_key, META.account_key),
            ("local-v1", "local_v1")
        );
        assert_eq!(META.label, "Local /v1");
        assert_eq!(META.family, AdapterFamily::LocalOpenAiCompatible);
        assert_eq!(META.turn_support, [S, S, P, P, P, S, U, P, S]);
        assert!(
            META.turn_notes
                .iter()
                .map(|(key, _)| *key)
                .eq(CAPABILITY_KEYS)
        );
        assert_eq!(
            META.turn_notes.last(),
            Some(&(
                "low_memory",
                "Direct Rust HTTP streaming (~1 MB/agent in akortd; zero per-agent CLI subprocess)."
            ))
        );
        assert!(META.seals_agent_bearer);
    }

    #[test]
    fn the_only_hook_is_a_keyless_endpoint() {
        let provider = provider();
        assert_eq!(provider.home(), HomeContract::None);
        assert!(provider.auth_import().is_none());
        assert!(provider.identity().is_none());
        assert!(provider.browser_login().is_none());
        assert!(provider.lifecycle().is_none());
        let rules = provider.endpoint().map(EndpointProvider::rules);
        assert_eq!(
            rules,
            Some(EndpointRules {
                accepts_stored_key: false,
                custom: true,
                cliproxy: false,
            })
        );
    }

    #[tokio::test]
    async fn runtime_uses_the_wired_state_dir_observer_and_endpoints() {
        let provider = provider();
        assert_eq!(provider.config.state_dir, Some(PathBuf::from("/state")));
        let known = AccountEndpoint {
            url: "http://127.0.0.1:9".into(),
            secret: None,
        };
        let wiring = RuntimeWiring {
            host: Arc::new(ProcfsHost),
            observer: Some(Arc::new(Silent)),
            endpoints: Some(Arc::new(StaticEndpoints(
                [("known".to_owned(), known)].into(),
            ))),
            permissions: Arc::new(akort_providers::permission::FakeBroker),
        };
        let adapter = provider.adapter(&wiring);
        assert!(adapter.observer().is_some());
        let route = adapter.route("known", None).expect("a wired route");
        assert_eq!(route.completions.port_u16(), Some(9));
        assert!(adapter.route("unknown", None).is_err());

        let runtime = provider.runtime(&wiring);
        assert_eq!(runtime.adapter_key(), META.harness_key);
        assert_eq!(runtime.seals_agent_bearer(), META.seals_agent_bearer);
    }
}
