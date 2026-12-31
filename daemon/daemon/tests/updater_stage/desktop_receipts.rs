use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::identity::Actor;
use akort_daemon_runtime::bound::update_status::{
    settle_desktop_handoff, settle_desktop_handoff_failed,
};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_updater::updater::control::{
    DESKTOP_HANDOFF_CLAIM_PREFIX, DESKTOP_HANDOFF_CONSUMED_FILE, DESKTOP_HANDOFF_FAILED_FILE,
    DESKTOP_HANDOFF_FILE, DESKTOP_HANDOFF_LOCK_FILE, UpdaterOverrideGuard, UpdaterRuntimeOverrides,
    claim_desktop_handoff, complete_desktop_handoff_if_installed, install_runtime_overrides,
    read_desktop_handoff, wait_for_post_commit,
};
use akort_proto::v1;

use super::support::*;

const DESKTOP_VERSION: &str = "1.7.5";

struct DesktopFixture {
    daemon: Arc<AkortDaemon>,
    owner: Actor,
    _guard: UpdaterOverrideGuard,
    _server: MockUpdateServer,
    _dir: TempDir,
}

/// A daemon with `DESKTOP_VERSION` checked and staged, ready for `ApplyUpdate`.
async fn staged_desktop_fixture(label: &str, seed: u8) -> DesktopFixture {
    let dir = TempDir::new(label);
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(seed);
    let payload = format!("desktop-bundle-{label}").into_bytes();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        DESKTOP_VERSION,
        CURRENT_SCHEMA_VERSION,
        &format!("{}/akort-release.tar.gz", server.base_url),
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            activation_hook: Some(Arc::new(|_| Ok(()))),
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;
    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(format!("{}/release-manifest.json", server.base_url)),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));
    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: DESKTOP_VERSION.into(),
            },
        )
        .await
        .expect("stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));
    DesktopFixture {
        daemon,
        owner,
        _guard: guard,
        _server: server,
        _dir: dir,
    }
}

impl DesktopFixture {
    fn state_dir(&self) -> &std::path::Path {
        self.daemon.state_dir()
    }

    fn updates(&self) -> PathBuf {
        self.state_dir().join("updates")
    }

    /// Submits `ApplyUpdate` and returns its `(client_request_id, update_id)`.
    async fn apply(&self, target: v1::UpdateApplyTarget) -> (String, String) {
        let meta = cmd_meta(&self.owner, self.daemon.environment_id());
        let cid = meta.as_ref().expect("meta").client_request_id.clone();
        let apply = self
            .daemon
            .submit(
                &self.owner,
                v1::ApplyUpdateRequest {
                    meta,
                    version: DESKTOP_VERSION.into(),
                    apply_target: Some(target as i32),
                    drain_mode: None,
                    grace_secs: None,
                },
            )
            .await
            .expect("apply");
        assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
        wait_for_post_commit(self.state_dir()).await;
        (cid, apply.result.expect("update ref").id)
    }

    async fn receipt(&self, client_request_id: &str) -> v1::Receipt {
        let lookup = self
            .daemon
            .get_receipt(
                &self.owner,
                v1::ReceiptQuery {
                    environment_id: self.daemon.environment_id().to_owned(),
                    device_id: self.owner.device.clone(),
                    client_request_id: client_request_id.to_owned(),
                },
            )
            .await
            .expect("receipt lookup");
        match lookup.lookup {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
            other => panic!("no receipt for {client_request_id}: {other:?}"),
        }
    }

    async fn receipt_phase(&self, client_request_id: &str) -> Option<i32> {
        self.receipt(client_request_id).await.phase
    }

    async fn status(&self) -> v1::UpdateStatus {
        self.daemon
            .read_update_status(&self.owner, v1::GetUpdateStatusRequest::default())
            .await
            .expect("status")
    }

    fn consumed_ids(&self) -> Vec<String> {
        match std::fs::read(self.updates().join(DESKTOP_HANDOFF_CONSUMED_FILE)) {
            Ok(raw) => serde_json::from_slice(&raw).expect("consumed ids"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => panic!("read consumed: {err}"),
        }
    }

    fn claim_files(&self) -> usize {
        std::fs::read_dir(self.updates())
            .expect("updates")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(DESKTOP_HANDOFF_CLAIM_PREFIX))
            })
            .count()
    }

    fn hold_handoff_lock(&self) -> std::fs::File {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.updates().join(DESKTOP_HANDOFF_LOCK_FILE))
            .expect("open handoff lock");
        lock.lock().expect("hold handoff lock");
        lock
    }
}

#[tokio::test]
async fn desktop_claim_is_consumed_only_after_complete_and_reoffered_after_abort_or_crash() {
    let fx = staged_desktop_fixture("claim-lifecycle", 71).await;
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;

    // F655: a verified claim records nothing consumed until the swap completes.
    let claim = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim")
        .expect("pending handoff");
    assert_eq!(claim.record().update_id, update_id);
    assert!(fx.consumed_ids().is_empty());
    assert_eq!(fx.claim_files(), 1);
    assert!(
        claim_desktop_handoff(fx.state_dir())
            .await
            .expect("concurrent claim")
            .is_none(),
        "a live claim is never offered twice"
    );

    // Abort releases without consuming, so the same update is re-offered at once.
    claim.abort().await.expect("abort");
    assert!(fx.consumed_ids().is_empty());
    assert_eq!(fx.claim_files(), 0);
    let claim = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim after abort")
        .expect("re-offered after abort");
    assert_eq!(claim.record().update_id, update_id);

    // F622: a supervisor that dies mid-swap leaves a dead claim; recovery re-offers the same update.
    drop(claim);
    assert_eq!(fx.claim_files(), 1);
    assert!(fx.consumed_ids().is_empty());
    let reoffered = read_desktop_handoff(fx.state_dir())
        .await
        .expect("read after crash")
        .expect("re-offered after crash");
    assert_eq!(reoffered.update_id, update_id);
    assert_eq!(fx.claim_files(), 0, "the dead claim is swept");
    assert!(fx.updates().join(DESKTOP_HANDOFF_FILE).exists());

    let completed = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim after crash")
        .expect("handoff")
        .complete()
        .await
        .expect("complete");
    assert_eq!(completed.update_id, update_id);
    assert_eq!(fx.consumed_ids(), std::slice::from_ref(&update_id));
    assert_eq!(fx.claim_files(), 0);
    assert!(
        read_desktop_handoff(fx.state_dir())
            .await
            .expect("read after complete")
            .is_none()
    );

    // F654: the out-of-process completion settles via status alone.
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Accepted as i32)
    );
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(status.active_update_id.is_none());
    let receipt = fx.receipt(&cid).await;
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(receipt.result.expect("update ref").id, update_id);
    fx.daemon.shutdown();
}

#[tokio::test]
async fn a_desktop_that_swapped_before_crashing_recovers_by_installed_version() {
    let fx = staged_desktop_fixture("installed-recovery", 72).await;
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;

    // The supervisor swapped the binary on disk, then crashed before `complete`.
    drop(
        claim_desktop_handoff(fx.state_dir())
            .await
            .expect("claim")
            .expect("handoff"),
    );
    assert!(
        complete_desktop_handoff_if_installed(fx.state_dir(), "1.0.0")
            .await
            .expect("old version")
            .is_none(),
        "a desktop still on the old version must retry the swap"
    );
    assert!(fx.consumed_ids().is_empty());
    assert_eq!(
        complete_desktop_handoff_if_installed(fx.state_dir(), DESKTOP_VERSION)
            .await
            .expect("installed version"),
        Some(update_id.clone())
    );
    assert_eq!(fx.consumed_ids(), std::slice::from_ref(&update_id));
    assert!(!fx.updates().join(DESKTOP_HANDOFF_FILE).exists());
    assert_eq!(fx.claim_files(), 0);
    assert!(
        claim_desktop_handoff(fx.state_dir())
            .await
            .expect("claim after recovery")
            .is_none()
    );
    assert!(
        complete_desktop_handoff_if_installed(fx.state_dir(), DESKTOP_VERSION)
            .await
            .expect("idempotent")
            .is_none()
    );

    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Completed as i32)
    );
    fx.daemon.shutdown();
}

#[tokio::test]
async fn desktop_apply_receipts_settle_on_completion_failure_and_supersede() {
    let fx = staged_desktop_fixture("receipt-settle", 73).await;

    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Accepted as i32)
    );
    assert!(
        settle_desktop_handoff(&fx.daemon, &update_id)
            .await
            .expect("settle")
    );
    let receipt = fx.receipt(&cid).await;
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(receipt.result.expect("update ref").id, update_id);

    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    assert!(
        settle_desktop_handoff_failed(&fx.daemon, &update_id, "swap refused")
            .await
            .expect("settle failed")
    );
    let receipt = fx.receipt(&cid).await;
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Failed as i32));
    assert_eq!(
        receipt.issue.and_then(|issue| issue.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Failed as i32));
    assert_eq!(status.last_error.as_deref(), Some("swap refused"));
    assert!(status.active_update_id.is_none());

    // An out-of-process supervisor failure settles through status alone.
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim")
        .expect("handoff")
        .fail("bundle rename failed")
        .await
        .expect("fail claim");
    let failed_marker = fx.updates().join(DESKTOP_HANDOFF_FAILED_FILE);
    assert!(failed_marker.exists());
    assert!(fx.consumed_ids().is_empty());
    assert!(
        claim_desktop_handoff(fx.state_dir())
            .await
            .expect("claim after failure")
            .is_none(),
        "a failed handoff is never re-offered"
    );
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Failed as i32));
    assert_eq!(status.last_error.as_deref(), Some("bundle rename failed"));
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Failed as i32)
    );
    assert!(
        !settle_desktop_handoff(&fx.daemon, &update_id)
            .await
            .expect("late settle"),
        "a failed apply never settles as completed"
    );
    fx.status().await;
    assert!(!failed_marker.exists(), "the settled marker is swept");

    // A newer desktop apply supersedes the earlier one's receipt.
    let (superseded_cid, _) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    let (desktop_cid, _) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    assert_eq!(
        fx.receipt_phase(&superseded_cid).await,
        Some(v1::ReceiptPhase::Failed as i32)
    );
    assert_eq!(
        fx.receipt_phase(&desktop_cid).await,
        Some(v1::ReceiptPhase::Accepted as i32)
    );

    // A daemon apply drops the pending desktop handoff and fails its receipt.
    fx.apply(v1::UpdateApplyTarget::Daemon).await;
    assert_eq!(
        fx.receipt_phase(&desktop_cid).await,
        Some(v1::ReceiptPhase::Failed as i32)
    );
    fx.daemon.shutdown();
}

#[tokio::test]
async fn cancelling_a_desktop_apply_fails_its_receipt() {
    let fx = staged_desktop_fixture("receipt-cancel", 74).await;
    let (cid, _) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    let cancel = fx
        .daemon
        .submit(
            &fx.owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&fx.owner, fx.daemon.environment_id()),
                version: None,
            },
        )
        .await
        .expect("cancel");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(fx.state_dir()).await;
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Failed as i32)
    );
    assert!(!fx.updates().join(DESKTOP_HANDOFF_FILE).exists());
    fx.daemon.shutdown();
}

#[tokio::test]
async fn a_publish_failure_clears_once_recovery_materializes_the_handoff() {
    let fx = staged_desktop_fixture("publish-error", 75).await;
    // A directory squatting on the handoff path makes the post-commit publish fail.
    let handoff_path = fx.updates().join(DESKTOP_HANDOFF_FILE);
    std::fs::create_dir(&handoff_path).expect("squat handoff path");
    let (_, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;

    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|err| err.contains("desktop handoff publish failed")),
        "publish failure is surfaced: {:?}",
        status.last_error
    );

    std::fs::remove_dir(&handoff_path).expect("clear squatter");
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert_eq!(status.active_update_id.as_deref(), Some(update_id.as_str()));
    assert_eq!(
        status.last_error, None,
        "recovery made the publish failure obsolete"
    );
    assert!(handoff_path.is_file(), "recovery materialized the handoff");
    fx.daemon.shutdown();
}

#[tokio::test]
async fn update_status_alone_reconciles_stale_handoff_state() {
    let fx = staged_desktop_fixture("status-reconcile", 76).await;
    let handoff_path = fx.updates().join(DESKTOP_HANDOFF_FILE);
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    let record = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim")
        .expect("handoff")
        .complete()
        .await
        .expect("complete");
    assert_eq!(record.update_id, update_id);

    // (c) A stale copy reappearing after completion is removed while status settles the apply.
    std::fs::write(&handoff_path, serde_json::to_vec(&record).expect("json")).expect("plant");
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(!handoff_path.exists());
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Completed as i32)
    );

    // (a) A stale handoff with nothing pending.
    std::fs::write(&handoff_path, serde_json::to_vec(&record).expect("json")).expect("plant");
    fx.status().await;
    assert!(!handoff_path.exists());

    // (b) A dead claim left by a crashed supervisor.
    let orphan = fx
        .updates()
        .join(format!("{DESKTOP_HANDOFF_CLAIM_PREFIX}orphan"));
    std::fs::write(&orphan, serde_json::to_vec(&record).expect("json")).expect("plant claim");
    fx.status().await;
    assert!(!orphan.exists());

    // (d) Nothing is touched while another process holds the handoff lock.
    std::fs::write(&handoff_path, serde_json::to_vec(&record).expect("json")).expect("plant");
    let lock = fx.hold_handoff_lock();
    let status = tokio::time::timeout(Duration::from_millis(250), fx.status())
        .await
        .expect("status never waits on the handoff lock");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(handoff_path.exists());
    lock.unlock().expect("release handoff lock");
    drop(lock);
    fx.status().await;
    assert!(!handoff_path.exists());
    fx.daemon.shutdown();
}

#[tokio::test]
async fn cancelling_another_version_keeps_the_pending_desktop_handoff() {
    let fx = staged_desktop_fixture("cancel-other-version", 77).await;
    let (signing_key, _) = test_keypair(77);
    let newer = b"desktop-bundle-newer".to_vec();
    *fx._server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.8.0",
        CURRENT_SCHEMA_VERSION,
        &format!("{}/akort-release.tar.gz", fx._server.base_url),
        &sha256_hex(&newer),
        newer.len() as u64,
    );
    let check = fx
        .daemon
        .submit(
            &fx.owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&fx.owner, fx.daemon.environment_id()),
                manifest_url: Some(format!("{}/release-manifest.json", fx._server.base_url)),
            },
        )
        .await
        .expect("check newer");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    let status = fx.status().await;
    assert_eq!(
        status.available.as_ref().map(|c| c.version.as_str()),
        Some("1.8.0")
    );
    assert_eq!(
        status.staged.as_ref().map(|c| c.version.as_str()),
        Some(DESKTOP_VERSION)
    );

    let cancel = fx
        .daemon
        .submit(
            &fx.owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&fx.owner, fx.daemon.environment_id()),
                version: Some("1.8.0".into()),
            },
        )
        .await
        .expect("cancel other version");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(fx.state_dir()).await;

    let status = fx.status().await;
    assert!(
        status.available.is_none(),
        "the cancelled version is cleared"
    );
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert_eq!(status.active_update_id.as_deref(), Some(update_id.as_str()));
    assert_eq!(
        status.pending_target,
        Some(v1::UpdateApplyTarget::DesktopOnly as i32)
    );
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Accepted as i32)
    );

    let completed = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim")
        .expect("the surviving handoff stays claimable")
        .complete()
        .await
        .expect("complete");
    assert_eq!(completed.update_id, update_id);
    assert_eq!(completed.version, DESKTOP_VERSION);
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    let receipt = fx.receipt(&cid).await;
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(receipt.result.expect("update ref").id, update_id);
    fx.daemon.shutdown();
}

#[tokio::test]
async fn cancelling_everything_removes_a_corrupt_desktop_handoff() {
    let fx = staged_desktop_fixture("cancel-corrupt", 78).await;
    let handoff_path = fx.updates().join(DESKTOP_HANDOFF_FILE);
    std::fs::write(&handoff_path, b"{not json").expect("plant corrupt handoff");
    let cancel = fx
        .daemon
        .submit(
            &fx.owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&fx.owner, fx.daemon.environment_id()),
                version: None,
            },
        )
        .await
        .expect("cancel");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(fx.state_dir()).await;
    assert!(
        !handoff_path.exists(),
        "a corrupt handoff never survives a cancel"
    );
    fx.daemon.shutdown();
}
