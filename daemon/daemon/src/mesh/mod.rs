//! The mesh of the runtime crate, over the kernel's connection context and the lanes.

pub mod bundle;
pub mod interlock;

pub use akort_daemon_kernel::mesh::{
    Activation, BootClock, BootReport, BrokeredTokenSource, ChannelBinding, ConnCtx,
    CredentialAccountState, DeviceGrant, DispatchCredentialKind, DispatchState, HostIdentity,
    Locality, MeshEffect, MeshPeer, MeshRuntime, PEER_DEVICE_PREFIX, PeerPin, ProcIdentity,
    ProcState, PromotionState, QuarantineDirection, QuarantineState, Revocable, Scope, ScopeSet,
    SecretVault, TokenEndpoint, TokenEndpointError, TokenGrant, Transport,
    activate_credential_owner, boot_reconcile, insert_device_key, pin_peer, revocable,
    revoke_device_key, revoke_peer_pin,
};
pub use akort_daemon_lanes::lane::{LaneLaunch, RemoteLaneRunner};

pub use akort_daemon_runtime::mesh::{DaemonCore, conn_ctx, connection_actor};

pub mod clock {
    pub use akort_daemon_kernel::mesh::clock::{FakeBootClock, SystemBootClock};
}

pub mod git {
    pub use akort_daemon_lanes::mesh::git::{
        CONFIG_OVERRIDES, ContainedGit, GitLimits, GitOutput, GitProcess, GitSandbox, NoLedger,
    };
}

pub mod lane_process {
    #[cfg(feature = "mesh-test-hooks")]
    pub use akort_daemon_lanes::mesh::lane_process::set_test_shim;
    pub use akort_daemon_lanes::mesh::lane_process::{
        CgroupRoot, GatePermit, LaneLauncher, Launched, MESH_LANES_DISABLED, PidHandle, ProcLedger,
        RunCgroup, RunLimits, RunsRoot, ShimSpawn, contained, shim_main, start_identity,
    };
}

pub mod quarantine {
    pub use akort_daemon_lanes::mesh::quarantine::{
        AttemptBinding, AttemptKey, AttemptLedger, Closure, MirrorLock, Quarantine,
        QuarantineLimits, QuarantineRequest, Quarantined, STAGED_ATTEMPT_TTL, check_free_space,
        pin_staged_attempt, remove_attempt,
    };
}

pub mod vault {
    pub use akort_daemon_lanes::mesh::vault::{KeyringVault, MemoryVault, VaultGate, VaultTicket};
}

pub mod worktree_pool {
    pub use akort_daemon_lanes::mesh::worktree_pool::{
        LaneGitMounts, MAX_SLOTS, PoolClaim, Slot, WorktreePool,
    };
}

pub mod coord_tunnel {
    pub use akort_daemon_runtime::mesh::coord_tunnel::{
        CoordConfig, CoordHttp, CoordPushBridge, CoordTunnel, CursorCodec, HttpReply, HttpRequest,
        HyperHttp, META_DELIVERY_CURSOR, META_ENROLL_ISSUED_AT_MS, META_ENROLLED_AT_MS,
        META_OPERATOR_PUB, PushCommand, PushPlatform, RelayDialer, RevocationReport,
        TunnelConnector, TunnelLink, WakeKind, WakePrivacy, WssConnector, client_tls,
        dial_peer_via_relay, seal_rendezvous_offer, tunnel_url, webpki_roots,
    };
    pub use akort_daemon_runtime::mesh_rpc::coord::{start, start_with};

    #[cfg(feature = "mesh-test-hooks")]
    pub mod test_support {
        pub use akort_daemon_runtime::mesh_rpc::coord_test_support::{
            NullHttp, RELAY_URL, RelayPair, relay_pair,
        };
    }
}

pub mod credentials {
    pub use akort_daemon_runtime::mesh::credentials::{
        AccountRow, BROKERED_HARNESSES, CredentialConfig, CredentialError, CredentialHost,
        CredentialPeers, GrantRow, HostKeySource, LeaseGuard, LeaseStore, LeaseTokenSource,
        MeshPeers, VAULT_ENV, apply_owner_changed, class2_eligible, harness_of, install_at_boot,
        list_credential_grants, load_account, load_grant, outstanding_dispatch_credentials,
        push_credential_lease, register_dispatch_credentials, register_reconnect_hook,
        request_access_token, revoke_token_lease, set_credential_share,
        settle_interrupted_refreshes, sweep, tombstoned,
    };
}

pub mod dialer {
    pub use akort_daemon_runtime::mesh::dialer::{
        CONNECT_TIMEOUT, DialTarget, DialedPeer, Route, RouteKind, dial, is_unreachable,
    };
}

pub mod dispatch {
    pub use akort_daemon_runtime::mesh::dispatch::{
        Begin, Begun, BundleChunkStream, CUTOVER_LIST_CAP, CancelOrigin, CancelPlan,
        CutoverRefusal, DEFAULT_LEASE, DispatchHost, DispatchRow, Dispatcher, DispatcherConfig,
        LaneLayout, MAX_ACTIVE_DISPATCHES, META_CUTOVER, META_CUTOVER_PENDING_BOOT,
        META_LAST_BOOT_ID, META_STATE_ROOT, META_WORK_ROOT, MeshBootError, MeshLanes,
        MeshLanesConfig, MeshOriginLink, OriginLink, PEER_RPC_DEADLINE, PeerVerdict, Recorded,
        RenewOutcome, ReturnClaim, ReturnKind, ReturnRefusal, S8EditFence, UPLOAD_DEADLINE,
        abort_start, accept_no_change, accept_return, ack_start, apply_peer_payload,
        begin_dispatch, boot_mesh_lanes, boot_reconcile, can_transition, cancel_dispatch,
        cancel_in_tx, check_return, claim_return, classify, commit_start, fail_publish,
        force_fence_dispatch, force_fence_in_tx, install, load_dispatch, mesh_cutover,
        origin_ready, persist_renewal, pinned_ed25519, receive_into_attempt, receive_return,
        record_roots, record_runs_root, refusal_answer, reject_return, resolve_dispatch_worktree,
        return_id, return_lane_bundle_rpc, route_dispatch_branch, sweep,
    };
}

pub mod forward {
    pub use akort_daemon_runtime::mesh::forward::{
        MAX_PAYLOAD_BYTES, MAX_TTL_MS, check_destination, check_gateway_ingress,
        gateway_ingress_check, relay_to_destination,
    };
    pub use akort_daemon_runtime::mesh_rpc::forward::{
        WAVE4_COMMAND_FORWARDING, forward_signed_command, method_path,
    };
}

pub mod host_keys {
    pub use akort_daemon_runtime::mesh::host_keys::{
        HOST_KEYS_DIR, HOST_KEYS_FILE, HostKeys, LeafPhase, SWEEP_INTERVAL, TLS_SERVER_NAME,
        advance_leaf_rotation, converge_rotation, finalize_leaf_rotation,
        load_or_create_and_install, rotate_leaf, start,
    };
}

pub mod pairing {
    pub use akort_daemon_runtime::mesh::pairing::{
        CHANNEL_BINDING_REQUIRED, DEFAULT_TTL_SECS, LOCKOUT_BURNS, LOCKOUT_MS, LOCKOUT_WINDOW_MS,
        MAX_LIVE_OFFERS, MAX_TTL_SECS, MIN_PUBLISHED_TTL_SECS, MISS_BUDGET, MISS_REFILL_MS,
        OfferState, PairPath, PairSource, PairingTable, QrCoordination, RENDEZVOUS_PUBLISH_TIMEOUT,
        ROTATION_RESIGN_MS, ROTATION_VALIDITY_MS, RendezvousPublish, RendezvousSink,
        announce_rotation, create_offer, current_rotation, finalize_rotation, get_host_pins,
        host_pins_message, pair_aad, pair_finish, pair_finish_on, pair_start, pair_start_on,
        rotation_message,
    };
}

pub mod peer_lane {
    #[cfg(feature = "mesh-test-hooks")]
    pub use akort_daemon_runtime::mesh::peer_lane::TestHold;
    pub use akort_daemon_runtime::mesh::peer_lane::{
        AcceptPolicy, ContainedAgentRunner, DEFAULT_LIMITS, ExitProof, HostFactory, LaneCommand,
        LaneExit, LaneReturn, MeshPeerLink, NO_LANE_COMMAND, OutReturn, PEER_LANES_DISABLED,
        PeerLanes, PeerLink, ReconcileReport, ReturnScope, ReturnUpload, boot_reconcile,
        cancel_ack, cancel_ack_id, cancel_dispatch_rpc, cancel_lane, changed, dispatch_gate,
        flush_outbox, heartbeat_id, install, lanes_ready, no_change_return, out_return,
        renew_dispatch_lease, renew_dispatch_lease_rpc, start_remote_lane, start_remote_lane_rpc,
    };
}

pub mod peer_router {
    pub use akort_daemon_runtime::mesh::peer_router::{
        BOOTSTRAP_BACKOFF_BASE_MS, BOOTSTRAP_BACKOFF_MAX_MS, GET_RECEIPT_METHOD,
        MAX_MESSAGE_ID_LEN, PEER_PAYLOAD_KIND, PeerConnectedHook, PeerRouter, PeerSession,
        dial_target, issue_read_challenge, on_peer_connected, peer_client, peer_client_request_id,
        peer_session, relay_forward, send_peer_message,
    };
    pub use akort_daemon_runtime::mesh_rpc::peer_message::receive_peer_message;
    pub use akort_daemon_runtime::mesh_rpc::signed_read::forward_signed_read;
}

pub mod policy {
    pub use akort_daemon_runtime::mesh::policy::{
        PeerCommand, PeerCommandKind, PeerCondition, PreReplay, Proof, Rpc, Verdict, check,
        fresh_peer, pre_auth, pre_replay,
    };
}

pub mod promotion {
    pub use akort_daemon_runtime::mesh::promotion::{
        Promoter, PromotionOutcome, PromotionRequest, StagingRef, TARGET_MOVED, ZERO_SHA,
    };
}

pub mod read_auth {
    pub use akort_daemon_runtime::mesh::read_auth::{
        CHALLENGE_TTL_MS, CacheRow, GRANT_TTL_MS, GatewayRead, GatewayReadRequest,
        MAX_PROOF_TTL_MS, READ_STORE_TTL_MS, ReadAuthorized, ReadRequest, SWEEP_LIMIT,
        VerifiedGrant, authorize_gateway_read, evict_device, evict_peer, issue_read_challenge,
        receipt_scope_digest, remote_command_logs_scope_digest, sign_cache_read_grant,
        store_upstream_grant, subscribe_request_scope_digest, sweep_expired, sweep_expired_sql,
        verify_read_proof, verify_upstream_grant,
    };
}

pub mod refresh {
    pub use akort_daemon_runtime::mesh::refresh::{
        AccountLocks, TransferOutcome, access_token_key, activate, activate_credential_owner,
        authorize_account, decode_access, encode_access, recover_refreshes, refresh_account,
        refresh_locked, refresh_token_key, resume_activations, resume_pending_activations,
        transfer, transfer_credential_owner,
    };
}

pub mod remote_command {
    pub use akort_daemon_runtime::mesh::remote_command::{
        CommandReconcile, LOGS_METHOD, LogStream, MAX_ATTACHED_COMMANDS, STATE_EXEC_RESERVED,
        STATE_EXEC_UNCERTAIN, STATE_EXITED, STATE_FAILED, STATE_RUNNING, boot_reconcile,
        command_request_id, drain_attached, forget, has_unproven, logs_request_sha256,
        notify_appended, recover_uncertain,
    };
    pub use akort_daemon_runtime::mesh_rpc::remote_command::{
        run_remote_command, stream_remote_command_logs,
    };
}

pub mod service {
    pub use akort_daemon_runtime::mesh_rpc::service::{
        create_pairing_offer, deliver_peer_message, get_host_pins, issue_read_challenge,
        pair_finish, pair_start,
    };
}

pub mod transport {
    pub use akort_daemon_runtime::mesh::transport::{
        ALPN_H2, ALPN_MESH, HANDSHAKE_TIMEOUT, IkAdmission, ListenerConfig, MeshConnectInfo,
        MeshIo, MeshKeepalive, accept_connection, acceptor, admit, admit_ik, bind_ik,
        check_listener, mesh_endpoint, mesh_endpoint_with, mesh_server, mesh_server_with,
        precheck_ik,
    };
    pub use akort_daemon_runtime::mesh_rpc::serve::{
        serve, serve_tls_listener_with_shutdown, serve_with_shutdown,
    };
}

#[cfg(feature = "mesh-test-hooks")]
pub mod failpoint {
    pub use akort_daemon_kernel::mesh::failpoint::{
        Barrier, BarrierState, Failpoints, Point, crashed,
    };
}
