// SPDX-License-Identifier: AGPL-3.0-only
//! Every end of an update is one row of the activity journal, and every write of updater state is one signal.

#[path = "support/updater_host.rs"]
mod updater_host;

use std::path::Path;

use akort_daemon_kernel::storage::{
    DATABASE_FILE, checkpoint_and_snapshot_db, read_meta, set_meta,
};
use akort_daemon_runtime::bound::update_status::{
    settle_desktop_handoff, settle_desktop_handoff_failed,
};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::internal;
use akort_daemon_updater::updater::activate::{
    BootRecovery, PRE_UPDATE_DB_FILE, UPDATE_LOCK_SCHEMA_VERSION, UPDATE_RESUME_HANDOFF_FILE,
    UpdateLockPhase, UpdateLockState, acquire_update_lock, recover_interrupted_update_on_boot,
};
use akort_daemon_updater::updater::control::{
    DESKTOP_HANDOFF_SCHEMA_VERSION, DaemonActivationOutcome, DesktopHandoffRecord,
    PendingDaemonActivation, PersistedUpdateState,
};
use akort_proto::v1;
use akort_proto::v1::ActivityKind::{UpdateFailed, UpdateInstalled, UpdateRolledBack};
use rusqlite::Connection;
use updater_host::*;

const STATE_KEY: &str = "updater.state.v1";
const VERSION: &str = "2.0.0";

fn draining(update_id: &str) -> PersistedUpdateState {
    PersistedUpdateState {
        revision: 3,
        phase: v1::UpdatePhase::Draining as i32,
        active_update_id: Some(update_id.into()),
        pending_target: Some(v1::UpdateApplyTarget::Daemon as i32),
        pending_daemon_activation: Some(PendingDaemonActivation {
            update_id: update_id.into(),
            version: VERSION.into(),
            source_sha: "abc".into(),
            min_schema_version: 1,
            target: "x86_64-unknown-linux-gnu".into(),
            sha256: "00".repeat(32),
            size_bytes: 1,
            drain_mode: v1::UpdateDrainMode::WaitActiveTurns as i32,
            grace_secs: 5,
            requested_at_ms: 1,
            signed_manifest_json: String::new(),
        }),
        ..Default::default()
    }
}

fn applying(update_id: &str) -> PersistedUpdateState {
    PersistedUpdateState {
        revision: 3,
        phase: v1::UpdatePhase::Applying as i32,
        active_update_id: Some(update_id.into()),
        pending_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
        pending_desktop_handoff: Some(DesktopHandoffRecord {
            schema_version: DESKTOP_HANDOFF_SCHEMA_VERSION,
            update_id: update_id.into(),
            version: VERSION.into(),
            source_sha: "abc".into(),
            min_schema_version: 1,
            target: "x86_64-unknown-linux-gnu".into(),
            sha256: "00".repeat(32),
            size_bytes: 1,
            artifact_path: "/nonexistent/artifact.bin".into(),
            requested_at_ms: 1,
            daemon_disruption: false,
            signed_manifest_json: "{}".into(),
        }),
        ..Default::default()
    }
}

#[derive(Clone, Copy, Debug)]
enum End {
    DesktopInstalled,
    DesktopFailed,
    Daemon(DaemonActivationOutcome),
}

impl End {
    fn seed(self, update_id: &str) -> PersistedUpdateState {
        match self {
            Self::Daemon(_) => draining(update_id),
            Self::DesktopInstalled | Self::DesktopFailed => applying(update_id),
        }
    }

    async fn run(self, daemon: &AkortDaemon, update_id: &str) -> bool {
        let ended = async {
            match self {
                Self::DesktopInstalled => settle_desktop_handoff(daemon, update_id).await,
                Self::DesktopFailed => {
                    settle_desktop_handoff_failed(daemon, update_id, "swap failed").await
                }
                Self::Daemon(outcome) => {
                    let error = Some("activation error".to_owned());
                    daemon
                        .record_daemon_activation_outcome(update_id, outcome, error)
                        .await
                }
            }
        };
        within("the end of an update", ended).await.expect("ended")
    }
}

#[tokio::test]
async fn each_end_of_an_update_is_one_row_also_after_two_restarts() {
    for (end, kind) in [
        (End::DesktopInstalled, UpdateInstalled),
        (End::DesktopFailed, UpdateFailed),
        (
            End::Daemon(DaemonActivationOutcome::Completed),
            UpdateInstalled,
        ),
        (End::Daemon(DaemonActivationOutcome::Failed), UpdateFailed),
        (
            End::Daemon(DaemonActivationOutcome::RolledBack),
            UpdateRolledBack,
        ),
    ] {
        let dir = TempDir::new("ends");
        let mut daemon = open_daemon(&dir.0);
        seed(&daemon, end.seed("upd-1")).await;
        assert!(!end.run(&daemon, "upd-other").await, "{end:?}");
        assert_eq!(rows_of(&daemon), [], "{end:?}: another update");
        assert!(end.run(&daemon, "upd-1").await, "{end:?}");
        assert!(!end.run(&daemon, "upd-1").await, "{end:?} ends once");
        let row = [(kind, VERSION.to_owned())];
        assert_eq!(rows_of(&daemon), row, "{end:?}");
        for _ in 0..2 {
            daemon.shutdown();
            daemon = open_daemon(&dir.0);
            assert_eq!(rows_of(&daemon), row, "{end:?} after a restart");
        }
        daemon.shutdown();
    }
}

fn lock_state(state_dir: &Path, update_id: &str) -> UpdateLockState {
    UpdateLockState {
        schema_version: UPDATE_LOCK_SCHEMA_VERSION,
        update_id: update_id.into(),
        from_version: "1.0.0".into(),
        to_version: VERSION.into(),
        pid: std::process::id(),
        started_at_ms: 1,
        activation_committed: false,
        phase: UpdateLockPhase::Draining,
        preflight_pid: None,
        pre_update_db_path: state_dir.join(PRE_UPDATE_DB_FILE),
        pre_update_db_sha256: None,
        pre_update_schema_version: None,
        current_binary_path: state_dir.join("akortd"),
        prev_binary_path: state_dir.join("akortd.prev"),
        candidate_binary_path: state_dir.join("artifact.bin"),
        binary_swapped: false,
        prev_binary_sha256: None,
        db_restored: false,
        binary_restored: false,
        handoff_path: state_dir.join(UPDATE_RESUME_HANDOFF_FILE),
        handoff_sha256: None,
        last_error: None,
    }
}

#[tokio::test]
async fn a_rollback_before_the_store_opens_is_one_row_after_boot() {
    const UNDECODABLE: &str = r#"{"revision":"not a number"}"#;
    for is_decodable in [true, false] {
        let dir = TempDir::new("rollback-at-boot");
        let daemon = open_daemon(&dir.0);
        seed(&daemon, draining("upd-1")).await;
        if !is_decodable {
            let damage = daemon.host(|tx| {
                set_meta(tx.sql, STATE_KEY, UNDECODABLE).expect("damage the state");
                Ok(())
            });
            damage.await.expect("host").expect("damaged");
        }
        daemon.shutdown();
        drop(acquire_update_lock(&dir.0, lock_state(&dir.0, "upd-1")).expect("update lock"));

        let recovered = recover_interrupted_update_on_boot(&dir.0, "1.0.0").expect("recover");
        assert!(
            matches!(
                recovered,
                BootRecovery::RolledBack {
                    relaunch_required: false,
                    ..
                }
            ),
            "{recovered:?}"
        );
        for boot in 0..3 {
            let daemon = open_daemon(&dir.0);
            assert_eq!(
                rows_of(&daemon),
                [(UpdateRolledBack, VERSION.to_owned())],
                "decodable: {is_decodable}, boot {boot}"
            );
            daemon.shutdown();
        }
        let conn = Connection::open(dir.0.join(DATABASE_FILE)).expect("open db");
        let kept = read_meta(&conn, STATE_KEY).expect("meta");
        assert_eq!(kept.as_deref() == Some(UNDECODABLE), !is_decodable);
    }
}

#[tokio::test]
async fn every_write_of_updater_state_is_one_signal_for_the_owner() {
    let host = Host::open("signals").await;
    host.server
        .publish(&Release::new("a", VERSION), Serve::Full);
    let mut commits = internal::commits(&host.daemon);
    let mut assert_one = |what: &str| {
        let signals = signals(&mut commits);
        assert_eq!(signals.len(), 1, "{what}");
        assert_eq!(
            signals[0].audience,
            Some(v1::ActivityAudience::Owner as i32),
            "{what}"
        );
    };
    host.set_auto_stage(false).await;
    assert_one("a policy");
    host.check("a").await;
    assert_one("a check");
    host.stage(VERSION).await;
    assert_one("a manual download");
    let update_id = host.apply(VERSION).await;
    assert_one("an install");
    let settled = settle_desktop_handoff(&host.daemon, &update_id).await;
    assert!(settled.expect("settle"));
    assert_one("a desktop update that ended, with its journal row");
    host.cancel(None).await;
    assert_one("a cancel");
    seed(&host.daemon, draining("upd-2")).await;
    let ended = host
        .daemon
        .record_daemon_activation_outcome("upd-2", DaemonActivationOutcome::Failed, None)
        .await;
    assert!(ended.expect("recorded"));
    assert_one("a daemon update that ended, with its journal row");
    assert_eq!(
        host.rows(),
        [(UpdateInstalled, VERSION.to_owned()), failed(VERSION)]
    );
}

/// The saved outcome and the key of the one the journal has.
fn saved_outcome(state_dir: &Path) -> (Option<String>, Option<String>) {
    let conn = Connection::open(state_dir.join(DATABASE_FILE)).expect("open db");
    let read = |key| read_meta(&conn, key).expect("meta");
    (
        read("updater.unjournaled_outcomes"),
        read("updater.journaled_outcome"),
    )
}

#[tokio::test]
async fn a_restored_backup_takes_outcome_key_and_row_back_together() {
    let dir = TempDir::new("backup");
    let (db, backup) = (dir.0.join(DATABASE_FILE), dir.0.join("backup.sqlite3"));
    let failed_end = End::Daemon(DaemonActivationOutcome::Failed);
    let daemon = open_daemon(&dir.0);
    seed(&daemon, draining("upd-1")).await;
    assert!(failed_end.run(&daemon, "upd-1").await);
    seed(&daemon, draining("upd-2")).await;
    daemon.shutdown();
    let at_backup = saved_outcome(&dir.0);
    assert_eq!(at_backup.1.as_deref(), Some("upd-1:failed"));
    checkpoint_and_snapshot_db(&db, &backup).expect("back up");

    let daemon = open_daemon(&dir.0);
    let installed = End::Daemon(DaemonActivationOutcome::Completed);
    assert!(installed.run(&daemon, "upd-2").await);
    let both = [failed(VERSION), (UpdateInstalled, VERSION.to_owned())];
    assert_eq!(rows_of(&daemon), both);
    daemon.shutdown();
    assert_eq!(saved_outcome(&dir.0).1.as_deref(), Some("upd-2:installed"));

    for sidecar in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(dir.0.join(format!("{DATABASE_FILE}{sidecar}")));
    }
    std::fs::copy(&backup, &db).expect("restore");
    assert_eq!(saved_outcome(&dir.0), at_backup);
    let daemon = open_daemon(&dir.0);
    assert_eq!(rows_of(&daemon), [failed(VERSION)]);
    let rolled_back = End::Daemon(DaemonActivationOutcome::RolledBack);
    assert!(rolled_back.run(&daemon, "upd-2").await);
    let after = [failed(VERSION), (UpdateRolledBack, VERSION.to_owned())];
    assert_eq!(rows_of(&daemon), after);
    daemon.shutdown();
}

async fn set_floor(daemon: &AkortDaemon, value: &'static str) {
    let set = daemon.host(move |tx| {
        set_meta(tx.sql, "activity.evicted_through", value).expect("floor");
        Ok(())
    });
    set.await.expect("host").expect("set");
}

#[tokio::test]
async fn a_restored_backup_takes_the_waiting_outcomes_and_their_rows_back_together() {
    let dir = TempDir::new("backup-waiting");
    let (db, backup) = (dir.0.join(DATABASE_FILE), dir.0.join("backup.sqlite3"));
    let daemon = open_daemon(&dir.0);
    set_floor(&daemon, "forty").await;
    let ends = [
        ("upd-1", DaemonActivationOutcome::Failed),
        ("upd-2", DaemonActivationOutcome::RolledBack),
    ];
    for (id, outcome) in ends {
        seed(&daemon, draining(id)).await;
        assert!(End::Daemon(outcome).run(&daemon, id).await);
    }
    assert_eq!(rows_of(&daemon), []);
    daemon.shutdown();
    checkpoint_and_snapshot_db(&db, &backup).expect("back up");
    let waiting = saved_outcome(&dir.0);

    let both = [failed(VERSION), (UpdateRolledBack, VERSION.to_owned())];
    for round in 0..2 {
        let daemon = open_daemon(&dir.0);
        set_floor(&daemon, "0").await;
        daemon.shutdown();
        let daemon = open_daemon(&dir.0);
        assert_eq!(rows_of(&daemon), both, "round {round}");
        daemon.shutdown();
        assert_eq!(saved_outcome(&dir.0).0.as_deref(), Some("[]"));
        for sidecar in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(dir.0.join(format!("{DATABASE_FILE}{sidecar}")));
        }
        std::fs::copy(&backup, &db).expect("restore");
        assert_eq!(saved_outcome(&dir.0), waiting);
    }
}

#[tokio::test]
async fn an_end_that_cannot_be_journaled_for_a_storage_error_changes_nothing() {
    const REFUSE: &str = "CREATE TRIGGER refuse BEFORE INSERT ON meta WHEN NEW.key = 'updater.journaled_outcome' BEGIN SELECT RAISE(ABORT, 'refused'); END;";
    let dir = TempDir::new("rolled-back-end");
    let daemon = open_daemon(&dir.0);
    seed(&daemon, draining("upd-1")).await;
    let sql = |batch: &'static str| {
        daemon.host(move |tx| {
            tx.sql.execute_batch(batch).expect("sql");
            Ok(())
        })
    };
    sql(REFUSE).await.expect("host").expect("trigger");
    let outcome = DaemonActivationOutcome::Failed;
    let ended = daemon.record_daemon_activation_outcome("upd-1", outcome, None);
    within("a refused end", ended).await.expect_err("refused");
    let read = internal::read_sql(&daemon, |sql| {
        let state = akort_daemon_updater::updater::control::read_persisted_state(sql)?;
        Ok((state, read_meta(sql, "updater.unjournaled_outcomes")?))
    });
    let (state, saved) = within("the state", read).await.expect("state");
    assert_eq!(phase_of(&state), v1::UpdatePhase::Draining);
    assert_eq!(state.active_update_id.as_deref(), Some("upd-1"));
    assert_eq!((saved, rows_of(&daemon)), (None, vec![]));

    sql("DROP TRIGGER refuse;")
        .await
        .expect("host")
        .expect("dropped");
    assert!(End::Daemon(outcome).run(&daemon, "upd-1").await);
    assert_eq!(rows_of(&daemon), [failed(VERSION)]);
    daemon.shutdown();
}
