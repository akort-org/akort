use crate::daemon::AkortDaemon;
use crate::error::DaemonError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivationPlan {
    pub version: String,
}

pub async fn begin_daemon_activation(
    _daemon: &AkortDaemon,
    _plan: ActivationPlan,
) -> Result<(), DaemonError> {
    Err(DaemonError::Unsupported(
        "updater::activate::begin_daemon_activation".into(),
    ))
}
