//! The folder an agent reads its attachments from, made before its sandbox is, so that the sandbox can show it.

use std::path::Path;

#[cfg(unix)]
use super::refused;
use super::socket_error;
use crate::pool::PoolError;

const ATTACHMENTS_DIR: &str = "attachments";

/// Leaves the folder at exactly 0700; one that others could open is refused, since its files may not be ours.
#[cfg(unix)]
pub(super) fn ensure_folder(state_dir: &Path, agent_id: &str) -> Result<(), PoolError> {
    use std::os::unix::fs::PermissionsExt;

    use crate::providers::core::private_dir::open_pinned_private_dir;

    let agent_dir =
        crate::containment::ensure_agent_socket_dir(state_dir, agent_id).map_err(socket_error)?;
    let folder = open_pinned_private_dir(&agent_dir, &[ATTACHMENTS_DIR], true)
        .map_err(|error| refused(format!("the attachments of agent {agent_id}: {error}")))?
        .ok_or_else(|| socket_error(format!("{} is gone", agent_dir.display())))?;
    std::fs::File::from(folder)
        .set_permissions(std::fs::Permissions::from_mode(0o700))
        .map_err(socket_error)
}

#[cfg(windows)]
pub(super) fn ensure_folder(state_dir: &Path, agent_id: &str) -> Result<(), PoolError> {
    let agent_dir =
        crate::containment::ensure_agent_socket_dir(state_dir, agent_id).map_err(socket_error)?;
    std::fs::create_dir_all(agent_dir.join(ATTACHMENTS_DIR)).map_err(socket_error)
}
