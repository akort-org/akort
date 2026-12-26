//! S3 authorization table; it only narrows, so existing RPCs `Delegate` to the unchanged `authz.rs`.

use std::any::Any;

use rusqlite::{Connection, OptionalExtension, params};
use tonic::Status;

use super::{ConnCtx, DeviceGrant, PEER_DEVICE_PREFIX, Scope, Transport};
use crate::authz::ActorKind;
use crate::daemon::Actor;
use crate::state::DaemonState;
use crate::v1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rpc {
    /// Every pre-mesh list/get RPC.
    ExistingRead,
    /// Every pre-mesh command RPC not named below.
    ExistingCommand,
    /// Browser-binding reads (`ListTabBindings`, `InvokeBrowserTool`); the only reads a bridge credential reaches.
    BrowserRead,
    /// `BindTab` / `UnbindTab`; the only commands a bridge credential reaches.
    BrowserCommand,
    AnswerRequest,
    DeliverPeerMessage,
    AcquireLease,
    ReleaseLease,
    SyncEvents,
    CreatePairingOffer,
    SetCredentialShare,
    TransferCredentialOwner,
    ForceFenceDispatch,
    PairStart,
    PairFinish,
    GetHostPins,
    ForwardSignedCommand,
    ForwardSignedRead,
    IssueReadChallenge,
    NegotiateBundleRefs,
    StreamGitBundle,
    StartRemoteLane,
    RenewDispatchLease,
    ReturnLaneBundle,
    CancelDispatch,
    RunRemoteCommand,
    StreamRemoteCommandLogs,
    PushCredentialLease,
    RevokeTokenLease,
    RequestAccessToken,
    ActivateCredentialOwner,
    ListCredentialGrants,
    /// `AttachDesktop`: the Owner on local IPC only, which loopback TCP is not.
    AttachDesktop,
}

impl Rpc {
    /// Classifies a ledger command by its `Command::METHOD`.
    pub fn command(method: &str) -> Self {
        match method {
            "AnswerRequestRequest" => Rpc::AnswerRequest,
            "DeliverPeerMessageRequest" => Rpc::DeliverPeerMessage,
            "AcquireLeaseRequest" => Rpc::AcquireLease,
            "ReleaseLeaseRequest" => Rpc::ReleaseLease,
            "BindTabRequest" | "UnbindTabRequest" => Rpc::BrowserCommand,
            _ => Rpc::ExistingCommand,
        }
    }

    pub const fn is_existing(self) -> bool {
        matches!(
            self,
            Rpc::ExistingRead
                | Rpc::ExistingCommand
                | Rpc::BrowserRead
                | Rpc::BrowserCommand
                | Rpc::AnswerRequest
                | Rpc::DeliverPeerMessage
                | Rpc::AcquireLease
                | Rpc::ReleaseLease
                | Rpc::SyncEvents
        )
    }

    pub const fn is_pre_auth(self) -> bool {
        matches!(self, Rpc::PairStart | Rpc::PairFinish | Rpc::GetHostPins)
    }
}

/// A proof the handler must still verify against `ConnCtx.binding` (S5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proof {
    /// A remote device's `read_proof` on each (re)subscribe or log read.
    ReadProof,
    /// T8 gateway-ingress checks on a forwarded command envelope.
    GatewayIngress,
    /// `gateway_read_proof` on every gateway read, hit or miss.
    GatewayReadProof,
}

impl Proof {
    /// Flip to `true` only in the lane that verifies the proof; until then the verdict fails closed.
    pub const fn is_enforced(self) -> bool {
        match self {
            Proof::GatewayIngress | Proof::ReadProof | Proof::GatewayReadProof => true,
        }
    }
}

/// The peer-side condition the handler must prove from ledger state before acting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerCondition {
    EnvelopeOrigin,
    LeaseHolderIsPeerDispatch,
    ForwardedDeviceProof,
    RelayingGateway,
    RelayingDestinationProof,
    RelayingForDevice,
    DispatchOrigin,
    DispatchPeer,
    CommandOrigin,
    CredentialOwner,
    ActiveGrant,
    PinnedOldOwner,
}

impl PeerCondition {
    /// Flip to `true` only in the lane that enforces the condition; until then the verdict fails closed.
    pub const fn is_enforced(self) -> bool {
        match self {
            PeerCondition::EnvelopeOrigin
            | PeerCondition::LeaseHolderIsPeerDispatch
            | PeerCondition::RelayingGateway
            | PeerCondition::CredentialOwner
            | PeerCondition::ActiveGrant
            | PeerCondition::PinnedOldOwner
            | PeerCondition::RelayingDestinationProof
            | PeerCondition::RelayingForDevice
            | PeerCondition::ForwardedDeviceProof
            | PeerCondition::DispatchOrigin
            | PeerCondition::CommandOrigin
            | PeerCondition::DispatchPeer => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Run the existing `authz.rs` path unchanged.
    Delegate,
    Allow,
    AllowWithProof(Proof),
    /// Unauthenticated pairing entry; the handler runs lockout first.
    PreAuth,
    Peer(PeerCondition),
    Deny,
}

impl Verdict {
    /// Conditional verdicts nobody enforces yet are refused, never passed through.
    pub fn into_result(self) -> Result<Self, Status> {
        match self {
            Verdict::Deny => Err(Status::permission_denied("denied by mesh policy")),
            Verdict::Peer(condition) if !condition.is_enforced() => Err(Status::permission_denied(
                format!("mesh condition {condition:?} is not enforced on this host"),
            )),
            Verdict::AllowWithProof(proof) if !proof.is_enforced() => {
                Err(Status::permission_denied(format!(
                    "mesh proof {proof:?} is not verified on this host"
                )))
            }
            verdict => Ok(verdict),
        }
    }
}

enum Caller<'a> {
    Owner,
    Agent,
    Bridge,
    Peer,
    PairedDevice(&'a DeviceGrant),
    LegacyDevice,
    Refused,
}

fn classify<'a>(actor: &Actor, ctx: &'a ConnCtx, grant: Option<&'a DeviceGrant>) -> Caller<'a> {
    let peer_transport = matches!(ctx.transport, Transport::MeshNoise | Transport::CoordNoise);
    if actor.device.starts_with(PEER_DEVICE_PREFIX) {
        return match &ctx.mesh_peer {
            Some(peer)
                if peer_transport
                    && peer.device_id() == actor.device
                    && peer.device_id() == actor.principal =>
            {
                Caller::Peer
            }
            _ => Caller::Refused,
        };
    }
    if ctx.transport == Transport::MeshNoise || ctx.mesh_peer.is_some() {
        return Caller::Refused;
    }
    match &actor.kind {
        ActorKind::Agent { .. } => Caller::Agent,
        ActorKind::Bridge { .. } if ctx.transport == Transport::Uds => Caller::Bridge,
        ActorKind::Bridge { .. } => Caller::Refused,
        ActorKind::Owner if ctx.is_owner_channel() => Caller::Owner,
        ActorKind::Owner => Caller::Refused,
        ActorKind::Device => match grant.filter(|grant| grant.device_id == actor.device) {
            Some(grant) if grant_binds(grant, actor, ctx) => Caller::PairedDevice(grant),
            Some(_) => Caller::Refused,
            None => match ctx.transport {
                Transport::Uds | Transport::Loopback | Transport::Tls | Transport::Plaintext => {
                    Caller::LegacyDevice
                }
                Transport::MeshNoise | Transport::CoordNoise => Caller::Refused,
            },
        },
    }
}

/// S3's D column: an unrevoked grant for this principal over TLS, or over CoordNoise with its own static.
fn grant_binds(grant: &DeviceGrant, actor: &Actor, ctx: &ConnCtx) -> bool {
    let transport = match ctx.transport {
        Transport::Tls => ctx.device_static.is_none(),
        Transport::CoordNoise => ctx.device_static == Some(grant.x25519_pub),
        Transport::Uds | Transport::Loopback | Transport::MeshNoise | Transport::Plaintext => false,
    };
    transport && !grant.revoked && grant.principal_id == actor.principal
}

/// Pairing entry points: any transport except plaintext on a non-loopback address.
pub fn pre_auth(rpc: Rpc, ctx: &ConnCtx) -> Verdict {
    match rpc.is_pre_auth() && ctx.transport != Transport::Plaintext {
        true => Verdict::PreAuth,
        false => Verdict::Deny,
    }
}

/// `server.rs` calls this before every handler; `grant` is the caller's `device_keys` row, if any.
pub fn check(rpc: Rpc, actor: &Actor, ctx: &ConnCtx, grant: Option<&DeviceGrant>) -> Verdict {
    if matches!(actor.kind, ActorKind::Bridge { .. }) && rpc.is_pre_auth() {
        return Verdict::Deny;
    }
    if rpc.is_pre_auth() {
        return pre_auth(rpc, ctx);
    }
    match classify(actor, ctx, grant) {
        Caller::Refused => Verdict::Deny,
        Caller::Agent | Caller::LegacyDevice => match rpc {
            Rpc::DeliverPeerMessage => Verdict::Deny,
            rpc if rpc.is_existing() => Verdict::Delegate,
            _ => Verdict::Deny,
        },
        Caller::Bridge => match rpc {
            Rpc::BrowserRead | Rpc::BrowserCommand => Verdict::Delegate,
            _ => Verdict::Deny,
        },
        Caller::Owner if rpc == Rpc::AttachDesktop => match ctx.transport {
            Transport::Uds => Verdict::Allow,
            _ => Verdict::Deny,
        },
        Caller::Owner => owner(rpc),
        Caller::PairedDevice(grant) => paired_device(rpc, grant),
        Caller::Peer => peer(rpc),
    }
}

fn owner(rpc: Rpc) -> Verdict {
    match rpc {
        Rpc::DeliverPeerMessage => Verdict::Deny,
        rpc if rpc.is_existing() => Verdict::Delegate,
        Rpc::CreatePairingOffer
        | Rpc::SetCredentialShare
        | Rpc::TransferCredentialOwner
        | Rpc::ForceFenceDispatch
        | Rpc::ForwardSignedCommand
        | Rpc::ForwardSignedRead
        | Rpc::CancelDispatch
        | Rpc::StreamRemoteCommandLogs
        | Rpc::RevokeTokenLease
        | Rpc::ListCredentialGrants => Verdict::Allow,
        _ => Verdict::Deny,
    }
}

fn paired_device(rpc: Rpc, grant: &DeviceGrant) -> Verdict {
    let (scopes, verdict): (&[Scope], Verdict) = match rpc {
        Rpc::ExistingRead | Rpc::BrowserRead => (&[Scope::Read], Verdict::Delegate),
        Rpc::ExistingCommand | Rpc::BrowserCommand | Rpc::AcquireLease | Rpc::ReleaseLease => {
            (&[Scope::Write], Verdict::Delegate)
        }
        Rpc::AnswerRequest => (&[Scope::Answer], Verdict::Delegate),
        Rpc::SyncEvents => (&[Scope::Read], Verdict::AllowWithProof(Proof::ReadProof)),
        Rpc::CancelDispatch => (&[Scope::Write], Verdict::Allow),
        Rpc::ForwardSignedCommand => (
            &[Scope::Write, Scope::Forward],
            Verdict::AllowWithProof(Proof::GatewayIngress),
        ),
        Rpc::ForwardSignedRead => (
            &[Scope::Read, Scope::Forward],
            Verdict::AllowWithProof(Proof::GatewayReadProof),
        ),
        Rpc::IssueReadChallenge => (&[Scope::Read], Verdict::Allow),
        Rpc::StreamRemoteCommandLogs => (&[Scope::Logs], Verdict::AllowWithProof(Proof::ReadProof)),
        Rpc::ListCredentialGrants => (&[Scope::CredentialsRead], Verdict::Allow),
        _ => return Verdict::Deny,
    };
    match scopes.iter().all(|scope| grant.scopes.contains(*scope)) {
        true => verdict,
        false => Verdict::Deny,
    }
}

fn peer(rpc: Rpc) -> Verdict {
    use PeerCondition as C;
    let condition = match rpc {
        Rpc::DeliverPeerMessage => C::EnvelopeOrigin,
        Rpc::AcquireLease | Rpc::ReleaseLease => C::LeaseHolderIsPeerDispatch,
        Rpc::SyncEvents => C::ForwardedDeviceProof,
        Rpc::ForwardSignedCommand => C::RelayingGateway,
        Rpc::ForwardSignedRead => C::RelayingDestinationProof,
        Rpc::IssueReadChallenge => C::RelayingForDevice,
        Rpc::NegotiateBundleRefs
        | Rpc::StreamGitBundle
        | Rpc::StartRemoteLane
        | Rpc::RenewDispatchLease
        | Rpc::CancelDispatch => C::DispatchOrigin,
        Rpc::ReturnLaneBundle => C::DispatchPeer,
        Rpc::RunRemoteCommand | Rpc::StreamRemoteCommandLogs => C::CommandOrigin,
        Rpc::PushCredentialLease | Rpc::RevokeTokenLease => C::CredentialOwner,
        Rpc::RequestAccessToken => C::ActiveGrant,
        Rpc::ActivateCredentialOwner => C::PinnedOldOwner,
        _ => return Verdict::Deny,
    };
    Verdict::Peer(condition)
}

/// What a peer command must prove inside the writer, extracted before the request is consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerCommand {
    pub env_id: String,
    /// The IK static this connection proved; the writer re-matches it against the current pin.
    pub noise_static: Option<[u8; 32]>,
    pub kind: PeerCommandKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerCommandKind {
    AcquireLease {
        holder_id: String,
    },
    ReleaseLease {
        lease_id: String,
    },
    /// The encoded request; its envelope is verified against the live pin before replay.
    DeliverPeerMessage {
        request: Vec<u8>,
    },
    /// S3 "peer == command origin": the caller is the dispatch's origin at its current fence tuple.
    RunRemoteCommand {
        command_id: String,
        dispatch_id: String,
        dispatch_fence: u64,
    },
    Unenforced,
}

impl PeerCommand {
    /// `None` for non-peer actors; the static comes only from a `ConnCtx` naming the same env.
    pub fn extract(actor: &Actor, ctx: &ConnCtx, request: &dyn Any) -> Option<Self> {
        let env_id = actor.device.strip_prefix(PEER_DEVICE_PREFIX)?.to_owned();
        let noise_static = ctx
            .mesh_peer
            .as_ref()
            .filter(|peer| peer.env_id == env_id)
            .map(|peer| peer.noise_static);
        let kind = if let Some(acquire) = request.downcast_ref::<v1::AcquireLeaseRequest>() {
            PeerCommandKind::AcquireLease {
                holder_id: acquire.holder_id.clone(),
            }
        } else if let Some(release) = request.downcast_ref::<v1::ReleaseLeaseRequest>() {
            PeerCommandKind::ReleaseLease {
                lease_id: release.lease_id.clone(),
            }
        } else if let Some(run) = request.downcast_ref::<v1::RunRemoteCommandRequest>() {
            PeerCommandKind::RunRemoteCommand {
                command_id: run.command_id.clone(),
                dispatch_id: run.dispatch_id.clone(),
                dispatch_fence: run.dispatch_fence,
            }
        } else if let Some(deliver) = request.downcast_ref::<v1::DeliverPeerMessageRequest>() {
            PeerCommandKind::DeliverPeerMessage {
                request: prost::Message::encode_to_vec(deliver),
            }
        } else {
            PeerCommandKind::Unenforced
        };
        Some(Self {
            env_id,
            noise_static,
            kind,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreReplay {
    /// Continue with the existing `authz.rs` checks.
    Continue,
    /// A peer whose live pin matched; `authz.rs` has no notion of peers.
    Settled,
}

fn sql_denied(_: rusqlite::Error) -> Status {
    Status::internal("mesh admission query failed")
}

/// Before receipt replay: the peer's proven static is its current unrevoked pin; a device grant is live.
pub fn pre_replay(
    sql: &Connection,
    actor: &Actor,
    peer: Option<&PeerCommand>,
) -> Result<PreReplay, Status> {
    let Some(peer) = peer else {
        let revoked: Option<bool> = sql
            .query_row(
                "SELECT revoked FROM device_keys WHERE device_id = ?1",
                params![actor.device],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_denied)?;
        return match revoked {
            Some(true) => Err(Status::permission_denied("device grant revoked")),
            _ => Ok(PreReplay::Continue),
        };
    };
    if peer.kind == PeerCommandKind::Unenforced {
        return Err(Status::permission_denied(
            "mesh condition is not enforced for this peer command",
        ));
    }
    let noise_static = peer
        .noise_static
        .ok_or_else(|| Status::permission_denied("peer command lacks a verified static key"))?;
    let pinned: bool = sql
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM mesh_peer_pins
             WHERE env_id = ?1 AND noise_x25519_pub = ?2 AND revoked = 0)",
            params![peer.env_id, noise_static],
            |row| row.get(0),
        )
        .map_err(sql_denied)?;
    if !pinned {
        return Err(Status::permission_denied(
            "peer static key is not the current pin",
        ));
    }
    if let PeerCommandKind::DeliverPeerMessage { request } = &peer.kind {
        let denied = || Status::permission_denied("peer envelope is not signed by this peer");
        let request = <v1::DeliverPeerMessageRequest as prost::Message>::decode(request.as_slice())
            .map_err(|_| denied())?;
        crate::remote::verify_peer_envelope_signature(sql, &actor.device, &request)
            .map_err(|_| denied())?;
    }
    Ok(PreReplay::Settled)
}

/// Only on fresh execution (after a replay miss): the lease holder is this peer's dispatch.
pub fn fresh_peer(
    sql: &Connection,
    state: &DaemonState,
    peer: Option<&PeerCommand>,
) -> Result<(), Status> {
    let Some(peer) = peer else {
        return Ok(());
    };
    let holder_id = match &peer.kind {
        PeerCommandKind::AcquireLease { holder_id } => holder_id.clone(),
        PeerCommandKind::ReleaseLease { lease_id } => state
            .get::<v1::Lease>(lease_id)
            .map(|lease| lease.holder_id.clone())
            .ok_or_else(|| Status::permission_denied("lease is not held by a peer dispatch"))?,
        PeerCommandKind::DeliverPeerMessage { .. } => return Ok(()),
        PeerCommandKind::RunRemoteCommand {
            command_id,
            dispatch_id,
            dispatch_fence,
        } => {
            let denied =
                |why: &str| Status::permission_denied(format!("remote command refused: {why}"));
            let current = super::peer_lane::current_fence(sql, dispatch_id)
                .map_err(|_| Status::internal("mesh admission query failed"))?;
            match current {
                Some((origin, _epoch, fence)) if origin == peer.env_id => {
                    if fence != *dispatch_fence {
                        return Err(denied("stale fence"));
                    }
                }
                _ => return Err(denied("caller is not this dispatch's origin")),
            }
            let owner: Option<String> = sql
                .query_row(
                    "SELECT peer_env_id FROM remote_commands WHERE command_id = ?1",
                    params![command_id],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_denied)?;
            return match owner {
                Some(owner) if owner != peer.env_id => {
                    Err(denied("command id belongs to another origin"))
                }
                _ => Ok(()),
            };
        }
        PeerCommandKind::Unenforced => {
            return Err(Status::permission_denied(
                "mesh condition is not enforced for this peer command",
            ));
        }
    };
    let holder_is_dispatch: bool = sql
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM dispatch_worktrees WHERE dispatch_id = ?1 AND origin_env_id = ?2)",
            params![holder_id, peer.env_id],
            |row| row.get(0),
        )
        .map_err(sql_denied)?;
    match holder_is_dispatch {
        true => Ok(()),
        false => Err(Status::permission_denied(
            "lease holder is not this peer's dispatch",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::{ChannelBinding, Locality, MeshPeer, ScopeSet};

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
            device: crate::authz::bridge_device_id("tok"),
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
    ];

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

    #[test]
    fn only_the_owner_on_local_ipc_attaches_a_desktop() {
        let attach = |actor: &Actor, conn: &ConnCtx, grant: Option<&DeviceGrant>| {
            check(Rpc::AttachDesktop, actor, conn, grant)
        };
        let uds = ctx(Transport::Uds);
        assert_eq!(attach(&Actor::owner(), &uds, None), Verdict::Allow);
        for transport in [
            Transport::Loopback,
            Transport::Tls,
            Transport::Plaintext,
            Transport::CoordNoise,
            Transport::MeshNoise,
        ] {
            assert_eq!(
                attach(&Actor::owner(), &ctx(transport), None),
                Verdict::Deny,
                "owner over {transport:?}"
            );
        }
        let phone = Actor::device("owner", "phone");
        for actor in [agent(), bridge_actor(), phone.clone(), peer_actor()] {
            assert_eq!(attach(&actor, &uds, None), Verdict::Deny, "{actor:?}");
        }
        let full = grant(&Scope::ALL);
        assert_eq!(
            attach(&phone, &ctx(Transport::Tls), Some(&full)),
            Verdict::Deny
        );
        assert_eq!(
            attach(&peer_actor(), &peer_ctx(Transport::MeshNoise), None),
            Verdict::Deny
        );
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
    fn every_peer_condition_is_enforced_once_its_handler_reproves_it() {
        use PeerCondition as C;
        for condition in [
            C::EnvelopeOrigin,
            C::DispatchOrigin,
            C::DispatchPeer,
            C::CommandOrigin,
            C::RelayingDestinationProof,
            C::RelayingGateway,
            C::RelayingForDevice,
            C::ForwardedDeviceProof,
        ] {
            assert!(
                Verdict::Peer(condition).into_result().is_ok(),
                "{condition:?}"
            );
        }
        assert!(
            Verdict::AllowWithProof(Proof::GatewayReadProof)
                .into_result()
                .is_ok()
        );
        assert_eq!(
            Verdict::Peer(PeerCondition::LeaseHolderIsPeerDispatch)
                .into_result()
                .ok(),
            Some(Verdict::Peer(PeerCondition::LeaseHolderIsPeerDispatch))
        );
        assert_eq!(
            Verdict::Delegate.into_result().ok(),
            Some(Verdict::Delegate)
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
        let deliver =
            PeerCommand::extract(&peer, &ctx_a, &v1::DeliverPeerMessageRequest::default());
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
}
