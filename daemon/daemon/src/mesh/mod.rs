//! The mesh of the runtime crate, over the kernel's connection context and the lanes.

pub mod bundle;
pub mod interlock;

#[cfg(any(test, feature = "mesh-test-hooks"))]
pub use akort_daemon_kernel::mesh::failpoint;
pub use akort_daemon_kernel::mesh::{
    Activation, BootClock, BootReport, BrokeredTokenSource, ChannelBinding, ConnCtx,
    CredentialAccountState, DeviceGrant, DispatchCredentialKind, DispatchState, HostIdentity,
    Locality, MeshConnectInfo, MeshEffect, MeshPeer, MeshRuntime, PEER_DEVICE_PREFIX, PeerPin,
    ProcIdentity, ProcState, PromotionState, QuarantineDirection, QuarantineState, Revocable,
    Scope, ScopeSet, SecretVault, TokenEndpoint, TokenEndpointError, TokenGrant, Transport,
    activate_credential_owner, boot_reconcile, clock, evict_device, evict_peer, insert_device_key,
    pin_peer, revocable, revoke_device_key, revoke_peer_pin,
};
pub use akort_daemon_lanes::lane::{LaneLaunch, RemoteLaneRunner};
pub use akort_daemon_lanes::mesh::{git, lane_process, quarantine, vault, worktree_pool};
pub use akort_daemon_runtime::mesh::{
    MeshHost, conn_ctx, connection_actor, coord_tunnel, credentials, dialer, dispatch, forward,
    host_keys, pairing, peer_lane, peer_router, policy, promotion, read_auth, refresh,
    remote_command, service, transport,
};
