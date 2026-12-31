// SPDX-License-Identifier: AGPL-3.0-only
//! The production providers on a machine without bubblewrap.

use std::sync::Arc;

use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_harness::provider_wiring::{AccountPort, production};
use akort_daemon_kernel::session::{PoolError, SessionKey};
use akort_daemon_routing::routing::provider_port::AccountProviders;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_proto::v1;
use akort_providers::pool::LaunchSpec;
use akort_providers::provider::{ProviderSettings, RuntimeWiring};

use super::host::PROVIDER;
use crate::common::{TestDir, assert_rejected, clock, local, meta, owner};

#[tokio::test]
async fn without_bubblewrap_antigravity_offers_nothing_and_says_why() {
    let dir = TestDir::new("pasted-held");
    let missing = dir.path().join("no-bwrap");
    let settings = ProviderSettings {
        state_dir: Some(dir.path().to_path_buf()),
        containment: ContainmentPolicy::new().with_bwrap_binary(&missing),
        ..ProviderSettings::default()
    };
    let registry = production(&settings).expect("the other providers still work");
    let port = Arc::new(AccountPort(registry.clone()));
    assert!(port.login_layout(PROVIDER).is_none(), "no import");
    assert_eq!(port.login_style(PROVIDER), None, "no sign-in");
    assert!(port.login_command(PROVIDER, dir.path()).is_none());
    assert!(port.login_style("claude").is_some());

    let runtimes = registry.runtimes(&RuntimeWiring {
        host: Arc::new(ProcfsHost),
        observer: None,
        endpoints: None,
        permissions: Arc::new(akort_providers::permission::FakeBroker),
    });
    let runtime = runtimes.get(PROVIDER).expect("listed, but held");
    let key = SessionKey {
        agent_id: "agent".into(),
        harness_key: PROVIDER.into(),
        provider_key: PROVIDER.into(),
        account_key: "antigravity-work".into(),
    };
    let refused = runtime.prepare(&key, &LaunchSpec::default()).await;
    let Err(PoolError::LaunchRefused(reason)) = refused else {
        panic!("{refused:?}");
    };
    assert!(reason.contains("bubblewrap (bwrap)"), "{reason}");
    assert!(!reason.contains(missing.to_str().unwrap()), "{reason}");

    let config = DaemonConfig::new(dir.path())
        .with_environment("env-local", "env-local")
        .with_account_providers(port)
        .with_clock(clock());
    let daemon = AkortDaemon::open(config).expect("open daemon");
    let request = v1::ListAccountSourcesRequest::default();
    let listed = daemon.read_account_sources(&owner(), request).await;
    let providers = listed.expect("the sources are listed").providers;
    let mut providers = providers.into_iter();
    let row = providers.find(|row| row.provider_key == PROVIDER).unwrap();
    let hooks = row.hooks.expect("hooks");
    assert!(!hooks.auth_import && !hooks.browser_login && !hooks.login_paste_code);
    assert_eq!(row.login_blocker, reason);

    let request = v1::LaunchLocalAccountLoginRequest {
        meta: meta(local(), 0),
        provider_key: PROVIDER.into(),
        account_name: Some("Work".into()),
        ..Default::default()
    };
    let refused = daemon.submit(&owner(), request).await.unwrap();
    assert_rejected(&refused, v1::IssueCode::Unsupported);
    assert!(!dir.path().join("accounts").exists());
    daemon.shutdown();
}
