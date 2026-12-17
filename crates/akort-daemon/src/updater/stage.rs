use crate::error::DaemonError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedUpdate {
    pub version: String,
}

pub async fn stage_candidate(
    _state_dir: &std::path::Path,
    _version: &str,
) -> Result<StagedUpdate, DaemonError> {
    Err(DaemonError::Unsupported(
        "updater::stage::stage_candidate".into(),
    ))
}
