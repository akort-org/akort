//! The daemon's checks on an account source's address and on what an update may change.

use akort_accounts::endpoint_uri::local_v1_uri;

use crate::v1::AccountSourceKind::{Cliproxy, Custom};
use crate::{Rejection, issue, v1};

fn is(source: &v1::AccountSource, kind: v1::AccountSourceKind) -> bool {
    source.kind == Some(kind as i32)
}

/// The daemon's `ensure_usable_address`: a local endpoint must be one that can route.
pub(crate) fn admit_address(source: &v1::AccountSource) -> Result<(), Rejection> {
    if source.harness_key != "local_v1" || !is(source, Custom) {
        return Ok(());
    }
    let address = source.base_url.as_deref().unwrap_or_default();
    match local_v1_uri(address, "models") {
        Ok(_) => Ok(()),
        Err(_) => Err(issue(v1::IssueCode::InvalidArgument)),
    }
}

/// The daemon's `unsupported_binding`: what a CLI agent of the source's provider cannot run on, `None` when it can.
pub(crate) fn unsupported_binding(source: &v1::AccountSource) -> Option<&'static str> {
    if is(source, Cliproxy) {
        return Some("CLIProxy");
    }
    (is(source, Custom) && source.harness_key != "local_v1").then_some("a custom endpoint")
}

/// An update keeps the source's kind and a CLIProxy base, and needs a usable local endpoint address.
pub(crate) fn admit_update(
    wanted: &v1::AccountSource,
    current: &v1::AccountSource,
) -> Result<(), Rejection> {
    let moves_proxy = is(wanted, Cliproxy) && wanted.base_url != current.base_url;
    if wanted.kind != current.kind || moves_proxy {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    admit_address(wanted)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use akort_daemon_kernel::identity::Actor;
    use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};

    use super::*;
    use crate::ShadowBackend;
    use crate::atlas::ENV_LOCAL;
    use crate::client::AkortClient;

    const USABLE: &str = "https://gpu.example/v1";

    struct Hosts {
        shadow: ShadowBackend,
        daemon: Arc<AkortDaemon>,
        dir: PathBuf,
    }

    impl Drop for Hosts {
        fn drop(&mut self) {
            self.daemon.shutdown();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn endpoint(id: &str, address: &str) -> v1::AccountSource {
        v1::AccountSource {
            r#ref: Some(v1::Ref {
                kind: "account_sources".into(),
                id: id.into(),
                ..Default::default()
            }),
            kind: Some(Custom as i32),
            harness_key: "local_v1".into(),
            label: "Own".into(),
            enabled: true,
            base_url: Some(address.into()),
            upstream_identity: format!("custom:{id}"),
            refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
            generation: 1,
            ..Default::default()
        }
    }

    impl Hosts {
        fn open() -> Self {
            let dir = std::env::temp_dir().join(format!("akort-sources-{}", uuid::Uuid::now_v7()));
            let config = DaemonConfig::new(&dir)
                .with_environment(ENV_LOCAL, ENV_LOCAL)
                .with_account_providers(akort_daemon_harness::test_support::account_port());
            Self {
                shadow: ShadowBackend::atlas().0,
                daemon: AkortDaemon::open(config).expect("open daemon"),
                dir,
            }
        }

        fn meta(&self) -> Option<v1::CommandMeta> {
            Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                device_id: self.shadow.caller_device_id().into(),
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.into(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        }

        /// What both hosts answer, asserted equal: the issue code, or `None` when stored.
        async fn add(&self, source: v1::AccountSource) -> Option<i32> {
            let request = v1::AddAccountSourceRequest {
                meta: self.meta(),
                source: Some(source),
                import_source_path: None,
                ..Default::default()
            };
            let real = self.daemon.submit(&Actor::owner(), request.clone()).await;
            let demo = self.shadow.add_account_source(request).await;
            same(real.expect("daemon"), demo.expect("shadow"))
        }

        async fn update(&self, source: v1::AccountSource) -> Option<i32> {
            let request = v1::UpdateAccountSourceRequest {
                meta: self.meta(),
                source: Some(source),
            };
            let real = self.daemon.submit(&Actor::owner(), request.clone()).await;
            let demo = self.shadow.update_account_source(request).await;
            same(real.expect("daemon"), demo.expect("shadow"))
        }
    }

    fn same(real: v1::Receipt, demo: v1::Receipt) -> Option<i32> {
        let code = |receipt: &v1::Receipt| receipt.issue.as_ref().and_then(|issue| issue.code);
        assert_eq!(real.phase, demo.phase, "{real:?} {demo:?}");
        assert_eq!(code(&real), code(&demo));
        code(&real)
    }

    #[tokio::test]
    async fn the_demo_host_refuses_the_addresses_the_daemon_refuses() {
        let hosts = Hosts::open();
        let refused = Some(v1::IssueCode::InvalidArgument as i32);
        let addresses = [
            ("localhost", "http://localhost:11434", refused),
            ("lan", "http://192.168.1.20:8000", refused),
            ("named", "http://gpu.example", refused),
            ("four", "http://127.0.0.1:11434/v1", None),
            ("six", "http://[::1]:8000", None),
            ("tls", USABLE, None),
        ];
        for (id, address, expected) in addresses {
            assert_eq!(
                hosts.add(endpoint(id, address)).await,
                expected,
                "{address}"
            );
        }

        let moved = endpoint("tls", "http://localhost:11434");
        assert_eq!(hosts.update(moved).await, refused);
        let renamed = v1::AccountSource {
            label: "Renamed".into(),
            ..endpoint("tls", USABLE)
        };
        assert_eq!(hosts.update(renamed).await, None);
    }
}
