use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use crate::harness::adapters::Observed;
use crate::harness::adapters::{
    AcpConfig, AntigravityAcp, ClaudeCli, ClaudeConfig, CodexAppServer, CodexConfig, LocalOpenAiV1,
    LocalV1Config, OpenCodeConfig, OpenCodeServe,
};
use crate::harness::pool::{RuntimeAdapter, TurnObserver};
use crate::process::{ProcessHost, ProcfsHost};

pub struct AdapterRegistry {
    adapters: BTreeMap<&'static str, Arc<dyn RuntimeAdapter>>,
}

impl AdapterRegistry {
    pub fn empty() -> Self {
        Self {
            adapters: BTreeMap::new(),
        }
    }

    pub fn production(host: Arc<dyn ProcessHost>) -> Self {
        Self::production_with(host, None, AdapterConfigs::default())
    }

    /// `production` with `observer` attached to every adapter that reports turn events.
    pub fn production_observed(
        host: Arc<dyn ProcessHost>,
        observer: Arc<dyn TurnObserver>,
    ) -> Self {
        Self::production_with(host, Some(observer), AdapterConfigs::default())
    }

    /// Every production adapter on `configs`; one missing its required config stays registered and refuses launches.
    pub fn production_with(
        host: Arc<dyn ProcessHost>,
        observer: Option<Arc<dyn TurnObserver>>,
        configs: AdapterConfigs,
    ) -> Self {
        let observer = observer.as_ref();
        let AdapterConfigs {
            claude,
            codex,
            opencode,
            acp,
            local_v1,
        } = configs;
        Self::empty()
            .with(Arc::new(
                ClaudeCli::new(host.clone(), claude).observed(observer),
            ))
            .with(Arc::new(
                CodexAppServer::new(host.clone(), codex).observed(observer),
            ))
            .with(Arc::new(
                OpenCodeServe::new(host.clone(), opencode).observed(observer),
            ))
            .with(Arc::new(AntigravityAcp::new(host, acp).observed(observer)))
            .with(Arc::new(LocalOpenAiV1::new(local_v1).observed(observer)))
    }

    pub fn with(mut self, adapter: Arc<dyn RuntimeAdapter>) -> Self {
        self.adapters.insert(adapter.adapter_key(), adapter);
        self
    }

    pub fn get(&self, adapter_key: &str) -> Option<Arc<dyn RuntimeAdapter>> {
        self.adapters.get(adapter_key).cloned()
    }

    pub fn adapter_keys(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.adapters.keys().copied()
    }
}

/// Production adapter backed by `/proc` identity; `None` for adapters without a runtime (e.g. `acp`).
pub fn adapter_for(adapter_key: &str) -> Option<Arc<dyn RuntimeAdapter>> {
    static REGISTRY: OnceLock<AdapterRegistry> = OnceLock::new();
    REGISTRY
        .get_or_init(|| AdapterRegistry::production(Arc::new(ProcfsHost)))
        .get(adapter_key)
}

/// Launch settings for each production adapter; `Default` has no daemon paths, so Claude and Antigravity refuse to launch.
#[derive(Debug, Clone, Default)]
pub struct AdapterConfigs {
    pub claude: ClaudeConfig,
    pub codex: CodexConfig,
    pub opencode: OpenCodeConfig,
    pub acp: AcpConfig,
    pub local_v1: LocalV1Config,
}
