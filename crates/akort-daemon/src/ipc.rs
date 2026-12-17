use akort_proto::v1;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::{DaemonError, unsupported};
use crate::storage::{Decision, Tx};

/// Bridge-token RPCs intentionally left unimplemented until `w4c-ipc-transport` lands.
pub const PENDING_RPCS: &[&str] = &["MintBridgeToken", "RevokeBridgeToken"];
pub const BRIDGE_TOKEN_FILE: &str = "bridge.token";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEndpoint {
    #[cfg(unix)]
    UnixSocket(std::path::PathBuf),
    #[cfg(windows)]
    NamedPipe(String),
    #[cfg(not(any(unix, windows)))]
    Unsupported,
}

pub fn default_local_endpoint(state_dir: &std::path::Path) -> LocalEndpoint {
    #[cfg(unix)]
    {
        LocalEndpoint::UnixSocket(state_dir.join(crate::daemon::UNIX_SOCKET_FILE))
    }
    #[cfg(windows)]
    {
        let _ = state_dir;
        LocalEndpoint::NamedPipe(r"\\.\pipe\akortd-owner".to_owned())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = state_dir;
        LocalEndpoint::Unsupported
    }
}

pub fn bridge_token_path(state_dir: &std::path::Path) -> std::path::PathBuf {
    state_dir.join(BRIDGE_TOKEN_FILE)
}

pub async fn mint_bridge_token(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::MintBridgeTokenRequest,
) -> Result<v1::MintBridgeTokenResponse, DaemonError> {
    Err(DaemonError::Unsupported("MintBridgeToken".into()))
}

pub(crate) struct AdmittedBridgeOp;

pub(crate) async fn admit_revoke_bridge_token(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::RevokeBridgeTokenRequest,
) -> AdmittedBridgeOp {
    AdmittedBridgeOp
}

pub(crate) fn revoke_bridge_token(
    _tx: &mut Tx,
    _request: &v1::RevokeBridgeTokenRequest,
    _admitted: AdmittedBridgeOp,
) -> Decision {
    Err(unsupported())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::clock::ManualClock;
    use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
    use crate::fixture::at;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("akort-ipc-bridge-{label}-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open(dir: &TempDir) -> Arc<AkortDaemon> {
        AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_clock(Arc::new(ManualClock::new(at(10, 50)))),
        )
        .expect("open daemon")
    }

    fn cmd_meta(actor: &Actor, target: v1::Target) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(target),
            expected_revision: 0,
            device_id: actor.device.clone(),
        })
    }

    #[tokio::test]
    async fn bridge_token_rpcs_are_pending_stubs() {
        let dir = TempDir::new("stubs");
        let daemon = open(&dir);
        let owner = Actor::owner();
        let target = v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            ..Default::default()
        };
        assert_eq!(PENDING_RPCS, &["MintBridgeToken", "RevokeBridgeToken"]);
        assert_eq!(
            daemon
                .mint_bridge_token(
                    &owner,
                    v1::MintBridgeTokenRequest {
                        meta: cmd_meta(&owner, target.clone()),
                        profile_id: "default".into(),
                        ttl_secs: None,
                    },
                )
                .await
                .expect_err("owner MintBridgeToken stub")
                .code(),
            tonic::Code::Unimplemented
        );
        let receipt = daemon
            .submit(
                &owner,
                v1::RevokeBridgeTokenRequest {
                    meta: cmd_meta(&owner, target),
                    token_id: "tok-1".into(),
                },
            )
            .await
            .expect("RevokeBridgeToken receipt");
        assert_eq!(
            receipt.phase,
            Some(v1::ReceiptPhase::Rejected as i32),
            "{receipt:?}"
        );
        assert_eq!(
            receipt.issue.and_then(|issue| issue.code),
            Some(v1::IssueCode::Unsupported as i32)
        );
        daemon.shutdown();
    }
}
