use std::path::Path;
use std::sync::Arc;

use akort_daemon_updater::updater::activate;
use akort_daemon_updater::updater::control::test_support::*;
use akort_daemon_updater::updater::control::*;
use akort_daemon_updater::updater::stage::UPDATES_DIR_NAME;
use akort_proto::v1;
use akort_proto::v1::IssueCode;
use rusqlite::Connection;

use crate::clock::ManualClock;
use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::error::{DaemonError, Rejection, issue};
use crate::fixture::at;
use crate::storage::{self, Accepted, DATABASE_FILE};

fn open(dir: &TempDir) -> Arc<AkortDaemon> {
    crate::domain_tests::open(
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
async fn updater_rpcs_are_wired_and_fail_closed_without_stubs() {
    let dir = TempDir::new("wired");
    let daemon = open(&dir);
    let owner = Actor::owner();
    let target = v1::Target {
        environment_id: daemon.environment_id().to_owned(),
        ..Default::default()
    };

    // Explicitly bind an empty verifying key so F430 provisioning never breaks this test.
    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(String::new()),
            ..Default::default()
        },
    );

    let status = daemon
        .read_update_status(
            &owner,
            v1::GetUpdateStatusRequest {
                target: Some(target.clone()),
            },
        )
        .await
        .expect("owner GetUpdateStatus");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));

    let meta = || cmd_meta(&owner, target.clone());
    // CheckForUpdate fails closed on unprovisioned release key (GateBlocked, never Unsupported).
    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: meta(),
                manifest_url: None,
            },
        )
        .await
        .expect("CheckForUpdate receipt");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        check.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );

    // SetUpdatePolicy rejects non-HTTPS manifest URLs and accepts valid HTTPS policy.
    let bad_policy = daemon
        .submit(
            &owner,
            v1::SetUpdatePolicyRequest {
                meta: meta(),
                policy: Some(v1::UpdatePolicy {
                    manifest_url: Some("http://insecure.example/manifest.json".into()),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("bad policy receipt");
    assert_eq!(
        bad_policy.issue.and_then(|i| i.code),
        Some(v1::IssueCode::InvalidArgument as i32)
    );

    let good_policy = daemon
        .submit(
            &owner,
            v1::SetUpdatePolicyRequest {
                meta: meta(),
                policy: Some(v1::UpdatePolicy {
                    auto_check: true,
                    auto_stage: false,
                    channel: Some(v1::UpdateChannel::Stable as i32),
                    drain_grace_secs: 90,
                    manifest_url: Some("https://releases.akort.dev/release-manifest.json".into()),
                }),
            },
        )
        .await
        .expect("good policy receipt");
    assert_eq!(good_policy.phase, Some(v1::ReceiptPhase::Completed as i32));

    let cancel = daemon
        .submit(
            &owner,
            v1::CancelUpdateRequest {
                meta: meta(),
                version: None,
            },
        )
        .await
        .expect("CancelUpdate receipt");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));

    daemon.shutdown();
}

async fn seed_state(daemon: &AkortDaemon, state: PersistedUpdateState) {
    daemon
        .host(move |tx| write_persisted_state(tx.sql, &state))
        .await
        .expect("host")
        .expect("seed");
}

#[tokio::test]
async fn an_activation_outcome_clears_the_pending_activation() {
    let dir = TempDir::new("outcome");
    let daemon = open(&dir);
    seed_state(&daemon, draining_state("upd-1")).await;
    let recorded = daemon
        .host(|tx| {
            Ok((
                record_daemon_activation_outcome(
                    tx.sql,
                    "upd-other",
                    DaemonActivationOutcome::Failed,
                    None,
                ),
                record_daemon_activation_outcome(
                    tx.sql,
                    "upd-1",
                    DaemonActivationOutcome::RolledBack,
                    Some("candidate preflight failed"),
                ),
            ))
        })
        .await
        .expect("host")
        .expect("accepted");
    assert!(
        !recorded.0.expect("other"),
        "another update's outcome is ignored"
    );
    assert!(recorded.1.expect("own"));
    let status = daemon
        .read_update_status(&Actor::owner(), v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(status.phase, Some(v1::UpdatePhase::RolledBack as i32));
    assert_eq!(status.active_update_id, None);
    assert_eq!(status.pending_target, None);
    assert_eq!(
        status.last_error.as_deref(),
        Some("candidate preflight failed")
    );
    daemon.shutdown();
}

#[tokio::test]
async fn cancel_refuses_to_clear_a_locked_activation() {
    let dir = TempDir::new("cancel-locked");
    let daemon = open(&dir);
    let owner = Actor::owner();
    let target = v1::Target {
        environment_id: daemon.environment_id().to_owned(),
        ..Default::default()
    };
    seed_state(&daemon, draining_state("upd-1")).await;
    let guard = activate::acquire_update_lock(
        daemon.state_dir(),
        activate::UpdateLockState {
            schema_version: activate::UPDATE_LOCK_SCHEMA_VERSION,
            update_id: "upd-1".into(),
            from_version: "1.0.0".into(),
            to_version: "9.0.0".into(),
            pid: std::process::id(),
            started_at_ms: 1,
            activation_committed: false,
            phase: activate::UpdateLockPhase::Draining,
            preflight_pid: None,
            pre_update_db_path: dir.0.join(activate::PRE_UPDATE_DB_FILE),
            pre_update_db_sha256: None,
            pre_update_schema_version: None,
            current_binary_path: dir.0.join("akortd"),
            prev_binary_path: dir.0.join("akortd.prev"),
            candidate_binary_path: dir.0.join("artifact.bin"),
            binary_swapped: false,
            prev_binary_sha256: None,
            db_restored: false,
            binary_restored: false,
            handoff_path: dir.0.join(activate::UPDATE_RESUME_HANDOFF_FILE),
            handoff_sha256: None,
            last_error: None,
        },
    )
    .expect("update lock");
    let cancel = |owner: &Actor| v1::CancelUpdateRequest {
        meta: cmd_meta(owner, target.clone()),
        version: None,
    };
    let refused = daemon
        .submit(&owner, cancel(&owner))
        .await
        .expect("receipt");
    assert_eq!(
        refused.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );
    guard.clear().expect("clear");
    let cancelled = daemon
        .submit(&owner, cancel(&owner))
        .await
        .expect("receipt");
    assert_eq!(cancelled.phase, Some(v1::ReceiptPhase::Completed as i32));
    daemon.shutdown();
}

#[tokio::test]
async fn auto_check_runs_only_when_enabled_provisioned_due_and_idle() {
    use base64::Engine as _;
    let dir = TempDir::new("auto-check");
    let daemon = open(&dir);
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        ed25519_dalek::SigningKey::from_bytes(&[7; 32])
            .verifying_key()
            .as_bytes(),
    );
    let due = |interval: u64, now_ms: i64| {
        let state_dir = daemon.state_dir().to_path_buf();
        let db = crate::internal::store(&daemon).path.clone();
        let conn = Connection::open(db).expect("open");
        should_run_auto_check(&state_dir, &conn, interval, now_ms).expect("due")
    };
    let _unprovisioned = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(String::new()),
            ..Default::default()
        },
    );
    assert!(!due(60, 1_000_000), "no verifying key, no check");
    let _provisioned = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(key),
            ..Default::default()
        },
    );
    assert!(due(60, 1_000_000));
    assert!(!due(0, 1_000_000), "a zero interval disables checks");
    seed_state(
        &daemon,
        PersistedUpdateState {
            last_checked_at_ms: Some(1_000_000),
            ..Default::default()
        },
    )
    .await;
    assert!(!due(60, 1_030_000), "not due yet");
    assert!(due(60, 1_060_000));
    seed_state(&daemon, draining_state("upd-1")).await;
    assert!(!due(60, i64::MAX), "never while an update is in flight");
    let mut off = PersistedUpdateState::default();
    off.policy.auto_check = false;
    seed_state(&daemon, off).await;
    assert!(!due(60, i64::MAX), "policy opt-out");
    daemon.shutdown();
}

async fn persisted(daemon: &AkortDaemon) -> PersistedUpdateState {
    crate::internal::store(daemon)
        .read_sql(read_persisted_state)
        .await
        .expect("state")
}

fn check_request(request_id: &str) -> v1::CheckForUpdateRequest {
    v1::CheckForUpdateRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: request_id.into(),
            ..Default::default()
        }),
        manifest_url: None,
    }
}

async fn decide_up_to_date(daemon: &AkortDaemon, request_id: &str) -> Result<Accepted, Rejection> {
    let request = check_request(request_id);
    let state_dir = daemon.state_dir().to_path_buf();
    daemon
        .host(move |tx| {
            check_for_update(
                tx,
                &request,
                AdmittedUpdateOp(AdmittedUpdateOpKind::CheckUpToDate { state_dir }),
            )
        })
        .await
        .expect("host")
}

#[tokio::test]
async fn a_check_never_overwrites_an_in_flight_update_phase() {
    let dir = TempDir::new("check-busy");
    let daemon = open(&dir);
    seed_state(&daemon, draining_state("upd-1")).await;
    decide_up_to_date(&daemon, "manual-1")
        .await
        .expect("a check while draining still records the check");
    let state = persisted(&daemon).await;
    assert_eq!(state.phase, v1::UpdatePhase::Draining as i32);
    assert_eq!(state.active_update_id.as_deref(), Some("upd-1"));
    assert!(state.pending_daemon_activation.is_some());
    assert!(state.last_checked_at_ms.is_some());
    daemon.shutdown();
}

#[tokio::test]
async fn an_auto_check_commit_rechecks_the_policy_disabled_mid_fetch() {
    let dir = TempDir::new("auto-check-race");
    let daemon = open(&dir);
    let mut off = PersistedUpdateState::default();
    off.policy.auto_check = false;
    seed_state(&daemon, off).await;
    {
        let _mark = AutoCheckMark::new(daemon.state_dir(), "auto-1");
        assert!(decide_up_to_date(&daemon, "auto-1").await.is_err());
    }
    let state = persisted(&daemon).await;
    assert_eq!(state.revision, 0, "the refused auto-check wrote nothing");
    assert!(state.last_checked_at_ms.is_none());
    assert!(
        decide_up_to_date(&daemon, "auto-1").await.is_ok(),
        "an unmarked (owner) check of the same shape still commits"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn cancelling_another_version_keeps_the_active_daemon_update() {
    let dir = TempDir::new("cancel-other");
    let daemon = open(&dir);
    let owner = Actor::owner();
    let target = v1::Target {
        environment_id: daemon.environment_id().to_owned(),
        ..Default::default()
    };
    let mut state = draining_state("upd-1");
    state.staged = Some(candidate("9.0.0"));
    state.available = Some(candidate("9.1.0"));
    seed_state(&daemon, state).await;
    let before = persisted(&daemon).await.cancel_epoch;
    let cancelled = daemon
        .submit(
            &owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&owner, target.clone()),
                version: Some("9.1.0".into()),
            },
        )
        .await
        .expect("receipt");
    assert_eq!(cancelled.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(daemon.state_dir()).await;
    let after = persisted(&daemon).await;
    assert!(after.available.is_none());
    assert_eq!(after.phase, v1::UpdatePhase::Draining as i32);
    assert_eq!(after.active_update_id.as_deref(), Some("upd-1"));
    assert!(after.pending_daemon_activation.is_some());
    assert_eq!(
        after.staged.as_ref().map(|c| c.version.as_str()),
        Some("9.0.0")
    );
    assert_eq!(after.cancel_epoch, before, "the activation's epoch is kept");
    assert!(activation_still_current(&after, "upd-1", before));

    let _claim = ActivationClaim::reserve(daemon.state_dir(), "upd-1").expect("claim");
    let refused = daemon
        .submit(
            &owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&owner, target),
                version: Some("9.0.0".into()),
            },
        )
        .await
        .expect("receipt");
    assert_eq!(
        refused.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32),
        "a claimed activation cannot be cancelled"
    );
    daemon.shutdown();
}

fn claim_files(state_dir: &Path) -> usize {
    std::fs::read_dir(state_dir.join(UPDATES_DIR_NAME))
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

#[tokio::test]
async fn a_claim_that_fails_verification_is_not_recorded_consumed() {
    let dir = TempDir::new("consume-fail");
    let daemon = open(&dir);
    seed_state(
        &daemon,
        PersistedUpdateState {
            pending_desktop_handoff: Some(handoff_record("upd-d")),
            ..Default::default()
        },
    )
    .await;
    claim_desktop_handoff_with(daemon.state_dir(), &test_verify_options())
        .await
        .expect_err("an unverifiable handoff is never claimed");
    let state_dir = daemon.state_dir().to_path_buf();
    assert!(
        read_consumed_handoff_ids_locked(&state_dir)
            .expect("consumed")
            .is_empty()
    );
    assert_eq!(claim_files(&state_dir), 0);
    let _lock = acquire_desktop_handoff_lock(&state_dir).expect("lock");
    let db = state_dir.join(DATABASE_FILE);
    assert_eq!(
        recover_pending_desktop_handoff_locked(&state_dir, &db).expect("recover"),
        ReconciledHandoff::Pending("upd-d".into())
    );
    assert!(
        desktop_handoff_path(&state_dir).exists(),
        "the handoff is re-offered"
    );
    drop(_lock);
    daemon.shutdown();
}

#[tokio::test]
async fn corrupt_committed_state_fails_closed_without_consuming_the_handoff() {
    let dir = TempDir::new("corrupt-state");
    let daemon = open(&dir);
    daemon
        .host(|tx| {
            storage::set_meta(tx.sql, UPDATER_STATE_META_KEY, "{not json")
                .map_err(|_| issue(IssueCode::GateBlocked))
        })
        .await
        .expect("host")
        .expect("corrupt state");
    let handoff = plant_handoff(daemon.state_dir(), "upd-c");

    read_desktop_handoff_with(daemon.state_dir(), &test_verify_options())
        .await
        .expect_err("corrupt state fails the read closed");
    claim_desktop_handoff_with(daemon.state_dir(), &test_verify_options())
        .await
        .expect_err("corrupt state fails the claim closed");
    complete_desktop_handoff_if_installed(daemon.state_dir(), "9.0.0")
        .await
        .expect_err("corrupt state fails install recovery closed");
    assert!(handoff.exists(), "a fail-closed claim never moves the file");
    assert_eq!(claim_files(daemon.state_dir()), 0);
    assert!(
        read_consumed_handoff_ids_locked(daemon.state_dir())
            .expect("consumed")
            .is_empty()
    );
    daemon.shutdown();
}

#[tokio::test]
async fn a_corrupt_consumed_marker_fails_closed() {
    let dir = TempDir::new("corrupt-consumed");
    let daemon = open(&dir);
    seed_state(
        &daemon,
        PersistedUpdateState {
            pending_desktop_handoff: Some(handoff_record("upd-k")),
            ..Default::default()
        },
    )
    .await;
    let handoff = plant_handoff(daemon.state_dir(), "upd-k");
    let consumed = daemon
        .state_dir()
        .join(UPDATES_DIR_NAME)
        .join(DESKTOP_HANDOFF_CONSUMED_FILE);
    std::fs::write(&consumed, b"not-a-json-list").expect("corrupt consumed");

    assert!(matches!(
        read_desktop_handoff_with(daemon.state_dir(), &test_verify_options()).await,
        Err(DaemonError::QuarantineRejected(_))
    ));
    assert!(matches!(
        claim_desktop_handoff_with(daemon.state_dir(), &test_verify_options()).await,
        Err(DaemonError::QuarantineRejected(_))
    ));
    assert!(handoff.exists());
    assert_eq!(claim_files(daemon.state_dir()), 0);
    assert_eq!(
        std::fs::read(&consumed).expect("consumed"),
        b"not-a-json-list"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn a_failure_marker_reports_failed_and_is_cleared_once_settled() {
    let dir = TempDir::new("failed-marker");
    let daemon = open(&dir);
    seed_state(
        &daemon,
        PersistedUpdateState {
            pending_desktop_handoff: Some(handoff_record("upd-f")),
            ..Default::default()
        },
    )
    .await;
    let state_dir = daemon.state_dir().to_path_buf();
    let handoff = plant_handoff(&state_dir, "upd-f");
    let failed = state_dir
        .join(UPDATES_DIR_NAME)
        .join(DESKTOP_HANDOFF_FAILED_FILE);
    std::fs::write(&failed, failure_marker("upd-f", "disk full")).expect("failure marker");
    let db = state_dir.join(DATABASE_FILE);
    {
        let _lock = acquire_desktop_handoff_lock(&state_dir).expect("lock");
        assert_eq!(
            recover_pending_desktop_handoff_locked(&state_dir, &db).expect("recover"),
            ReconciledHandoff::Failed {
                update_id: "upd-f".into(),
                error: "disk full".into(),
            }
        );
    }
    assert!(!handoff.exists(), "a failed handoff is never re-offered");
    seed_state(&daemon, PersistedUpdateState::default()).await;
    {
        let _lock = acquire_desktop_handoff_lock(&state_dir).expect("lock");
        assert_eq!(
            recover_pending_desktop_handoff_locked(&state_dir, &db).expect("recover"),
            ReconciledHandoff::NoPending
        );
    }
    assert!(!failed.exists(), "a settled failure marker is swept");
    daemon.shutdown();
}
