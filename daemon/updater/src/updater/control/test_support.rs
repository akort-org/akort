//! Update records and handoff files as a daemon would leave them.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::storage::{OpenOptions, Store};
use akort_proto::v1;
use tokio::sync::Notify;

use super::{
    DESKTOP_HANDOFF_SCHEMA_VERSION, DesktopHandoffFailure, DesktopHandoffRecord,
    DesktopHandoffVerifyOptions, PendingDaemonActivation, PersistedCandidate, PersistedUpdateState,
};
use crate::error::DaemonError;
use crate::updater::manifest::RELEASE_SIGNING_PUBLIC_KEY_B64URL;

#[doc(hidden)]
pub const UPDATER_STATE_META_KEY: &str = super::UPDATER_STATE_META_KEY;

#[doc(hidden)]
pub struct TempDir(pub PathBuf);

impl TempDir {
    #[doc(hidden)]
    pub fn new(label: &str) -> Self {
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

#[doc(hidden)]
pub fn open_store(dir: &TempDir) -> Store {
    let options = OpenOptions {
        state_dir: &dir.0,
        environment_id: Some("env"),
        clock: Arc::new(SystemClock),
        outbox_notify: Arc::new(Notify::new()),
        mesh: Default::default(),
    };
    Store::open(options, |_| Ok(())).expect("open store")
}

#[doc(hidden)]
pub fn draining_state(update_id: &str) -> PersistedUpdateState {
    PersistedUpdateState {
        revision: 3,
        phase: v1::UpdatePhase::Draining as i32,
        active_update_id: Some(update_id.into()),
        pending_target: Some(v1::UpdateApplyTarget::Daemon as i32),
        pending_daemon_activation: Some(PendingDaemonActivation {
            update_id: update_id.into(),
            version: "9.0.0".into(),
            source_sha: "abc".into(),
            min_schema_version: 14,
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

#[doc(hidden)]
pub fn handoff_record(update_id: &str) -> DesktopHandoffRecord {
    DesktopHandoffRecord {
        schema_version: DESKTOP_HANDOFF_SCHEMA_VERSION,
        update_id: update_id.into(),
        version: "9.0.0".into(),
        source_sha: "abc".into(),
        min_schema_version: 14,
        target: "x86_64-unknown-linux-gnu".into(),
        sha256: "11".repeat(32),
        size_bytes: 1,
        artifact_path: PathBuf::from("/nonexistent/artifact.bin"),
        requested_at_ms: 1,
        daemon_disruption: false,
        signed_manifest_json: "{}".into(),
    }
}

#[doc(hidden)]
pub fn test_verify_options() -> DesktopHandoffVerifyOptions<'static> {
    DesktopHandoffVerifyOptions {
        public_key_b64url: RELEASE_SIGNING_PUBLIC_KEY_B64URL,
        current_desktop_version: "1.0.0",
        current_schema_version: 1,
        target: "x86_64-unknown-linux-gnu",
        allow_http_loopback: false,
    }
}

#[doc(hidden)]
pub fn plant_handoff(state_dir: &Path, update_id: &str) -> PathBuf {
    let path = super::desktop_handoff_path(state_dir);
    std::fs::create_dir_all(path.parent().expect("updates")).expect("updates");
    std::fs::write(
        &path,
        serde_json::to_vec(&handoff_record(update_id)).expect("json"),
    )
    .expect("plant handoff");
    path
}

#[doc(hidden)]
pub fn desktop_handoff_path(state_dir: &Path) -> PathBuf {
    super::desktop_handoff_path(state_dir)
}

#[doc(hidden)]
pub fn read_consumed_handoff_ids_locked(state_dir: &Path) -> Result<Vec<String>, DaemonError> {
    super::read_consumed_handoff_ids_locked(state_dir)
}

/// The failure marker a desktop leaves for `update_id`.
#[doc(hidden)]
pub fn failure_marker(update_id: &str, error: &str) -> Vec<u8> {
    serde_json::to_vec(&DesktopHandoffFailure {
        update_id: update_id.into(),
        error: error.into(),
    })
    .expect("json")
}

#[doc(hidden)]
pub fn candidate(version: &str) -> PersistedCandidate {
    PersistedCandidate {
        version: version.into(),
        source_sha: "abc".into(),
        min_schema_version: 14,
        target: "x86_64-unknown-linux-gnu".into(),
        sha256: "11".repeat(32),
        size_bytes: 1,
        changelog: String::new(),
        url: "https://releases.akort.dev/a.tar.gz".into(),
        signed_manifest_json: String::new(),
    }
}
