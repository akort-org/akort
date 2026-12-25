//! The installed providers: what akortd builds before the daemon opens, and their production defaults for tests.

use std::sync::Arc;

use super::pool::RuntimeTable;
use crate::process::ProcessHost;

pub use akort_daemon_kernel::login_files::LoginStyle;
pub use akort_daemon_routing::routing::provider_port::AccountProviders;
pub use akort_daemon_supervisor::harness::adapters::acp::KeyringIsolation;
pub use akort_daemon_supervisor::harness::adapters::acp::provider::AntigravityProvider;
pub use akort_daemon_supervisor::provider_wiring::{
    AccountPort, PRODUCTION, ProviderWiringError, assemble, production,
};
pub use akort_providers::provider::{EndpointSource, Provider, ProviderSettings, RuntimeWiring};
pub use akort_providers::registry::{ProviderBuildError, ProviderRegistry};

/// Antigravity's hooks must not depend on whether the test machine has bubblewrap, so nothing is detected here.
fn default_registry() -> Arc<ProviderRegistry> {
    let mut factories = PRODUCTION;
    factories[2] = |settings| {
        let bwrap = KeyringIsolation::Bwrap("/usr/bin/bwrap".into());
        Ok(Arc::new(AntigravityProvider::new(settings, bwrap)))
    };
    let registry = assemble(&ProviderSettings::default(), &factories);
    registry.expect("the default settings name no binary")
}

/// Every production runtime on default settings, which hold no daemon paths, so Claude and Antigravity refuse to launch.
pub fn production_runtimes(host: Arc<dyn ProcessHost>) -> RuntimeTable {
    default_registry().runtimes(&RuntimeWiring {
        host,
        observer: None,
        endpoints: None,
    })
}

/// The production account rules on default settings, which hold no PATH, so a CLI sign-in needs a test override.
pub fn account_port() -> Arc<dyn AccountProviders> {
    Arc::new(AccountPort(default_registry()))
}
