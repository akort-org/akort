//! The daemon's checks on an account source's address and on what an update may change.

use akort_accounts::endpoint_uri::local_v1_uri;

use crate::v1::AccountSourceKind::{Cliproxy, Custom};
use crate::{Rejection, issue, v1};

fn is(source: &v1::AccountSource, kind: v1::AccountSourceKind) -> bool {
    source.kind == Some(kind as i32)
}

/// The daemon's `ensure_usable_address`: a new or changed local endpoint must be one that can route.
pub(crate) fn admit_address(
    source: &v1::AccountSource,
    current: Option<&v1::AccountSource>,
) -> Result<(), Rejection> {
    let unchanged = current.is_some_and(|current| current.base_url == source.base_url);
    if source.harness_key != "local_v1" || !is(source, Custom) || unchanged {
        return Ok(());
    }
    let address = source.base_url.as_deref().unwrap_or_default();
    match local_v1_uri(address, "models") {
        Ok(_) => Ok(()),
        Err(_) => Err(issue(v1::IssueCode::InvalidArgument)),
    }
}

/// The daemon's `ensure_not_mirror_identity`: `legacy:<id>` belongs to the row a `--route-endpoint` flag makes.
pub(crate) fn admit_identity(source: &v1::AccountSource) -> Result<(), Rejection> {
    let mirrors = source.r#ref.as_ref().is_some_and(|named| {
        !named.id.is_empty() && source.upstream_identity == format!("legacy:{}", named.id)
    });
    match source.harness_key == "local_v1" && mirrors {
        true => Err(issue(v1::IssueCode::InvalidArgument)),
        false => Ok(()),
    }
}

/// An update keeps the source's kind and a CLIProxy base, and only moves a local endpoint to a usable address.
pub(crate) fn admit_update(
    wanted: &v1::AccountSource,
    current: &v1::AccountSource,
) -> Result<(), Rejection> {
    let moves_proxy = is(wanted, Cliproxy) && wanted.base_url != current.base_url;
    if wanted.kind != current.kind || moves_proxy {
        return Err(issue(v1::IssueCode::InvalidArgument));
    }
    admit_address(wanted, Some(current))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use akort_daemon::{Actor, AkortDaemon, DaemonConfig};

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
                .with_account_providers(akort_daemon::harness::providers::account_port());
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

    const REFUSED: Option<i32> = Some(v1::IssueCode::InvalidArgument as i32);

    #[tokio::test]
    async fn the_demo_host_refuses_the_addresses_the_daemon_refuses() {
        let hosts = Hosts::open();
        let refused = REFUSED;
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

    #[tokio::test]
    async fn the_demo_host_refuses_the_identity_of_a_flags_own_row() {
        let hosts = Hosts::open();
        for (id, identity, expected) in [
            ("gpu", "legacy:gpu", REFUSED),
            ("other", "legacy:gpu", None),
            ("", "legacy:", None),
        ] {
            let source = v1::AccountSource {
                upstream_identity: identity.into(),
                ..endpoint(id, USABLE)
            };
            assert_eq!(hosts.add(source).await, expected, "{id:?} {identity}");
        }
    }
}
