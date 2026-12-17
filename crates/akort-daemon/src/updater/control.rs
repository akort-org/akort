use akort_proto::v1;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::{DaemonError, unsupported};
use crate::storage::{Decision, Tx};

/// Updater RPCs intentionally left unimplemented until `w4c-updater-download` lands.
pub const PENDING_RPCS: &[&str] = &[
    "GetUpdateStatus",
    "CheckForUpdate",
    "StageUpdate",
    "ApplyUpdate",
    "CancelUpdate",
    "SetUpdatePolicy",
];

pub(crate) struct AdmittedUpdateOp;

pub async fn get_update_status(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::GetUpdateStatusRequest,
) -> Result<v1::UpdateStatus, DaemonError> {
    Err(DaemonError::Unsupported("GetUpdateStatus".into()))
}

pub(crate) async fn admit_check_for_update(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::CheckForUpdateRequest,
) -> AdmittedUpdateOp {
    AdmittedUpdateOp
}

pub(crate) fn check_for_update(
    _tx: &mut Tx,
    _request: &v1::CheckForUpdateRequest,
    _admitted: AdmittedUpdateOp,
) -> Decision {
    Err(unsupported())
}

pub(crate) async fn admit_stage_update(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::StageUpdateRequest,
) -> AdmittedUpdateOp {
    AdmittedUpdateOp
}

pub(crate) fn stage_update(
    _tx: &mut Tx,
    _request: &v1::StageUpdateRequest,
    _admitted: AdmittedUpdateOp,
) -> Decision {
    Err(unsupported())
}

pub(crate) async fn admit_apply_update(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::ApplyUpdateRequest,
) -> AdmittedUpdateOp {
    AdmittedUpdateOp
}

pub(crate) fn apply_update(
    _tx: &mut Tx,
    _request: &v1::ApplyUpdateRequest,
    _admitted: AdmittedUpdateOp,
) -> Decision {
    Err(unsupported())
}

pub(crate) async fn admit_cancel_update(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::CancelUpdateRequest,
) -> AdmittedUpdateOp {
    AdmittedUpdateOp
}

pub(crate) fn cancel_update(
    _tx: &mut Tx,
    _request: &v1::CancelUpdateRequest,
    _admitted: AdmittedUpdateOp,
) -> Decision {
    Err(unsupported())
}

pub(crate) async fn admit_set_update_policy(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::SetUpdatePolicyRequest,
) -> AdmittedUpdateOp {
    AdmittedUpdateOp
}

pub(crate) fn set_update_policy(
    _tx: &mut Tx,
    _request: &v1::SetUpdatePolicyRequest,
    _admitted: AdmittedUpdateOp,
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
            let path = std::env::temp_dir().join(format!(
                "akort-updater-control-{label}-{}",
                uuid::Uuid::now_v7()
            ));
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
            DaemonConfig::new(&dir.0).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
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
    async fn updater_rpcs_are_pending_stubs() {
        let dir = TempDir::new("stubs");
        let daemon = open(&dir);
        let owner = Actor::owner();
        let target = v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            ..Default::default()
        };
        assert_eq!(
            PENDING_RPCS,
            &[
                "GetUpdateStatus",
                "CheckForUpdate",
                "StageUpdate",
                "ApplyUpdate",
                "CancelUpdate",
                "SetUpdatePolicy",
            ]
        );
        assert_eq!(
            daemon
                .read_update_status(
                    &owner,
                    v1::GetUpdateStatusRequest {
                        target: Some(target.clone()),
                    },
                )
                .await
                .expect_err("owner GetUpdateStatus stub")
                .code(),
            tonic::Code::Unimplemented
        );
        let meta = || cmd_meta(&owner, target.clone());
        let pending: Vec<(&str, v1::Receipt)> = vec![
            (
                "CheckForUpdate",
                daemon
                    .submit(
                        &owner,
                        v1::CheckForUpdateRequest {
                            meta: meta(),
                            manifest_url: None,
                        },
                    )
                    .await
                    .expect("CheckForUpdate receipt"),
            ),
            (
                "StageUpdate",
                daemon
                    .submit(
                        &owner,
                        v1::StageUpdateRequest {
                            meta: meta(),
                            version: "1.0.1".into(),
                        },
                    )
                    .await
                    .expect("StageUpdate receipt"),
            ),
            (
                "ApplyUpdate",
                daemon
                    .submit(
                        &owner,
                        v1::ApplyUpdateRequest {
                            meta: meta(),
                            version: "1.0.1".into(),
                            apply_target: None,
                            drain_mode: None,
                            grace_secs: None,
                        },
                    )
                    .await
                    .expect("ApplyUpdate receipt"),
            ),
            (
                "CancelUpdate",
                daemon
                    .submit(
                        &owner,
                        v1::CancelUpdateRequest {
                            meta: meta(),
                            version: Some("1.0.1".into()),
                        },
                    )
                    .await
                    .expect("CancelUpdate receipt"),
            ),
            (
                "SetUpdatePolicy",
                daemon
                    .submit(
                        &owner,
                        v1::SetUpdatePolicyRequest {
                            meta: meta(),
                            policy: Some(v1::UpdatePolicy::default()),
                        },
                    )
                    .await
                    .expect("SetUpdatePolicy receipt"),
            ),
        ];
        for (name, receipt) in pending {
            assert_eq!(
                receipt.phase,
                Some(v1::ReceiptPhase::Rejected as i32),
                "{name}: {receipt:?}"
            );
            assert_eq!(
                receipt.issue.and_then(|issue| issue.code),
                Some(v1::IssueCode::Unsupported as i32),
                "{name}"
            );
        }
        daemon.shutdown();
    }
}
