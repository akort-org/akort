//! Sovereign mesh runtime (plan 3D-1): `DaemonCore`, transport, peer sessions, dispatch, pairing and credential leases.

mod account_fence;
mod attempt_ledger;
pub mod bundle;
mod bundle_rpc;
mod conn;
pub mod coord_tunnel;
mod core;
pub mod credentials;
#[doc(hidden)]
pub mod devices;
pub mod dialer;
pub mod dispatch;
pub mod forward;
pub mod host_keys;
mod mesh_host;
#[cfg(test)]
mod open_core;
pub mod pairing;
#[doc(hidden)]
pub mod peer_envelope;
pub mod peer_lane;
pub mod peer_router;
pub mod policy;
pub mod promotion;
pub mod read_auth;
pub mod refresh;
pub mod remote_command;
#[cfg(all(test, target_os = "linux"))]
mod shim_tests;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_host;
pub mod transport;

pub use crate::account_fence::AccountPoolFence;
pub use crate::conn::{conn_ctx, peer_addr};
pub use crate::core::{CoreParts, DaemonCore};
pub use crate::mesh_host::{MeshHost, connection_actor};
#[cfg(any(test, feature = "mesh-test-hooks"))]
pub use akort_daemon_kernel::mesh::failpoint;
pub(crate) use akort_daemon_kernel::mesh::*;
pub use akort_daemon_kernel::mesh::{
    Activation, BootClock, BootReport, BrokeredTokenSource, ChannelBinding, ConnCtx,
    CredentialAccountState, DeviceGrant, DispatchCredentialKind, DispatchState, HostIdentity,
    Locality, MeshConnectInfo, MeshEffect, MeshPeer, MeshRuntime, PEER_DEVICE_PREFIX, PeerPin,
    ProcIdentity, ProcState, PromotionState, QuarantineDirection, QuarantineState, Revocable,
    Scope, ScopeSet, SecretVault, TokenEndpoint, TokenEndpointError, TokenGrant, Transport,
    activate_credential_owner, boot_reconcile, clock, evict_device, evict_peer, insert_device_key,
    interlock, pin_peer, revocable, revoke_device_key, revoke_peer_pin,
};
pub use akort_daemon_lanes::lane::{LaneLaunch, RemoteLaneRunner};
pub use akort_daemon_lanes::mesh::{git, lane_process, quarantine, vault, worktree_pool};

use akort_daemon_containment::containment;
#[cfg(test)]
use akort_daemon_kernel::identity::PeerTransport;
#[cfg(any(test, feature = "test-support"))]
use akort_daemon_kernel::test_support;
use akort_daemon_kernel::{
    Io, error, failpoint_async, file_lock, identity, ipc, ledger, state, storage,
};
use akort_proto::v1;

/// The test [`lane_process::test_launcher`] re-enters this crate's test binary through.
#[cfg(test)]
const SHIM_ENTRY: &str = "shim_tests::shim_entry";

/// Paths that moved files still name.
#[cfg(test)]
mod authz {
    pub(crate) use akort_daemon_kernel::identity::bridge_device_id;
}
