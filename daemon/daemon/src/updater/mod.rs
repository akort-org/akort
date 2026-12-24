//! Updater of the updater crate, plus the update commands that need a daemon.

pub mod activate;
pub mod control;

pub use akort_daemon_updater::updater::PENDING_RPCS;

pub mod manifest {
    pub use akort_daemon_updater::updater::manifest::{
        KNOWN_TARGETS, MAX_ARTIFACT_SIZE_BYTES, MAX_MANIFEST_BYTES, ManifestVerifyOptions,
        RELEASE_SIGNING_PUBLIC_KEY_B64URL, ReleaseManifest, SemVer, TargetArtifact,
        VerifiedManifest, canonical_unsigned_bytes, current_target, parse_verifying_key,
        validate_safe_version, validate_update_url, verify_manifest_json, verify_manifest_with,
    };
}

pub mod stage {
    pub use akort_daemon_updater::updater::stage::{
        ARTIFACT_FILE_NAME, DEFAULT_CHUNK_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, MAX_METADATA_BYTES,
        MAX_REDIRECTS, MAX_STAGE_SIZE_BYTES, METADATA_FILE_NAME, PARTIAL_FILE_NAME, StageOutcome,
        StagePolicy, StageProgress, StagedUpdate, UPDATES_DIR_NAME, remove_staged_version,
        stage_background_if_enabled, stage_candidate, verify_staged_update,
    };
}
