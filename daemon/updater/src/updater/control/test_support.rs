//! Update records as a daemon would leave them.

use std::path::PathBuf;

use akort_proto::v1;

use super::{PendingDaemonActivation, PersistedCandidate, PersistedUpdateState};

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
