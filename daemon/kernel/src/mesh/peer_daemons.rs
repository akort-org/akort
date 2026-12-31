//! Whether this daemon links to other daemons, or only to phones.

use super::MeshRuntime;
use crate::error::DaemonError;

/// Fixed when the [`MeshRuntime`] is built. Shipped builds cannot name `Enabled`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PeerDaemons {
    #[cfg_attr(not(any(test, feature = "mesh-test-hooks")), default)]
    HeldBack,
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    #[default]
    Enabled,
}

/// Owner-facing text of every hold-back refusal.
pub const PEER_DAEMONS_HELD_BACK: &str = "Linking computers and moving missions between them is not available in this version. Phone pairing works.";

impl MeshRuntime {
    /// `Err(DaemonError::PeerDaemonsHeldBack)` in shipped builds.
    pub fn require_peer_daemons(&self) -> Result<(), DaemonError> {
        match self.inner.peer_daemons {
            PeerDaemons::HeldBack => Err(DaemonError::PeerDaemonsHeldBack),
            #[cfg(any(test, feature = "mesh-test-hooks"))]
            PeerDaemons::Enabled => Ok(()),
        }
    }

    /// Boot's one warning that `pins` linked computers cannot connect.
    pub(super) fn warn_of_held_back_pins(&self, pins: usize) {
        if pins == 0 {
            return;
        }
        if let Err(error) = self.require_peer_daemons() {
            tracing::warn!(
                code = "peer_daemons_held_back",
                pins,
                %error,
                "linked computers stay disconnected"
            );
        }
    }
}
