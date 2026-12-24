//! Artifact store of the workspace crate, plus the fetch paths that need a daemon.

pub use crate::bound::artifacts::{fetch_artifact, fetch_artifact_with_verify_config};
pub(crate) use akort_daemon_workspace::artifacts::*;
pub use akort_daemon_workspace::artifacts::{
    ArtifactChunkStream, MAX_FETCH_ARTIFACT_BYTES, read_artifact_blob, write_artifact_blob,
};
