use super::*;
use crate::{ChannelBinding, Locality, MeshPeer, ScopeSet};

fn ctx(transport: Transport) -> ConnCtx {
    let local = matches!(transport, Transport::Uds | Transport::Loopback);
    ConnCtx {
        locality: if local {
            Locality::Local
        } else {
            Locality::Remote
        },
        transport,
        binding: ChannelBinding::Unbound,
        mesh_peer: None,
        device_static: None,
    }
}

fn peer_ctx(transport: Transport) -> ConnCtx {
    ConnCtx {
        mesh_peer: Some(MeshPeer {
            env_id: "env-b".into(),
            noise_static: [7; 32],
        }),
        ..ctx(transport)
    }
}

fn grant(scopes: &[Scope]) -> DeviceGrant {
    DeviceGrant {
        device_id: "phone".into(),
        principal_id: "owner".into(),
        ed25519_pub: [1; 32],
        x25519_pub: [2; 32],
        scopes: ScopeSet::of(scopes),
        revoked: false,
    }
}

fn agent() -> Actor {
    Actor {
        principal: "owner".into(),
        device: "desktop-local".into(),
        kind: ActorKind::Agent {
            token_id: "t".into(),
            agent_id: "a".into(),
            role_key: "implementer".into(),
            mission_id: "m".into(),
            owner_epoch: 1,
            pin_generation: 1,
        },
    }
}

fn peer_actor() -> Actor {
    Actor::device("peer:env-b", "peer:env-b")
}

fn bridge_actor() -> Actor {
    Actor {
        principal: "owner".into(),
        device: akort_daemon_kernel::identity::bridge_device_id("tok"),
        kind: ActorKind::Bridge {
            token_id: "tok".into(),
            profile_id: "default".into(),
        },
    }
}

const NON_BROWSER: &[Rpc] = &[
    Rpc::ExistingRead,
    Rpc::ExistingCommand,
    Rpc::AnswerRequest,
    Rpc::DeliverPeerMessage,
    Rpc::AcquireLease,
    Rpc::ReleaseLease,
    Rpc::SyncEvents,
    Rpc::CreatePairingOffer,
    Rpc::SetCredentialShare,
    Rpc::TransferCredentialOwner,
    Rpc::ForceFenceDispatch,
    Rpc::ForwardSignedCommand,
    Rpc::ForwardSignedRead,
    Rpc::IssueReadChallenge,
    Rpc::NegotiateBundleRefs,
    Rpc::StreamGitBundle,
    Rpc::StartRemoteLane,
    Rpc::RenewDispatchLease,
    Rpc::ReturnLaneBundle,
    Rpc::CancelDispatch,
    Rpc::RunRemoteCommand,
    Rpc::StreamRemoteCommandLogs,
    Rpc::PushCredentialLease,
    Rpc::RevokeTokenLease,
    Rpc::RequestAccessToken,
    Rpc::ActivateCredentialOwner,
    Rpc::ListCredentialGrants,
    Rpc::AttachDesktop,
    Rpc::StoreAccountSecret,
];

#[test]
fn only_links_between_daemons_need_a_peer_daemon() {
    let open = [
        Rpc::ExistingRead,
        Rpc::ExistingCommand,
        Rpc::AnswerRequest,
        Rpc::AcquireLease,
        Rpc::ReleaseLease,
        Rpc::SyncEvents,
        Rpc::CreatePairingOffer,
        Rpc::IssueReadChallenge,
        Rpc::AttachDesktop,
        Rpc::StoreAccountSecret,
    ];
    let (peer, rest): (Vec<Rpc>, Vec<Rpc>) =
        NON_BROWSER.iter().partition(|rpc| rpc.needs_peer_daemon());
    assert_eq!(rest, open);
    assert_eq!(peer.len(), 19, "PeerMeshService and DeliverPeerMessage");
    for rpc in [
        Rpc::BrowserRead,
        Rpc::BrowserCommand,
        Rpc::PairStart,
        Rpc::PairFinish,
        Rpc::GetHostPins,
    ] {
        assert!(!rpc.needs_peer_daemon(), "{rpc:?}");
    }
}

#[test]
fn bridge_reaches_only_browser_rpcs_over_uds() {
    let bridge = bridge_actor();
    let uds = ctx(Transport::Uds);
    for rpc in [Rpc::BrowserRead, Rpc::BrowserCommand] {
        assert_eq!(
            check(rpc, &bridge, &uds, None),
            Verdict::Delegate,
            "{rpc:?}"
        );
        for transport in [
            Transport::Loopback,
            Transport::Tls,
            Transport::Plaintext,
            Transport::CoordNoise,
            Transport::MeshNoise,
        ] {
            assert_eq!(
                check(rpc, &bridge, &ctx(transport), None),
                Verdict::Deny,
                "{rpc:?} over {transport:?}"
            );
        }
        assert_eq!(
            check(rpc, &bridge, &peer_ctx(Transport::Uds), None),
            Verdict::Deny
        );
    }
    for &rpc in NON_BROWSER {
        assert_eq!(check(rpc, &bridge, &uds, None), Verdict::Deny, "{rpc:?}");
    }
}

#[test]
fn bridge_is_denied_pre_auth_rpcs_that_stay_open_to_pairing() {
    let bridge = bridge_actor();
    let pre_auth_rpcs = [Rpc::PairStart, Rpc::PairFinish, Rpc::GetHostPins];
    for rpc in pre_auth_rpcs {
        assert!(rpc.is_pre_auth(), "{rpc:?}");
        for transport in [Transport::Uds, Transport::Loopback, Transport::Tls] {
            let conn = ctx(transport);
            assert_eq!(check(rpc, &bridge, &conn, None), Verdict::Deny, "{rpc:?}");
            assert_eq!(pre_auth(rpc, &conn), Verdict::PreAuth, "{rpc:?}");
            assert_eq!(check(rpc, &agent(), &conn, None), Verdict::PreAuth);
        }
    }
}

fn assert_owner_uds_only(rpc: Rpc) {
    let call =
        |actor: &Actor, conn: &ConnCtx, grant: Option<&DeviceGrant>| check(rpc, actor, conn, grant);
    let uds = ctx(Transport::Uds);
    assert_eq!(call(&Actor::owner(), &uds, None), Verdict::Allow);
    for transport in [
        Transport::Loopback,
        Transport::Tls,
        Transport::Plaintext,
        Transport::CoordNoise,
        Transport::MeshNoise,
    ] {
        assert_eq!(
            call(&Actor::owner(), &ctx(transport), None),
            Verdict::Deny,
            "{rpc:?} owner over {transport:?}"
        );
    }
    let phone = Actor::device("owner", "phone");
    for actor in [agent(), bridge_actor(), phone.clone(), peer_actor()] {
        assert_eq!(call(&actor, &uds, None), Verdict::Deny, "{rpc:?} {actor:?}");
    }
    let full = grant(&Scope::ALL);
    assert_eq!(
        call(&phone, &ctx(Transport::Tls), Some(&full)),
        Verdict::Deny
    );
    assert_eq!(
        call(&peer_actor(), &peer_ctx(Transport::MeshNoise), None),
        Verdict::Deny
    );
}

#[test]
fn only_the_owner_on_local_ipc_attaches_a_desktop() {
    assert_owner_uds_only(Rpc::AttachDesktop);
}

#[test]
fn only_the_owner_on_local_ipc_stores_an_account_secret() {
    assert_owner_uds_only(Rpc::StoreAccountSecret);
}

#[test]
fn browser_rpcs_keep_existing_callers_unchanged() {
    assert_eq!(Rpc::command("BindTabRequest"), Rpc::BrowserCommand);
    assert_eq!(Rpc::command("UnbindTabRequest"), Rpc::BrowserCommand);
    assert_eq!(Rpc::command("MintBridgeTokenRequest"), Rpc::ExistingCommand);
    assert_eq!(
        Rpc::command("RevokeBridgeTokenRequest"),
        Rpc::ExistingCommand
    );
    let owner = Actor::owner();
    let agent = agent();
    let legacy = Actor::device("owner", "laptop");
    let uds = ctx(Transport::Uds);
    let tls = ctx(Transport::Tls);
    let read_only = grant(&[Scope::Read]);
    let write_only = grant(&[Scope::Write]);
    let phone = Actor::device("owner", "phone");
    for (existing, browser) in [
        (Rpc::ExistingRead, Rpc::BrowserRead),
        (Rpc::ExistingCommand, Rpc::BrowserCommand),
    ] {
        for (actor, conn, grant) in [
            (&owner, &uds, None),
            (&agent, &uds, None),
            (&legacy, &uds, None),
            (&phone, &tls, Some(&read_only)),
            (&phone, &tls, Some(&write_only)),
        ] {
            assert_eq!(
                check(browser, actor, conn, grant),
                check(existing, actor, conn, grant),
                "{browser:?} for {actor:?}"
            );
        }
    }
}

type Row<'a> = (
    &'a str,
    Rpc,
    &'a Actor,
    &'a ConnCtx,
    Option<&'a DeviceGrant>,
    Verdict,
);

#[test]
fn s3_table_rows() {
    use PeerCondition as C;
    use Verdict::*;
    let owner = Actor::owner();
    let device = Actor::device("owner", "phone");
    let rw = grant(&[Scope::Read, Scope::Write]);
    let read_only = grant(&[Scope::Read]);
    let full = grant(&Scope::ALL);
    let write_only = grant(&[Scope::Write]);
    let answer_only = grant(&[Scope::Answer]);
    let logs_only = grant(&[Scope::Logs]);
    let credentials_only = grant(&[Scope::CredentialsRead]);
    let agent = agent();
    let uds = ctx(Transport::Uds);
    let tls = ctx(Transport::Tls);
    let coord = ConnCtx {
        device_static: Some([2; 32]),
        ..ctx(Transport::CoordNoise)
    };
    let plain = ctx(Transport::Plaintext);
    let mesh = peer_ctx(Transport::MeshNoise);
    let peer = peer_actor();
    let rows: Vec<Row> = vec![
        (
            "owner-only: owner",
            Rpc::CreatePairingOffer,
            &owner,
            &uds,
            None,
            Allow,
        ),
        (
            "owner-only: device",
            Rpc::ForceFenceDispatch,
            &device,
            &tls,
            Some(&full),
            Deny,
        ),
        (
            "owner-only: peer",
            Rpc::SetCredentialShare,
            &peer,
            &mesh,
            None,
            Deny,
        ),
        (
            "owner over tls refused",
            Rpc::ExistingRead,
            &owner,
            &tls,
            None,
            Deny,
        ),
        (
            "pre-auth over tls",
            Rpc::PairStart,
            &device,
            &tls,
            None,
            PreAuth,
        ),
        (
            "pre-auth over plaintext",
            Rpc::PairFinish,
            &device,
            &plain,
            None,
            Deny,
        ),
        (
            "pre-auth over coord",
            Rpc::GetHostPins,
            &peer,
            &coord,
            None,
            PreAuth,
        ),
        (
            "existing read: owner",
            Rpc::ExistingRead,
            &owner,
            &uds,
            None,
            Delegate,
        ),
        (
            "existing read: scoped",
            Rpc::ExistingRead,
            &device,
            &tls,
            Some(&read_only),
            Delegate,
        ),
        (
            "existing read: unscoped",
            Rpc::ExistingRead,
            &device,
            &tls,
            Some(&write_only),
            Deny,
        ),
        (
            "existing read: legacy",
            Rpc::ExistingRead,
            &device,
            &tls,
            None,
            Delegate,
        ),
        (
            "existing read: legacy over coord",
            Rpc::ExistingRead,
            &device,
            &coord,
            None,
            Deny,
        ),
        (
            "existing read: agent",
            Rpc::ExistingRead,
            &agent,
            &uds,
            None,
            Delegate,
        ),
        (
            "existing read: peer",
            Rpc::ExistingRead,
            &peer,
            &mesh,
            None,
            Deny,
        ),
        (
            "command: write",
            Rpc::ExistingCommand,
            &device,
            &coord,
            Some(&rw),
            Delegate,
        ),
        (
            "command: read-only",
            Rpc::ExistingCommand,
            &device,
            &tls,
            Some(&read_only),
            Deny,
        ),
        (
            "answer needs answer",
            Rpc::AnswerRequest,
            &device,
            &tls,
            Some(&rw),
            Deny,
        ),
        (
            "answer scoped",
            Rpc::AnswerRequest,
            &device,
            &tls,
            Some(&answer_only),
            Delegate,
        ),
        (
            "deliver: owner",
            Rpc::DeliverPeerMessage,
            &owner,
            &uds,
            None,
            Deny,
        ),
        (
            "deliver: legacy",
            Rpc::DeliverPeerMessage,
            &device,
            &tls,
            None,
            Deny,
        ),
        (
            "deliver: peer",
            Rpc::DeliverPeerMessage,
            &peer,
            &mesh,
            None,
            Peer(C::EnvelopeOrigin),
        ),
        (
            "lease: peer",
            Rpc::AcquireLease,
            &peer,
            &mesh,
            None,
            Peer(C::LeaseHolderIsPeerDispatch),
        ),
        (
            "lease: device",
            Rpc::ReleaseLease,
            &device,
            &tls,
            Some(&rw),
            Delegate,
        ),
        ("sync: owner", Rpc::SyncEvents, &owner, &uds, None, Delegate),
        (
            "sync: remote device",
            Rpc::SyncEvents,
            &device,
            &tls,
            Some(&read_only),
            AllowWithProof(Proof::ReadProof),
        ),
        (
            "sync: peer",
            Rpc::SyncEvents,
            &peer,
            &mesh,
            None,
            Peer(C::ForwardedDeviceProof),
        ),
        (
            "fwd cmd: owner",
            Rpc::ForwardSignedCommand,
            &owner,
            &uds,
            None,
            Allow,
        ),
        (
            "fwd cmd: no forward",
            Rpc::ForwardSignedCommand,
            &device,
            &tls,
            Some(&rw),
            Deny,
        ),
        (
            "fwd cmd: ingress",
            Rpc::ForwardSignedCommand,
            &device,
            &tls,
            Some(&full),
            AllowWithProof(Proof::GatewayIngress),
        ),
        (
            "fwd cmd: destination",
            Rpc::ForwardSignedCommand,
            &peer,
            &mesh,
            None,
            Peer(C::RelayingGateway),
        ),
        (
            "fwd read: ingress",
            Rpc::ForwardSignedRead,
            &device,
            &coord,
            Some(&full),
            AllowWithProof(Proof::GatewayReadProof),
        ),
        (
            "fwd read: peer",
            Rpc::ForwardSignedRead,
            &peer,
            &mesh,
            None,
            Peer(C::RelayingDestinationProof),
        ),
        (
            "challenge: owner",
            Rpc::IssueReadChallenge,
            &owner,
            &uds,
            None,
            Deny,
        ),
        (
            "challenge: device",
            Rpc::IssueReadChallenge,
            &device,
            &tls,
            Some(&read_only),
            Allow,
        ),
        (
            "challenge: peer",
            Rpc::IssueReadChallenge,
            &peer,
            &mesh,
            None,
            Peer(C::RelayingForDevice),
        ),
        (
            "bundle: owner",
            Rpc::StreamGitBundle,
            &owner,
            &uds,
            None,
            Deny,
        ),
        (
            "bundle: peer",
            Rpc::StartRemoteLane,
            &peer,
            &mesh,
            None,
            Peer(C::DispatchOrigin),
        ),
        (
            "return bundle: peer",
            Rpc::ReturnLaneBundle,
            &peer,
            &mesh,
            None,
            Peer(C::DispatchPeer),
        ),
        (
            "cancel: device",
            Rpc::CancelDispatch,
            &device,
            &tls,
            Some(&rw),
            Allow,
        ),
        (
            "run cmd: device",
            Rpc::RunRemoteCommand,
            &device,
            &tls,
            Some(&full),
            Deny,
        ),
        (
            "run cmd: peer",
            Rpc::RunRemoteCommand,
            &peer,
            &mesh,
            None,
            Peer(C::CommandOrigin),
        ),
        (
            "logs: device",
            Rpc::StreamRemoteCommandLogs,
            &device,
            &tls,
            Some(&logs_only),
            AllowWithProof(Proof::ReadProof),
        ),
        (
            "push lease: peer",
            Rpc::PushCredentialLease,
            &peer,
            &mesh,
            None,
            Peer(C::CredentialOwner),
        ),
        (
            "revoke lease: owner",
            Rpc::RevokeTokenLease,
            &owner,
            &uds,
            None,
            Allow,
        ),
        (
            "push lease: owner",
            Rpc::PushCredentialLease,
            &owner,
            &uds,
            None,
            Deny,
        ),
        (
            "access token: peer",
            Rpc::RequestAccessToken,
            &peer,
            &mesh,
            None,
            Peer(C::ActiveGrant),
        ),
        (
            "activate: peer",
            Rpc::ActivateCredentialOwner,
            &peer,
            &mesh,
            None,
            Peer(C::PinnedOldOwner),
        ),
        (
            "activate: owner",
            Rpc::ActivateCredentialOwner,
            &owner,
            &uds,
            None,
            Deny,
        ),
        (
            "grants: device",
            Rpc::ListCredentialGrants,
            &device,
            &tls,
            Some(&credentials_only),
            Allow,
        ),
        (
            "grants: device no scope",
            Rpc::ListCredentialGrants,
            &device,
            &tls,
            Some(&read_only),
            Deny,
        ),
        (
            "new rpc: agent",
            Rpc::CancelDispatch,
            &agent,
            &uds,
            None,
            Deny,
        ),
        (
            "new rpc: legacy",
            Rpc::ListCredentialGrants,
            &device,
            &tls,
            None,
            Deny,
        ),
    ];
    for (name, rpc, actor, ctx, grant, expected) in rows {
        assert_eq!(check(rpc, actor, ctx, grant), expected, "{name}");
    }
}

#[test]
fn peer_identity_is_bound_to_the_connection() {
    let mesh = peer_ctx(Transport::MeshNoise);
    let spoofed = Actor::device("peer:env-c", "peer:env-c");
    assert_eq!(
        check(Rpc::DeliverPeerMessage, &spoofed, &mesh, None),
        Verdict::Deny
    );
    let over_tls = peer_ctx(Transport::Tls);
    assert_eq!(
        check(Rpc::DeliverPeerMessage, &peer_actor(), &over_tls, None),
        Verdict::Deny
    );
    let bare = ctx(Transport::MeshNoise);
    assert_eq!(
        check(Rpc::DeliverPeerMessage, &peer_actor(), &bare, None),
        Verdict::Deny
    );
    let device_on_mesh = Actor::device("owner", "phone");
    assert_eq!(
        check(
            Rpc::ExistingRead,
            &device_on_mesh,
            &mesh,
            Some(&grant(&[Scope::Read]))
        ),
        Verdict::Deny
    );
}

#[test]
fn revoked_or_mismatched_grant_is_refused() {
    let tls = ctx(Transport::Tls);
    let device = Actor::device("owner", "phone");
    let revoked = DeviceGrant {
        revoked: true,
        ..grant(&Scope::ALL)
    };
    assert_eq!(
        check(Rpc::ExistingRead, &device, &tls, Some(&revoked)),
        Verdict::Deny
    );
    let other = Actor::device("owner", "tablet");
    assert_eq!(
        check(Rpc::ExistingRead, &other, &tls, Some(&grant(&Scope::ALL))),
        Verdict::Delegate,
        "a grant for another device is ignored, leaving the legacy path"
    );
    assert_eq!(
        check(
            Rpc::ExistingRead,
            &device,
            &ctx(Transport::Plaintext),
            Some(&grant(&Scope::ALL))
        ),
        Verdict::Deny
    );
}

#[test]
fn command_methods_classify() {
    assert_eq!(Rpc::command("AnswerRequestRequest"), Rpc::AnswerRequest);
    assert_eq!(
        Rpc::command("DeliverPeerMessageRequest"),
        Rpc::DeliverPeerMessage
    );
    assert_eq!(Rpc::command("AcquireLeaseRequest"), Rpc::AcquireLease);
    assert_eq!(Rpc::command("SendRequest"), Rpc::ExistingCommand);
}

#[test]
fn grants_bind_to_principal_static_and_the_d_transports() {
    let device = Actor::device("owner", "phone");
    let full = grant(&Scope::ALL);
    for transport in [Transport::Uds, Transport::Loopback, Transport::Plaintext] {
        assert_eq!(
            check(Rpc::ExistingRead, &device, &ctx(transport), Some(&full)),
            Verdict::Deny,
            "{transport:?} is outside S3's D column"
        );
    }
    let other_principal = Actor::device("mallory", "phone");
    assert_eq!(
        check(
            Rpc::ExistingRead,
            &other_principal,
            &ctx(Transport::Tls),
            Some(&full)
        ),
        Verdict::Deny
    );
    let wrong_static = ConnCtx {
        device_static: Some([3; 32]),
        ..ctx(Transport::CoordNoise)
    };
    assert_eq!(
        check(Rpc::ExistingRead, &device, &wrong_static, Some(&full)),
        Verdict::Deny
    );
    let unbound_coord = ctx(Transport::CoordNoise);
    assert_eq!(
        check(Rpc::ExistingRead, &device, &unbound_coord, Some(&full)),
        Verdict::Deny
    );
}

#[test]
fn writer_admission_matches_the_current_pin_then_the_holder() {
    use chrono::TimeZone;
    let mut state = DaemonState::default();
    let peer = peer_actor();
    let ctx_a = peer_ctx(Transport::MeshNoise);
    let acquire = v1::AcquireLeaseRequest {
        holder_id: "d1".into(),
        ..Default::default()
    };
    let command = PeerCommand::extract(&peer, &ctx_a, &acquire).expect("peer");
    assert_eq!(command.noise_static, Some([7; 32]));
    let unbound = PeerCommand::extract(&peer, &ctx(Transport::MeshNoise), &acquire);
    let deliver = PeerCommand::extract(&peer, &ctx_a, &v1::DeliverPeerMessageRequest::default());
    assert_eq!(
        PeerCommand::extract(&Actor::owner(), &ctx_a, &acquire),
        None
    );
    let outcome = crate::storage::run_detached(
        &mut state,
        "env",
        chrono::Utc.timestamp_opt(0, 0).unwrap(),
        |tx| {
            let sql = tx.sql();
            let admit = |command: Option<&PeerCommand>, actor: &Actor| {
                pre_replay(sql, actor, command).map_err(|status| status.code())
            };
            let fresh = |command: Option<&PeerCommand>| {
                fresh_peer(sql, tx.state(), command).map_err(|status| status.code())
            };
            let pin = |key: u8| {
                sql.execute(
                    "INSERT INTO mesh_peer_pins (env_id, ed25519_pub, noise_x25519_pub, sealing_x25519_pub, linked_at)
                     VALUES ('env-b', zeroblob(32), ?1, zeroblob(32), 1)
                     ON CONFLICT (env_id) DO UPDATE SET noise_x25519_pub = excluded.noise_x25519_pub",
                    params![[key; 32]],
                )
                .expect("pin");
            };
            let unpinned = admit(Some(&command), &peer);
            pin(7);
            let pinned = admit(Some(&command), &peer);
            let no_static = admit(unbound.as_ref(), &peer);
            let foreign_holder = fresh(Some(&command));
            sql.execute(
                "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id, lease_expires_at, state, last_contact_ms)
                 VALUES ('d1', 'r', 't', 's', 'env-b', 0, 'running', 0)",
                [],
            )
            .expect("dispatch");
            let held = fresh(Some(&command));
            pin(8);
            let rotated = admit(Some(&command), &peer);
            let unenforced = admit(deliver.as_ref(), &peer);
            sql.execute(
                "INSERT INTO device_keys VALUES ('phone', 'owner', zeroblob(32), zeroblob(32), x'00', '[]', 1, 1)",
                [],
            )
            .expect("grant");
            let revoked_device = admit(None, &Actor::device("owner", "phone"));
            let legacy = admit(None, &Actor::device("owner", "tablet"));
            Ok([
                unpinned.map(|_| ()),
                pinned.map(|_| ()),
                no_static.map(|_| ()),
                foreign_holder,
                held,
                rotated.map(|_| ()),
                unenforced.map(|_| ()),
                revoked_device.map(|_| ()),
                legacy.map(|_| ()),
            ])
        },
    )
    .expect("ledger")
    .expect("decide");
    let denied = Err(tonic::Code::PermissionDenied);
    assert_eq!(
        outcome,
        [
            denied,
            Ok(()),
            denied,
            denied,
            Ok(()),
            denied,
            denied,
            denied,
            Ok(())
        ],
        "unpinned, pinned, no static, foreign holder, held, rotated to B, unenforced, revoked grant, legacy"
    );
}
