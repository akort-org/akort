use std::sync::Arc;

use parking_lot::RwLock;
use tonic::Status;

use crate::daemon::Actor;
use crate::error::DaemonError;
use crate::mesh::{
    BootClock, ConnCtx, MeshRuntime, Transport, clock, coord_tunnel, credentials, host_keys,
    pairing, peer_lane, peer_router,
};

/// The connection context of a request: the transport-inserted extension, else derived from the socket.
pub fn conn_ctx<T>(request: &tonic::Request<T>) -> ConnCtx {
    crate::server::conn_ctx(request)
}

struct Slots {
    host_keys: RwLock<Option<Arc<host_keys::HostKeys>>>,
    credentials: RwLock<Option<Arc<credentials::LeaseStore>>>,
    peer_lanes: RwLock<Option<Arc<peer_lane::PeerLanes>>>,
    pairing: pairing::PairingTable,
    peer_router: peer_router::PeerRouter,
    /// The running Mode 2 tunnel's dialer; weak, so it never outlives its `CoordTunnel`.
    coord_dialer: RwLock<Option<std::sync::Weak<coord_tunnel::RelayDialer>>>,
}

/// The [`MeshRuntime`] plus the services installed on it; hand out [`MeshHost::runtime`] where only authorization state is needed.
#[derive(Clone)]
pub struct MeshHost {
    runtime: MeshRuntime,
    slots: Arc<Slots>,
}

impl Default for MeshHost {
    fn default() -> Self {
        Self::new(Arc::new(clock::SystemBootClock))
    }
}

impl std::ops::Deref for MeshHost {
    type Target = MeshRuntime;

    fn deref(&self) -> &MeshRuntime {
        &self.runtime
    }
}

impl MeshHost {
    pub fn new(clock: Arc<dyn BootClock>) -> Self {
        Self {
            runtime: MeshRuntime::new(clock),
            slots: Arc::new(Slots {
                host_keys: RwLock::new(None),
                credentials: RwLock::new(None),
                peer_lanes: RwLock::new(None),
                pairing: pairing::PairingTable::new(),
                peer_router: peer_router::PeerRouter::new(),
                coord_dialer: RwLock::new(None),
            }),
        }
    }

    pub fn runtime(&self) -> &MeshRuntime {
        &self.runtime
    }

    /// Installs the host identity once per process; a second install is refused.
    pub fn install_host_keys(&self, keys: Arc<host_keys::HostKeys>) -> Result<(), DaemonError> {
        let mut slot = self.slots.host_keys.write();
        if slot.is_some() {
            return Err(DaemonError::Invalid(
                "host keys are already installed".into(),
            ));
        }
        *slot = Some(keys);
        Ok(())
    }

    /// The current host identity snapshot; a leaf rotation swaps it, so never hold it as "the" served leaf.
    pub fn host_keys(&self) -> Option<Arc<host_keys::HostKeys>> {
        self.slots.host_keys.read().clone()
    }

    /// Leaf rotation only (Announce/Switch/Finalize); the identity keys inside must not change.
    pub(crate) fn replace_host_keys(&self, keys: Arc<host_keys::HostKeys>) {
        *self.slots.host_keys.write() = Some(keys);
    }

    /// Installs the S9 lease store once (at boot); credential RPCs refuse until then.
    pub fn install_credentials(
        &self,
        store: Arc<credentials::LeaseStore>,
    ) -> Result<(), DaemonError> {
        let mut slot = self.slots.credentials.write();
        if slot.is_some() {
            return Err(DaemonError::Invalid(
                "credential store is already installed".into(),
            ));
        }
        *slot = Some(store);
        Ok(())
    }

    /// Gates swap the boot store for one wired to fakes (token endpoint, in-process peers).
    #[cfg(any(test, feature = "mesh-test-hooks"))]
    pub fn replace_credentials(&self, store: Arc<credentials::LeaseStore>) {
        *self.slots.credentials.write() = Some(store);
    }

    pub fn credentials(&self) -> Option<Arc<credentials::LeaseStore>> {
        self.slots.credentials.read().clone()
    }

    /// Installs the peer-lane host once (`--mesh-lanes` or an in-process gate); `StartRemoteLane` refuses until then.
    pub fn install_peer_lanes(&self, lanes: Arc<peer_lane::PeerLanes>) -> Result<(), DaemonError> {
        let mut slot = self.slots.peer_lanes.write();
        if slot.is_some() {
            return Err(DaemonError::Invalid(
                "peer lanes are already installed".into(),
            ));
        }
        *slot = Some(lanes);
        Ok(())
    }

    pub fn peer_lanes(&self) -> Option<Arc<peer_lane::PeerLanes>> {
        self.slots.peer_lanes.read().clone()
    }

    pub fn peer_router(&self) -> &peer_router::PeerRouter {
        &self.slots.peer_router
    }

    pub fn pairing(&self) -> &pairing::PairingTable {
        &self.slots.pairing
    }

    /// Set by a running Mode 2 tunnel, cleared when it stops.
    pub fn set_coord_dialer(&self, dialer: Option<std::sync::Weak<coord_tunnel::RelayDialer>>) {
        *self.slots.coord_dialer.write() = dialer;
    }

    pub fn coord_dialer(&self) -> Option<Arc<coord_tunnel::RelayDialer>> {
        self.slots.coord_dialer.read().as_ref()?.upgrade()
    }
}

/// The actor of a Noise connection, from its verified remote static; `None` for other transports.
pub fn connection_actor(runtime: &MeshRuntime, ctx: &ConnCtx) -> Option<Result<Actor, Status>> {
    if !matches!(ctx.transport, Transport::MeshNoise | Transport::CoordNoise) {
        return None;
    }
    let denied = || Status::unauthenticated("mesh static key is not pinned");
    Some(match (&ctx.mesh_peer, ctx.device_static) {
        (Some(peer), None) if runtime.is_live_peer(peer) => {
            Ok(Actor::device(peer.device_id(), peer.device_id()))
        }
        (None, Some(device_static)) if ctx.transport == Transport::CoordNoise => runtime
            .device_by_static(&device_static)
            .filter(|grant| !grant.revoked)
            .map(|grant| Actor::device(grant.principal_id.clone(), grant.device_id.clone()))
            .ok_or_else(denied),
        _ => Err(denied()),
    })
}

#[cfg(test)]
mod tests;
