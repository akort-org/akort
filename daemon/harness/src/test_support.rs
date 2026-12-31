//! The installed providers on their default settings, for tests.

use std::sync::Arc;

use akort_daemon_containment::process::ProcessHost;
use akort_daemon_routing::routing::provider_port::AccountProviders;
use akort_provider_antigravity::provider::AntigravityProvider;
use akort_providers::provider::{ProviderSettings, RuntimeWiring};
use akort_providers::registry::{ProviderRegistry, RuntimeTable};

use crate::adapters::acp::KeyringIsolation;
use crate::provider_wiring::{AccountPort, production_with_antigravity};

/// Antigravity's hooks must not depend on whether the test machine has bubblewrap, so nothing is detected here.
fn default_registry() -> Arc<ProviderRegistry> {
    let registry = production_with_antigravity(&ProviderSettings::default(), |settings| {
        let bwrap = KeyringIsolation::Bwrap("/usr/bin/bwrap".into());
        Ok(Arc::new(AntigravityProvider::new(settings, bwrap)))
    });
    registry.expect("the default settings name no binary")
}

/// Every production runtime on default settings, which hold no daemon paths, so Claude and Antigravity refuse to launch.
pub fn production_runtimes(host: Arc<dyn ProcessHost>) -> RuntimeTable {
    default_registry().runtimes(&RuntimeWiring {
        host,
        observer: None,
        endpoints: None,
        permissions: Arc::new(akort_providers::permission::FakeBroker),
    })
}

/// The production account rules on default settings, which hold no PATH, so a CLI sign-in needs a test override.
pub fn account_port() -> Arc<dyn AccountProviders> {
    Arc::new(AccountPort(default_registry()))
}
