//! S3 authorization table; it only narrows, so existing RPCs `Delegate` to the unchanged `authz.rs`.

use std::any::Any;

use rusqlite::{Connection, OptionalExtension, params};
use tonic::Status;

use super::{ConnCtx, DeviceGrant, PEER_DEVICE_PREFIX, Scope, Transport};
use crate::identity::{Actor, ActorKind};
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
    /// `StoreAccountSecret`: the Owner on local IPC only, which loopback TCP is not.
    StoreAccountSecret,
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

    /// Serves only links between daemons, so it is refused while they are held back. No wildcard: classify every new RPC.
    pub const fn needs_peer_daemon(self) -> bool {
        match self {
            Rpc::DeliverPeerMessage
            | Rpc::SetCredentialShare
            | Rpc::TransferCredentialOwner
            | Rpc::ForceFenceDispatch
            | Rpc::ForwardSignedCommand
            | Rpc::ForwardSignedRead
            | Rpc::NegotiateBundleRefs
            | Rpc::StreamGitBundle
            | Rpc::StartRemoteLane
            | Rpc::RenewDispatchLease
            | Rpc::ReturnLaneBundle
            | Rpc::CancelDispatch
            | Rpc::RunRemoteCommand
            | Rpc::StreamRemoteCommandLogs
            | Rpc::PushCredentialLease
            | Rpc::RevokeTokenLease
            | Rpc::RequestAccessToken
            | Rpc::ActivateCredentialOwner
            | Rpc::ListCredentialGrants => true,
            Rpc::ExistingRead
            | Rpc::ExistingCommand
            | Rpc::BrowserRead
            | Rpc::BrowserCommand
            | Rpc::AnswerRequest
            | Rpc::AcquireLease
            | Rpc::ReleaseLease
            | Rpc::SyncEvents
            | Rpc::CreatePairingOffer
            | Rpc::PairStart
            | Rpc::PairFinish
            | Rpc::GetHostPins
            | Rpc::IssueReadChallenge
            | Rpc::AttachDesktop
            | Rpc::StoreAccountSecret => false,
        }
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
    /// `Deny` as an error; a conditional verdict passes through for its handler to prove.
    pub fn into_result(self) -> Result<Self, Status> {
        match self {
            Verdict::Deny => Err(Status::permission_denied("denied by mesh policy")),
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
        Caller::Owner if matches!(rpc, Rpc::AttachDesktop | Rpc::StoreAccountSecret) => {
            match ctx.transport {
                Transport::Uds => Verdict::Allow,
                _ => Verdict::Deny,
            }
        }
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
        super::peer_envelope::verify_peer_envelope_signature(sql, &actor.device, &request)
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
mod tests;
