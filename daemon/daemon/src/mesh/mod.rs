//! Sovereign mesh runtime (plan 3D-1): the kernel's connection context and device registry, plus transport and services.

mod attempt_ledger;
pub mod bundle;
mod bundle_rpc;
pub mod coord_tunnel;
pub mod credentials;
pub mod dialer;
pub mod dispatch;
pub mod forward;
pub mod git;
pub mod host_keys;
pub mod interlock;
pub mod lane_process;
mod mesh_host;
pub mod pairing;
pub mod peer_lane;
pub mod peer_router;
pub mod policy;
pub mod promotion;
pub mod quarantine;
pub mod read_auth;
pub mod refresh;
pub mod remote_command;
pub mod service;
pub mod transport;
pub mod vault;
pub mod worktree_pool;

#[cfg(test)]
use crate::daemon::PeerTransport;
pub use crate::lane::{LaneLaunch, RemoteLaneRunner};
pub use crate::mesh::mesh_host::{MeshHost, conn_ctx, connection_actor};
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
    pin_peer, revocable, revoke_device_key, revoke_peer_pin,
};
