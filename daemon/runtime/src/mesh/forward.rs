//! T8 · S5 signed command forwarding; gateway-ingress and destination checks stay separate.
//!
//! The gateway only filters: it never decodes the payload and grants no authority. The
//! destination re-proves everything from its own pins and `device_keys` inside the writer,
//! before receipt replay, then runs the command as the signing device.

use std::sync::Arc;

use akort_mesh::canon;
use rusqlite::{Connection, OptionalExtension, params};
use tonic::{Request, Status};

use super::policy::{self, Proof, Rpc, Verdict};
use super::{ConnCtx, DispatchState, MeshPeer, MeshRuntime, Scope, ScopeSet, Transport, conn_ctx};
use crate::authz;
use crate::daemon::{AkortDaemon, AuthorizeCheck, Command, CommandIdentity};
use crate::identity::{Actor, PeerTransport};
use crate::mesh::DaemonCore;
use crate::server::{ACTOR_HEADER, CREDENTIAL_HEADER, DEVICE_HEADER};
use crate::state::DaemonState;
use crate::storage::{CommandEnvelope, PreReplayGuard};
use crate::v1;

pub const MAX_PAYLOAD_BYTES: usize = 1 << 20;
pub const MAX_TTL_MS: u64 = 5 * 60 * 1000;

fn denied(reason: impl Into<String>) -> Status {
    Status::permission_denied(reason.into())
}

fn expires_at_ms(envelope: &v1::ForwardedCommandEnvelope) -> Result<u64, Status> {
    let expires_at = envelope
        .expires_at
        .as_ref()
        .ok_or_else(|| denied("forwarded command has no expiry"))?;
    canon::timestamp_ms(expires_at)
        .map_err(|err| denied(format!("forwarded command expiry: {err}")))
}

fn now_ms(runtime: &MeshRuntime) -> u64 {
    u64::try_from(runtime.clock().now_ms()).unwrap_or(0)
}

/// The `akort-fwd-cmd-v1` message; the digest field must match the payload it travels with.
fn signed_message(
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<canon::CanonicalMessage, Status> {
    if envelope.canonical_command_sha256 != canon::sha256(&envelope.command_payload) {
        return Err(denied(
            "forwarded command digest does not match its payload",
        ));
    }
    Ok(canon::forwarded_command(&canon::ForwardedCommandFields {
        device_id: &envelope.device_id,
        principal_id: &envelope.principal_id,
        target_env_id: &envelope.target_env_id,
        method: &envelope.method,
        payload: &envelope.command_payload,
        client_request_id: &envelope.client_request_id,
        owner_epoch: envelope.owner_epoch,
        dispatch_fence: envelope.dispatch_fence,
        operation_scope: &envelope.operation_scope,
        expires_at_ms: expires_at_ms(envelope)?,
    }))
}

fn verify_signature(
    envelope: &v1::ForwardedCommandEnvelope,
    ed25519_pub: &[u8],
) -> Result<(), Status> {
    canon::verify(
        ed25519_pub,
        &signed_message(envelope)?,
        &envelope.device_ed25519_sig,
    )
    .map_err(|_| denied("forwarded command signature does not verify"))
}

/// The one scope a forwarded command may claim (by `Command::METHOD`); `operation_scope` must name it.
fn required_scope(command_method: &str) -> Scope {
    match Rpc::command(command_method) {
        Rpc::AnswerRequest => Scope::Answer,
        _ => Scope::Write,
    }
}

/// S5 gateway ingress, before relaying byte-for-byte. A filter only: it never decodes the payload.
pub fn check_gateway_ingress(
    runtime: &MeshRuntime,
    actor: &Actor,
    ctx: &ConnCtx,
    self_env_id: &str,
    target_pinned: bool,
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<(), Status> {
    let caller_grant = runtime.device_grant(&actor.device);
    match policy::check(
        Rpc::ForwardSignedCommand,
        actor,
        ctx,
        caller_grant.as_deref(),
    ) {
        Verdict::Allow => {}
        Verdict::AllowWithProof(Proof::GatewayIngress) => {
            if envelope.device_id != actor.device || envelope.principal_id != actor.principal {
                return Err(denied(
                    "forwarded command names a different device or principal",
                ));
            }
        }
        _ => return Err(denied("caller lacks the gateway forward scope")),
    }
    if envelope.target_env_id.is_empty() || envelope.target_env_id == self_env_id {
        return Err(denied("forward target must be a linked peer"));
    }
    if !target_pinned {
        return Err(denied("forward target is not a live pinned peer"));
    }
    let now = now_ms(runtime);
    let expires_at = expires_at_ms(envelope)?;
    if expires_at <= now || expires_at > now.saturating_add(MAX_TTL_MS) {
        return Err(denied(
            "forwarded command expiry is outside (now, now+5min]",
        ));
    }
    if envelope.command_payload.len() > MAX_PAYLOAD_BYTES {
        return Err(Status::invalid_argument(
            "forwarded command payload exceeds 1 MiB",
        ));
    }
    let device = runtime
        .device_grant(&envelope.device_id)
        .filter(|grant| !grant.revoked && grant.principal_id == envelope.principal_id)
        .ok_or_else(|| denied("forwarding device is not paired with this gateway"))?;
    verify_signature(envelope, &device.ed25519_pub)
}

fn sql_denied(_: rusqlite::Error) -> Status {
    Status::internal("forward admission query failed")
}

/// S5 destination checks, inside the writer before replay; every fact comes from this host's rows.
pub fn check_destination(
    sql: &Connection,
    state: &DaemonState,
    self_env_id: &str,
    now_ms: u64,
    relay: &MeshPeer,
    scope: Scope,
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<(), Status> {
    let pinned: bool = sql
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM mesh_peer_pins
             WHERE env_id = ?1 AND noise_x25519_pub = ?2 AND revoked = 0)",
            params![relay.env_id, relay.noise_static],
            |row| row.get(0),
        )
        .map_err(sql_denied)?;
    if !pinned {
        return Err(denied("relaying gateway is not a live pinned peer"));
    }
    let device: Option<(String, Vec<u8>, String, bool)> = sql
        .query_row(
            "SELECT principal_id, ed25519_pub, scopes_json, revoked FROM device_keys WHERE device_id = ?1",
            params![envelope.device_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sql_denied)?;
    let Some((principal_id, ed25519_pub, scopes_json, revoked)) = device else {
        return Err(denied("device holds no cert issued by this environment"));
    };
    if revoked {
        return Err(denied("device grant revoked"));
    }
    if principal_id != envelope.principal_id {
        return Err(denied("forwarded principal does not match the device cert"));
    }
    let scopes =
        ScopeSet::from_json(&scopes_json).map_err(|_| denied("device scopes unreadable"))?;
    if envelope.operation_scope != scope.as_str() || !scopes.contains(scope) {
        return Err(denied("forwarded command is outside the device cert scope"));
    }
    verify_signature(envelope, &ed25519_pub)?;
    if envelope.target_env_id != self_env_id {
        return Err(denied("forwarded command targets another environment"));
    }
    canon::check_unexpired(now_ms, expires_at_ms(envelope)?)
        .map_err(|_| denied("forwarded command expired"))?;
    check_fences(sql, state, envelope)
}

/// The signed `owner_epoch` is the meta target's (bound in `decode`); here it must be current.
/// A command on a lane with a non-terminal dispatch carries that dispatch's fence; any other carries 0.
fn check_fences(
    sql: &Connection,
    state: &DaemonState,
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<(), Status> {
    let target = envelope.meta.as_ref().and_then(|meta| meta.target.as_ref());
    let lane_id = target.and_then(|t| non_empty(t.node_id.as_ref()));
    let mission_id = target
        .and_then(|t| non_empty(t.mission_id.as_ref()))
        .map(str::to_owned)
        .or_else(|| {
            lane_id.and_then(|lane| state.internal.nodes.get(lane).map(|n| n.mission_id.clone()))
        });
    if let Some(mission) = mission_id
        .as_deref()
        .and_then(|id| state.internal.missions.get(id))
        && mission.owner_epoch != envelope.owner_epoch
    {
        return Err(denied("forwarded command owner_epoch is stale"));
    }
    let active = match lane_id {
        Some(lane) => match mission_id.as_deref() {
            Some(mission) => active_dispatch(sql, mission, lane)?,
            None => None,
        },
        None => None,
    };
    match active {
        Some((fence, epoch))
            if fence == envelope.dispatch_fence && epoch == envelope.owner_epoch =>
        {
            Ok(())
        }
        None if envelope.dispatch_fence == 0 => Ok(()),
        _ => Err(denied("forwarded command dispatch_fence is not current")),
    }
}

fn non_empty(value: Option<&String>) -> Option<&str> {
    value.map(String::as_str).filter(|v| !v.is_empty())
}

/// `(dispatch_fence, owner_epoch)` of the lane's one non-terminal dispatch; two at once is refused.
fn active_dispatch(
    sql: &Connection,
    mission_id: &str,
    lane_id: &str,
) -> Result<Option<(u64, u64)>, Status> {
    let states = DispatchState::ACTIVE
        .iter()
        .map(|state| format!("'{}'", state.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    let query = format!(
        "SELECT dispatch_fence, owner_epoch FROM remote_dispatches
         WHERE mission_id = ?1 AND lane_id = ?2 AND state IN ({states}) LIMIT 2"
    );
    let mut stmt = sql.prepare_cached(&query).map_err(sql_denied)?;
    let rows = stmt
        .query_map(params![mission_id, lane_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(sql_denied)?;
    match rows.as_slice() {
        [] => Ok(None),
        [(fence, epoch)] => Ok(Some((*fence as u64, *epoch as u64))),
        _ => Err(denied("lane has more than one active dispatch")),
    }
}

/// Decodes the payload under the signed method and binds its meta to the signed fields.
fn decode<C: Command + Default>(
    env_id: &str,
    envelope: &mut v1::ForwardedCommandEnvelope,
) -> Result<(C, CommandIdentity), Status> {
    if canon::sha256(&envelope.command_payload) != envelope.canonical_command_sha256.as_slice() {
        return Err(denied(
            "forwarded command digest does not match its payload",
        ));
    }
    let request = C::decode(envelope.command_payload.as_slice())
        .map_err(|_| denied("forwarded payload does not decode under its method"))?;
    let identity = request.identity(env_id)?;
    let bound = identity.request_id == envelope.client_request_id
        && identity.device.as_deref() == Some(envelope.device_id.as_str())
        && identity.target.environment_id == envelope.target_env_id
        && identity.target.owner_epoch == envelope.owner_epoch;
    let relayed_target = envelope.meta.as_ref().map(|meta| meta.target.as_ref());
    if !bound || relayed_target.is_some_and(|target| target != Some(&identity.target)) {
        return Err(denied(
            "forwarded payload meta does not match the signed envelope",
        ));
    }
    envelope.meta = Some(v1::CommandMeta {
        client_request_id: identity.request_id.clone(),
        target: Some(identity.target.clone()),
        device_id: envelope.device_id.clone(),
        ..Default::default()
    });
    Ok((request, identity))
}

async fn execute<C: Command + Default>(
    daemon: &Arc<AkortDaemon>,
    relay: MeshPeer,
    mut envelope: v1::ForwardedCommandEnvelope,
) -> Result<v1::Receipt, Status> {
    let env_id = daemon.environment_id().to_owned();
    let (request, identity) = decode::<C>(&env_id, &mut envelope)?;
    let actor = Actor::device(envelope.principal_id.clone(), envelope.device_id.clone());
    let action = request.auth_action(&identity);
    let ledger = CommandEnvelope {
        method: C::METHOD,
        actor: actor.principal.clone(),
        device: actor.device.clone(),
        request_id: identity.request_id,
        target: Some(identity.target.clone()),
        request: request.idempotency_bytes(),
        redacted_request: request.ledger_bytes(),
    };
    let runtime = daemon.mesh().clone();
    let target = identity.target;
    let scope = required_scope(C::METHOD);
    let admitting = actor.clone();
    let authorize: Arc<AuthorizeCheck> = Arc::new(move |sql, state| {
        check_destination(
            sql,
            state,
            &env_id,
            now_ms(&runtime),
            &relay,
            scope,
            &envelope,
        )?;
        authz::verify_actor_active_in_tx(sql, state, &actor)?;
        authz::authorize_command_with_sql(Some(sql), state, &actor, &action, &target)
    });
    let admission = daemon
        .admit_authorized(&request, &admitting, authorize.clone())
        .await?;
    let guard: PreReplayGuard = Box::new(move |sql, state| authorize(sql, state));
    let settled = request.settled_hook(daemon, &admitting);
    let receipt = daemon
        .store
        .run(move |writer| {
            let result = writer.command_checked(
                &ledger,
                Some(guard),
                |_, _| request.validate(),
                |tx| C::decide_admitted(tx, &request, admission),
            );
            if let (Some(settled), Ok(Ok(receipt))) = (settled, &result) {
                settled(receipt);
            }
            result
        })
        .await???;
    Ok(receipt)
}

macro_rules! forwardable {
    ($($service:ident: $rpc:ident => $ty:ident,)*) => {
        /// The full gRPC path a device signs as `method`, by `Command::METHOD`; `None` if not forwardable.
        pub fn method_path(command_method: &str) -> Option<&'static str> {
            match command_method {
                $(<v1::$ty as Command>::METHOD => {
                    Some(concat!("/akort.v1.", stringify!($service), "/", stringify!($rpc)))
                })*
                _ => None,
            }
        }

        async fn dispatch(
            daemon: &Arc<AkortDaemon>,
            relay: MeshPeer,
            envelope: v1::ForwardedCommandEnvelope,
        ) -> Result<v1::Receipt, Status> {
            match envelope.method.as_str() {
                $(concat!("/akort.v1.", stringify!($service), "/", stringify!($rpc)) => {
                    execute::<v1::$ty>(daemon, relay, envelope).await
                })*
                _ => Err(denied("forwarded method is not a forwardable command")),
            }
        }
    };
}

forwardable! {
    MissionService: StageBatch => StageBatchRequest,
    MissionService: CreateProject => CreateProjectRequest,
    MissionService: PreviewImport => PreviewImportRequest,
    MissionService: StageImport => StageImportRequest,
    MissionService: CommitImport => CommitImportRequest,
    MissionService: CancelImport => CancelImportRequest,
    MissionService: RemoveImport => RemoveImportRequest,
    MissionService: CreateMission => CreateMissionRequest,
    MissionService: ArchiveMission => ArchiveMissionRequest,
    MissionService: RenameMission => RenameMissionRequest,
    MissionService: RegenerateMissionTitle => RegenerateMissionTitleRequest,
    MissionService: ClearContext => ClearContextRequest,
    MissionService: Send => SendRequest,
    MissionService: Queue => QueueRequest,
    MissionService: EditQueue => EditQueueRequest,
    MissionService: Steer => SteerRequest,
    MissionService: AnswerRequest => AnswerRequestRequest,
    MissionService: UpdateStage => UpdateStageRequest,
    MissionService: UpdateTodo => UpdateTodoRequest,
    MissionService: AskParent => AskParentRequest,
    MissionService: Escalate => EscalateRequest,
    MissionService: SetPermissions => SetPermissionsRequest,
    TreeService: Spawn => SpawnRequest,
    TreeService: StopAgent => StopAgentRequest,
    TreeService: StopSubtree => StopSubtreeRequest,
    TreeService: StopAll => StopAllRequest,
    TreeService: ResumeAgent => ResumeAgentRequest,
    TreeService: RestartAgent => RestartAgentRequest,
    TreeService: PauseTree => PauseTreeRequest,
    TreeService: ResumeTree => ResumeTreeRequest,
    TreeService: SetWatcher => SetWatcherRequest,
    TreeService: KillProcess => KillProcessRequest,
    PlanService: EditNode => EditNodeRequest,
    PlanService: ReviewDelta => ReviewDeltaRequest,
    PlanService: RunReady => RunReadyRequest,
    PlanService: GrantFiles => GrantFilesRequest,
    PlanService: AdoptAgent => AdoptAgentRequest,
    PlanService: AttachDesign => AttachDesignRequest,
}

/// Explicit Wave 4 command forwarding matrix: mission-scoped `PlanService` mutations are
/// forwardable; `OwnerOnly` host-governance/account/grant/design-approval commands and
/// host-local `BrowserService` tab bindings are strictly local-only.
pub const WAVE4_COMMAND_FORWARDING: &[(&str, Option<&str>)] = &[
    (
        <v1::AdoptAgentRequest as Command>::METHOD,
        Some("/akort.v1.PlanService/AdoptAgent"),
    ),
    (
        <v1::AttachDesignRequest as Command>::METHOD,
        Some("/akort.v1.PlanService/AttachDesign"),
    ),
    (<v1::CreateThreadReadGrantRequest as Command>::METHOD, None),
    (<v1::RevokeThreadReadGrantRequest as Command>::METHOD, None),
    (<v1::ApproveDesignRequest as Command>::METHOD, None),
    (<v1::ReviseDesignRequest as Command>::METHOD, None),
    (<v1::WaiveDesignGateRequest as Command>::METHOD, None),
    (<v1::SetModelApprovalPolicyRequest as Command>::METHOD, None),
    (<v1::ApproveModelRequest as Command>::METHOD, None),
    (<v1::DenyModelRequest as Command>::METHOD, None),
    (<v1::AddAccountSourceRequest as Command>::METHOD, None),
    (<v1::UpdateAccountSourceRequest as Command>::METHOD, None),
    (<v1::RemoveAccountSourceRequest as Command>::METHOD, None),
    (<v1::ReorderAccountSourcesRequest as Command>::METHOD, None),
    (<v1::BindTabRequest as Command>::METHOD, None),
    (<v1::UnbindTabRequest as Command>::METHOD, None),
];

fn peer_transport(ctx: &ConnCtx) -> PeerTransport {
    match ctx.transport {
        Transport::Uds => PeerTransport::UnixSocket,
        Transport::Loopback => PeerTransport::LoopbackTcp,
        Transport::Tls | Transport::MeshNoise | Transport::CoordNoise | Transport::Plaintext => {
            PeerTransport::RemoteTcp
        }
    }
}

pub(crate) async fn caller<T>(
    daemon: &Arc<AkortDaemon>,
    request: &Request<T>,
    ctx: &ConnCtx,
) -> Result<Actor, Status> {
    if let Some(actor) = super::connection_actor(daemon.mesh(), ctx) {
        return actor;
    }
    let header = |name: &str| {
        request
            .metadata()
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    daemon
        .authenticate_request(
            header(ACTOR_HEADER),
            header(DEVICE_HEADER),
            header(CREDENTIAL_HEADER),
            peer_transport(ctx),
        )
        .await
}

async fn target_pinned(daemon: &Arc<DaemonCore>, env_id: &str) -> Result<bool, Status> {
    let env_id = env_id.to_owned();
    daemon
        .query_ledger(move |sql| {
            Ok(sql.query_row(
                "SELECT EXISTS (SELECT 1 FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0)",
                params![env_id],
                |row| row.get(0),
            )?)
        })
        .await
}

/// Gateway ingress for a client hop; `Ok` means the envelope may be relayed unchanged.
pub async fn gateway_ingress_check(
    daemon: &Arc<DaemonCore>,
    actor: &Actor,
    ctx: &ConnCtx,
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<(), Status> {
    let pinned = target_pinned(daemon, &envelope.target_env_id).await?;
    check_gateway_ingress(
        daemon.mesh(),
        actor,
        ctx,
        daemon.environment_id(),
        pinned,
        envelope,
    )
}

/// `ForwardSignedCommand`: a live pinned peer relaying is the destination hop; anyone else is ingress.
pub async fn forward_signed_command(
    daemon: &Arc<AkortDaemon>,
    request: Request<v1::ForwardedCommandEnvelope>,
) -> Result<v1::Receipt, Status> {
    let ctx = conn_ctx(&request);
    if let Some(relay) = ctx
        .mesh_peer
        .clone()
        .filter(|peer| daemon.mesh().is_live_peer(peer))
    {
        return dispatch(daemon, relay, request.into_inner()).await;
    }
    let actor = caller(daemon, &request, &ctx).await?;
    let envelope = request.into_inner();
    gateway_ingress_check(daemon, &actor, &ctx, &envelope).await?;
    relay_to_destination(daemon, envelope).await
}

/// Relays an ingress-checked envelope unchanged to `target_env_id`; `peer_router` replaces this body.
pub async fn relay_to_destination(
    daemon: &Arc<DaemonCore>,
    envelope: v1::ForwardedCommandEnvelope,
) -> Result<v1::Receipt, Status> {
    super::peer_router::relay_forward(daemon, envelope).await
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::mesh::clock::FakeBootClock;
    use crate::mesh::{
        ChannelBinding, DeviceGrant, Locality, PeerPin, insert_device_key, pin_peer,
        revoke_device_key,
    };
    use prost::Message;

    const T0: i64 = 1_800_000_000_000;
    const R1: &str = "01890a5d-ac96-774b-bcce-b302099a8057";
    const R2: &str = "01890a5d-ac96-774b-bcce-b302099a8058";
    const GW_NOISE: [u8; 32] = [5; 32];
    const DEVICE_X25519: [u8; 32] = [9; 32];

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("akort-forward-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn device_key() -> SigningKey {
        SigningKey::from_bytes(&[3; 32])
    }

    fn grant(scopes: &[Scope]) -> DeviceGrant {
        DeviceGrant {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            ed25519_pub: device_key().verifying_key().to_bytes(),
            x25519_pub: DEVICE_X25519,
            scopes: ScopeSet::of(scopes),
            revoked: false,
        }
    }

    fn pin(env_id: &str, noise: [u8; 32]) -> PeerPin {
        PeerPin {
            env_id: env_id.into(),
            ed25519_pub: [8; 32],
            noise_x25519_pub: noise,
            sealing_x25519_pub: [0; 32],
            revoked: false,
        }
    }

    /// A daemon serving `env` that issued the device a cert with `scopes` and pins `peer`.
    async fn open(dir: &TempDir, env: &str, scopes: &[Scope], peer: PeerPin) -> Arc<AkortDaemon> {
        let clock = Arc::new(FakeBootClock::new(T0));
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_environment(env, env)
                .with_mesh_clock(clock),
        )
        .expect("open daemon");
        let grant = grant(scopes);
        daemon
            .host(move |tx| {
                insert_device_key(tx, &grant, b"cert", 0)?;
                pin_peer(tx, &peer, 0)
            })
            .await
            .expect("host")
            .expect("seed");
        daemon
    }

    fn archive(target_env: &str, request_id: &str) -> v1::ArchiveMissionRequest {
        v1::ArchiveMissionRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: request_id.into(),
                target: Some(v1::Target {
                    environment_id: target_env.into(),
                    mission_id: Some("m-unknown".into()),
                    ..Default::default()
                }),
                device_id: "phone".into(),
                ..Default::default()
            }),
            archived: true,
        }
    }

    fn sign_with(
        mut envelope: v1::ForwardedCommandEnvelope,
        key: &SigningKey,
    ) -> v1::ForwardedCommandEnvelope {
        let message = signed_message(&envelope).expect("canonical");
        envelope.device_ed25519_sig = canon::sign(key, &message).to_vec();
        envelope
    }

    fn envelope(
        target_env: &str,
        request: &v1::ArchiveMissionRequest,
    ) -> v1::ForwardedCommandEnvelope {
        let payload = request.encode_to_vec();
        let unsigned = v1::ForwardedCommandEnvelope {
            meta: request.meta.clone(),
            device_id: "phone".into(),
            principal_id: "owner".into(),
            target_env_id: target_env.into(),
            client_request_id: request.meta.as_ref().unwrap().client_request_id.clone(),
            owner_epoch: request
                .meta
                .as_ref()
                .and_then(|meta| meta.target.as_ref())
                .map_or(0, |target| target.owner_epoch),
            operation_scope: "write".into(),
            canonical_command_sha256: canon::sha256(&payload).to_vec(),
            device_ed25519_sig: Vec::new(),
            command_payload: payload,
            method: method_path("ArchiveMissionRequest").unwrap().into(),
            dispatch_fence: 0,
            expires_at: canon::timestamp_from_ms(T0 as u64 + 60_000).ok(),
        };
        sign_with(unsigned, &device_key())
    }

    fn on_lane(request_id: &str, lane: &str, owner_epoch: u64) -> v1::ArchiveMissionRequest {
        let mut request = archive("dest", request_id);
        let target = request.meta.as_mut().unwrap().target.as_mut().unwrap();
        target.node_id = Some(lane.into());
        target.owner_epoch = owner_epoch;
        request
    }

    fn fenced(request: &v1::ArchiveMissionRequest, fence: u64) -> v1::ForwardedCommandEnvelope {
        let mut envelope = envelope("dest", request);
        envelope.dispatch_fence = fence;
        sign_with(envelope, &device_key())
    }

    async fn dispatch_lane(daemon: &Arc<AkortDaemon>, lane: &str, fence: u64, state: &str) {
        let (lane, state) = (lane.to_owned(), state.to_owned());
        daemon
            .host(move |tx| {
                tx.sql()
                    .execute(
                        "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id,
                           peer_env_id, owner_epoch, dispatch_fence, base_sha, dispatched_sha,
                           lease_expires_at, state, updated_cursor)
                         VALUES (?1, 'm-unknown', ?2, 'agent', 'peer', 1, ?3, 'b', 'd', 0, ?4, 0)",
                        params![format!("d-{lane}"), lane, fence as i64, state],
                    )
                    .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                Ok(())
            })
            .await
            .expect("host")
            .expect("dispatch row");
    }

    fn device_tls() -> ConnCtx {
        ConnCtx {
            locality: Locality::Remote,
            transport: Transport::Tls,
            binding: ChannelBinding::TlsExporter([1; 32]),
            mesh_peer: None,
            device_static: None,
        }
    }

    fn relay_ctx(noise: [u8; 32]) -> ConnCtx {
        ConnCtx {
            transport: Transport::MeshNoise,
            binding: ChannelBinding::Noise([6; 32]),
            mesh_peer: Some(MeshPeer {
                env_id: "gw".into(),
                noise_static: noise,
            }),
            ..device_tls()
        }
    }

    fn with_ctx<T>(ctx: ConnCtx, body: T) -> Request<T> {
        let mut request = Request::new(body);
        request.extensions_mut().insert(ctx);
        request
    }

    async fn relay(
        dest: &Arc<AkortDaemon>,
        envelope: v1::ForwardedCommandEnvelope,
    ) -> Result<v1::Receipt, Status> {
        forward_signed_command(dest, with_ctx(relay_ctx(GW_NOISE), envelope)).await
    }

    fn phone() -> Actor {
        Actor::device("owner", "phone")
    }

    #[tokio::test]
    async fn wave4_command_forwarding_table() {
        assert_eq!(WAVE4_COMMAND_FORWARDING.len(), 16);
        let mut local_methods = Vec::new();
        for (method, expected) in WAVE4_COMMAND_FORWARDING {
            assert_eq!(method_path(method), *expected, "{method}");
            if expected.is_none() {
                local_methods.push(*method);
            }
        }
        local_methods.sort_unstable();
        let mut expected_local = vec![
            "ApproveDesignRequest",
            "ReviseDesignRequest",
            "WaiveDesignGateRequest",
            "CreateThreadReadGrantRequest",
            "RevokeThreadReadGrantRequest",
            "SetModelApprovalPolicyRequest",
            "ApproveModelRequest",
            "DenyModelRequest",
            "AddAccountSourceRequest",
            "UpdateAccountSourceRequest",
            "RemoveAccountSourceRequest",
            "ReorderAccountSourcesRequest",
            "BindTabRequest",
            "UnbindTabRequest",
        ];
        expected_local.sort_unstable();
        assert_eq!(local_methods, expected_local);
        let dir = TempDir::new();
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        let signed = envelope("dest", &archive("dest", R1));
        for path in [
            "/akort.v1.PlanService/ApproveDesign",
            "/akort.v1.PlanService/ReviseDesign",
            "/akort.v1.PlanService/WaiveDesignGate",
            "/akort.v1.MissionService/CreateThreadReadGrant",
            "/akort.v1.MissionService/RevokeThreadReadGrant",
            "/akort.v1.RoutingService/SetModelApprovalPolicy",
            "/akort.v1.RoutingService/ApproveModel",
            "/akort.v1.RoutingService/DenyModel",
            "/akort.v1.RoutingService/AddAccountSource",
            "/akort.v1.RoutingService/UpdateAccountSource",
            "/akort.v1.RoutingService/RemoveAccountSource",
            "/akort.v1.RoutingService/ReorderAccountSources",
            "/akort.v1.BrowserService/BindTab",
            "/akort.v1.BrowserService/UnbindTab",
        ] {
            let mut probe = signed.clone();
            probe.method = path.into();
            let err = dispatch(
                &dest,
                MeshPeer {
                    env_id: "gw".into(),
                    noise_static: GW_NOISE,
                },
                probe,
            )
            .await
            .unwrap_err();
            assert_eq!(err.code(), tonic::Code::PermissionDenied, "{path}: {err}");
            assert!(
                err.message()
                    .contains("forwarded method is not a forwardable command"),
                "{path}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn gateway_ingress_requires_forward_scope_and_a_valid_filter() {
        let dir = TempDir::new();
        let gw = open(
            &dir,
            "gw",
            &[Scope::Read, Scope::Write, Scope::Forward],
            pin("dest", [7; 32]),
        )
        .await;
        let good = envelope("dest", &archive("dest", R1));
        gateway_ingress_check(&gw, &phone(), &device_tls(), &good)
            .await
            .expect("forward-scoped device passes ingress");

        let other = TempDir::new();
        let no_forward = open(
            &other,
            "gw",
            &[Scope::Read, Scope::Write],
            pin("dest", [7; 32]),
        )
        .await;
        let err = gateway_ingress_check(&no_forward, &phone(), &device_tls(), &good)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");

        let mut impostor = good.clone();
        impostor.device_id = "tablet".into();
        let unlinked = envelope("nowhere", &archive("nowhere", R1));
        let mut stale = good.clone();
        stale.expires_at = canon::timestamp_from_ms(T0 as u64 + MAX_TTL_MS + 1).ok();
        let stale = sign_with(stale, &device_key());
        let mut tampered = good.clone();
        tampered.method = method_path("SendRequest").unwrap().into();
        for (name, bad) in [
            ("other device", impostor),
            ("unlinked target", unlinked),
            ("expiry beyond 5min", stale),
            ("method swapped after signing", tampered),
        ] {
            let err = gateway_ingress_check(&gw, &phone(), &device_tls(), &bad)
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::PermissionDenied, "{name}: {err}");
        }
    }

    #[tokio::test]
    async fn gateway_rejects_oversized_payload_and_handler_admits_a_forward_scoped_device() {
        let dir = TempDir::new();
        let gw = open(
            &dir,
            "gw",
            &[Scope::Write, Scope::Forward],
            pin("dest", [7; 32]),
        )
        .await;
        let mut big = envelope("dest", &archive("dest", R1));
        big.command_payload = vec![0; MAX_PAYLOAD_BYTES + 1];
        big.canonical_command_sha256 = canon::sha256(&big.command_payload).to_vec();
        let big = sign_with(big, &device_key());
        let err = gateway_ingress_check(&gw, &phone(), &device_tls(), &big)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);

        let device_over_coord = ConnCtx {
            transport: Transport::CoordNoise,
            binding: ChannelBinding::Noise([2; 32]),
            device_static: Some(DEVICE_X25519),
            ..device_tls()
        };
        let err = forward_signed_command(
            &gw,
            with_ctx(device_over_coord, envelope("dest", &archive("dest", R1))),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.code(),
            tonic::Code::Unavailable,
            "ingress passed, no relay route: {err}"
        );
    }

    #[tokio::test]
    async fn destination_executes_then_replays_and_revocation_wins_before_replay() {
        let dir = TempDir::new();
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        let signed = envelope("dest", &archive("dest", R1));
        let first = relay(&dest, signed.clone()).await.expect("first forward");
        assert_eq!(first.client_request_id, R1);
        let replay = relay(&dest, signed.clone()).await.expect("replay");
        assert_eq!(replay, first);

        dest.host(|tx| revoke_device_key(tx, "phone"))
            .await
            .expect("host")
            .expect("revoke");
        let err = relay(&dest, signed).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied, "{err}");
        assert!(err.message().contains("revoked"), "{err}");
    }

    #[tokio::test]
    async fn destination_rejects_method_digest_meta_and_forgeries() {
        let dir = TempDir::new();
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        let good = envelope("dest", &archive("dest", R1));

        let mut wrong_method = good.clone();
        wrong_method.method = method_path("SendRequest").unwrap().into();
        let wrong_method = sign_with(wrong_method, &device_key());

        let mut wrong_digest = good.clone();
        wrong_digest.command_payload = archive("dest", R2).encode_to_vec();

        let mut meta_mismatch = envelope("dest", &archive("dest", R2));
        meta_mismatch.client_request_id = R1.into();
        let meta_mismatch = sign_with(meta_mismatch, &device_key());

        let gateway_key = SigningKey::from_bytes(&[11; 32]);
        let forged = sign_with(good.clone(), &gateway_key);

        let other_env = envelope("elsewhere", &archive("elsewhere", R1));

        let mut expired = good.clone();
        expired.expires_at = canon::timestamp_from_ms(T0 as u64).ok();
        let expired = sign_with(expired, &device_key());

        let mut overscoped = good.clone();
        overscoped.operation_scope = "answer".into();
        let overscoped = sign_with(overscoped, &device_key());

        let mut unfenced = good.clone();
        unfenced.dispatch_fence = 3;
        let unfenced = sign_with(unfenced, &device_key());

        for (name, bad) in [
            ("method mismatch", wrong_method),
            ("digest mismatch", wrong_digest),
            ("meta mismatch", meta_mismatch),
            ("gateway forgery", forged),
            ("other target env", other_env),
            ("expired", expired),
            ("scope mismatch", overscoped),
            ("stale dispatch fence", unfenced),
        ] {
            let err = relay(&dest, bad).await.unwrap_err();
            assert_ne!(err.code(), tonic::Code::Ok, "{name}");
            assert!(
                matches!(
                    err.code(),
                    tonic::Code::PermissionDenied | tonic::Code::NotFound
                ),
                "{name}: {err}"
            );
        }
        relay(&dest, good)
            .await
            .expect("the untouched envelope still executes");
    }

    #[tokio::test]
    async fn destination_requires_the_live_pin_and_its_own_cert() {
        let dir = TempDir::new();
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        let signed = envelope("dest", &archive("dest", R1));
        let err = forward_signed_command(&dest, with_ctx(relay_ctx([1; 32]), signed.clone()))
            .await
            .unwrap_err();
        assert_ne!(err.code(), tonic::Code::Ok);

        let mut unknown_device = signed;
        unknown_device.device_id = "tablet".into();
        let err = relay(&dest, sign_with(unknown_device, &device_key()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    #[test]
    fn local_agent_and_legacy_device_authz_is_unchanged() {
        let uds = ConnCtx::from_peer_transport(PeerTransport::UnixSocket);
        let legacy = Actor::device("owner", "desktop-local");
        assert_eq!(
            policy::check(Rpc::ExistingCommand, &legacy, &uds, None),
            Verdict::Delegate
        );
        assert_eq!(
            policy::check(Rpc::ForwardSignedCommand, &legacy, &uds, None),
            Verdict::Deny
        );
        let runtime = MeshRuntime::default();
        let err = check_gateway_ingress(
            &runtime,
            &legacy,
            &uds,
            "gw",
            true,
            &envelope("dest", &archive("dest", R1)),
        )
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn fence_follows_the_lanes_active_dispatch() {
        let dir = TempDir::new();
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        dispatch_lane(&dest, "lane-a", 3, "running").await;
        dispatch_lane(&dest, "lane-done", 9, "completed").await;
        for (name, bad) in [
            ("stale fence", fenced(&on_lane(R1, "lane-a", 1), 2)),
            (
                "zero fence on a dispatched lane",
                fenced(&on_lane(R1, "lane-a", 1), 0),
            ),
            ("stale owner_epoch", fenced(&on_lane(R1, "lane-a", 2), 3)),
            (
                "fence on an undispatched lane",
                fenced(&on_lane(R1, "lane-b", 1), 3),
            ),
            (
                "fence on a settled lane",
                fenced(&on_lane(R1, "lane-done", 1), 9),
            ),
            (
                "fence on a laneless command",
                fenced(&archive("dest", R1), 1),
            ),
        ] {
            let err = relay(&dest, bad).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::PermissionDenied, "{name}: {err}");
            assert!(err.message().contains("dispatch_fence"), "{name}: {err}");
        }
        relay(&dest, fenced(&on_lane(R1, "lane-a", 1), 3))
            .await
            .expect("current fence on the dispatched lane");
        relay(&dest, fenced(&on_lane(R2, "lane-b", 1), 0))
            .await
            .expect("zero fence on an undispatched lane");
    }

    #[tokio::test]
    async fn fence_keys_on_mission_and_lane() {
        let dir = TempDir::new();
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        dispatch_lane(&dest, "lane-a", 3, "running").await;
        let in_mission = |request_id: &str, mission: &str| {
            let mut request = on_lane(request_id, "lane-a", 1);
            let target = request.meta.as_mut().unwrap().target.as_mut().unwrap();
            target.mission_id = Some(mission.into());
            request
        };
        let err = relay(&dest, fenced(&in_mission(R1, "m-other"), 3))
            .await
            .unwrap_err();
        assert!(err.message().contains("dispatch_fence"), "{err}");
        relay(&dest, fenced(&in_mission(R1, "m-other"), 0))
            .await
            .expect("same lane id in an undispatched mission carries 0");
        let err = relay(&dest, fenced(&in_mission(R2, "m-unknown"), 0))
            .await
            .unwrap_err();
        assert!(err.message().contains("dispatch_fence"), "{err}");
        relay(&dest, fenced(&in_mission(R2, "m-unknown"), 3))
            .await
            .expect("the dispatched mission's lane carries its fence");
    }

    fn preview_envelope(request_id: &str, source: &str) -> v1::ForwardedCommandEnvelope {
        let request = v1::PreviewImportRequest {
            meta: archive("dest", request_id).meta,
            source_ref: Some(v1::Ref {
                kind: "repo".into(),
                id: source.into(),
                ..Default::default()
            }),
        };
        let payload = request.encode_to_vec();
        let mut unsigned = envelope("dest", &archive("dest", request_id));
        unsigned.canonical_command_sha256 = canon::sha256(&payload).to_vec();
        unsigned.command_payload = payload;
        unsigned.method = method_path("PreviewImportRequest").unwrap().into();
        sign_with(unsigned, &device_key())
    }

    #[tokio::test]
    async fn an_unauthorized_forwarded_preview_never_touches_the_host_filesystem() {
        let dir = TempDir::new();
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        let probe = |label: &str| {
            format!(
                "/nonexistent/akort-forward-{label}-{}",
                uuid::Uuid::now_v7()
            )
        };

        let forged = probe("forged");
        let bad_sig = sign_with(
            preview_envelope(R1, &forged),
            &SigningKey::from_bytes(&[4; 32]),
        );
        assert!(relay(&dest, bad_sig).await.is_err());
        assert!(
            !crate::import::hooks::scanned(&forged),
            "scan before signature check"
        );

        let unscoped = probe("unscoped");
        let mut wrong_scope = preview_envelope(R1, &unscoped);
        wrong_scope.operation_scope = "answer".into();
        assert!(
            relay(&dest, sign_with(wrong_scope, &device_key()))
                .await
                .is_err()
        );
        assert!(
            !crate::import::hooks::scanned(&unscoped),
            "scan before scope check"
        );

        let revoked = probe("revoked");
        dest.host(|tx| revoke_device_key(tx, "phone"))
            .await
            .expect("host")
            .expect("revoke");
        assert!(relay(&dest, preview_envelope(R2, &revoked)).await.is_err());
        assert!(
            !crate::import::hooks::scanned(&revoked),
            "scan for a revoked device"
        );
    }

    #[tokio::test]
    async fn an_authorized_forwarded_preview_is_admitted() {
        let dir = TempDir::new();
        let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
        let source = format!("/nonexistent/akort-forward-ok-{}", uuid::Uuid::now_v7());
        let _ = relay(&dest, preview_envelope(R1, &source)).await;
        assert!(
            crate::import::hooks::scanned(&source),
            "the probe can observe a scan"
        );
    }

    mod route {
        use akort_rpc::v1::peer_mesh_service_server::PeerMeshService;

        use super::*;
        use crate::server::AkortService;

        async fn call(
            daemon: &Arc<AkortDaemon>,
            ctx: ConnCtx,
            envelope: v1::ForwardedCommandEnvelope,
        ) -> Result<v1::Receipt, Status> {
            AkortService::new(daemon.clone())
                .forward_signed_command(with_ctx(ctx, envelope))
                .await
                .map(tonic::Response::into_inner)
        }

        fn device_coord() -> ConnCtx {
            ConnCtx {
                transport: Transport::CoordNoise,
                binding: ChannelBinding::Noise([2; 32]),
                device_static: Some(DEVICE_X25519),
                ..device_tls()
            }
        }

        fn denied_code(err: &Status) -> bool {
            matches!(
                err.code(),
                tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
            )
        }

        #[tokio::test]
        async fn gateway_route_denies_a_missing_or_invalid_proof() {
            let dir = TempDir::new();
            let gw = open(
                &dir,
                "gw",
                &[Scope::Write, Scope::Forward],
                pin("dest", [7; 32]),
            )
            .await;
            let good = envelope("dest", &archive("dest", R1));
            let err = call(&gw, device_coord(), good.clone()).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::Unavailable, "admitted: {err}");

            let mut unsigned = good.clone();
            unsigned.device_ed25519_sig.clear();
            let forged = sign_with(good.clone(), &SigningKey::from_bytes(&[11; 32]));
            for (name, bad) in [("missing proof", unsigned), ("invalid proof", forged)] {
                let err = call(&gw, device_coord(), bad).await.unwrap_err();
                assert_eq!(err.code(), tonic::Code::PermissionDenied, "{name}: {err}");
            }

            let other = TempDir::new();
            let no_forward = open(&other, "gw", &[Scope::Write], pin("dest", [7; 32])).await;
            let err = call(&no_forward, device_coord(), good).await.unwrap_err();
            assert_eq!(
                err.code(),
                tonic::Code::PermissionDenied,
                "no forward scope: {err}"
            );
        }

        #[tokio::test]
        async fn destination_route_denies_an_unpinned_relay() {
            let dir = TempDir::new();
            let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
            let good = envelope("dest", &archive("dest", R1));
            let wrong_static = relay_ctx([1; 32]);
            let mut unpinned_env = relay_ctx(GW_NOISE);
            unpinned_env.mesh_peer.as_mut().unwrap().env_id = "gw2".into();
            for (name, ctx) in [
                ("wrong static", wrong_static),
                ("unpinned env", unpinned_env),
            ] {
                let err = call(&dest, ctx, good.clone()).await.unwrap_err();
                assert!(denied_code(&err), "{name}: {err}");
            }
            call(&dest, relay_ctx(GW_NOISE), good)
                .await
                .expect("the pinned gateway relays");
        }

        #[tokio::test]
        async fn destination_route_denies_expired_and_revoked_devices() {
            let dir = TempDir::new();
            let dest = open(&dir, "dest", &[Scope::Write], pin("gw", GW_NOISE)).await;
            let mut expired = envelope("dest", &archive("dest", R1));
            expired.expires_at = canon::timestamp_from_ms(T0 as u64).ok();
            let err = call(
                &dest,
                relay_ctx(GW_NOISE),
                sign_with(expired, &device_key()),
            )
            .await
            .unwrap_err();
            assert_eq!(err.code(), tonic::Code::PermissionDenied, "expired: {err}");

            let good = envelope("dest", &archive("dest", R2));
            call(&dest, relay_ctx(GW_NOISE), good.clone())
                .await
                .expect("live device");
            dest.host(|tx| revoke_device_key(tx, "phone"))
                .await
                .expect("host")
                .expect("revoke");
            let err = call(&dest, relay_ctx(GW_NOISE), good).await.unwrap_err();
            assert_eq!(err.code(), tonic::Code::PermissionDenied, "revoked: {err}");
        }
    }

    /// `SyncEvents` through a real tonic server, so the S3 gate runs before `stream.rs` admission.
    mod read_route {
        use akort_mesh::canon::{DestinationBinding, GatewayBinding, SYNC_EVENTS_METHOD};
        use akort_proto::v1::{client_frame, server_frame};
        use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
        use akort_rpc::v1::event_stream_service_server::EventStreamServiceServer;
        use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};

        use super::*;
        use crate::server::AkortService;

        const NOISE: [u8; 32] = [4; 32];

        fn direct(handshake: [u8; 32]) -> ConnCtx {
            ConnCtx {
                locality: Locality::Remote,
                transport: Transport::CoordNoise,
                binding: ChannelBinding::Noise(handshake),
                mesh_peer: None,
                device_static: Some(DEVICE_X25519),
            }
        }

        async fn serve(
            daemon: &Arc<AkortDaemon>,
            ctx: ConnCtx,
        ) -> EventStreamServiceClient<tonic::transport::Channel> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind");
            let addr = listener.local_addr().expect("addr");
            let service = EventStreamServiceServer::with_interceptor(
                AkortService::new(daemon.clone()),
                move |mut request: Request<()>| {
                    request.extensions_mut().insert(ctx.clone());
                    Ok(request)
                },
            );
            tokio::spawn(
                tonic::transport::Server::builder()
                    .add_service(service)
                    .serve_with_incoming(TcpListenerStream::new(listener)),
            );
            EventStreamServiceClient::connect(format!("http://{addr}"))
                .await
                .expect("connect")
        }

        fn subscribe() -> v1::SubscribeRequest {
            v1::SubscribeRequest {
                interest_id: "i".into(),
                generation: 1,
                target: Some(v1::Target {
                    environment_id: "dest".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }
        }

        fn proved(binding: [u8; 32], nonce: u8, expires_at_ms: u64) -> v1::SubscribeRequest {
            let mut request = subscribe();
            let target = request.target.as_ref().unwrap();
            let sha256 = canon::subscribe_request_sha256(&canon::SubscribeRequestFields {
                interest_id: &request.interest_id,
                generation: request.generation,
                target: Some(canon::TargetFields {
                    environment_id: &target.environment_id,
                    project_id: None,
                    mission_id: None,
                    node_id: None,
                    thread_id: None,
                    turn_id: None,
                    entity_id: None,
                    owner_epoch: 0,
                }),
                collection: &request.collection,
                filter: &request.filter,
                after_cursor: request.after_cursor,
                stream_epoch: None,
            });
            let interest = canon::subscribe_scope_digest(&canon::SubscribeScope {
                collection: &request.collection,
                filter: &request.filter,
                environment_id: &target.environment_id,
                project_id: target.project_id.as_deref(),
                mission_id: target.mission_id.as_deref(),
                node_id: target.node_id.as_deref(),
                thread_id: target.thread_id.as_deref(),
                turn_id: target.turn_id.as_deref(),
                entity_id: target.entity_id.as_deref(),
            });
            let message = canon::device_read_proof(&canon::DeviceReadProofFields {
                device_id: "phone",
                principal_id: "owner",
                destination_env_id: "dest",
                method: SYNC_EVENTS_METHOD,
                request_sha256: &sha256,
                subscription_id: Some("i"),
                interest_scope_digest: &interest,
                channel_binding_hash: &binding,
                read_nonce: &[nonce; 16],
                issued_at_ms: T0 as u64,
                expires_at_ms,
            });
            request.read_proof = Some(v1::DeviceReadProof {
                device_id: "phone".into(),
                principal_id: "owner".into(),
                destination_env_id: "dest".into(),
                subscription_id: Some("i".into()),
                interest_scope_digest: interest.to_vec(),
                channel_binding_hash: binding.to_vec(),
                read_nonce: vec![nonce; 16],
                issued_at: canon::timestamp_from_ms(T0 as u64).ok(),
                expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
                device_ed25519_sig: canon::sign(&device_key(), &message).to_vec(),
                method: SYNC_EVENTS_METHOD.into(),
                request_sha256: sha256.to_vec(),
            });
            request
        }

        fn h_cd(handshake: [u8; 32]) -> [u8; 32] {
            canon::h_cd(DestinationBinding::NoiseHandshake(&handshake))
        }

        /// The first server frame, or the status that ended the call or stream.
        async fn first(
            daemon: &Arc<AkortDaemon>,
            ctx: ConnCtx,
            request: v1::SubscribeRequest,
        ) -> Result<v1::ServerFrame, Status> {
            let mut client = serve(daemon, ctx).await;
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            tx.send(v1::ClientFrame {
                frame: Some(client_frame::Frame::Subscribe(request)),
            })
            .await
            .expect("queue subscribe");
            let mut frames = client
                .sync_events(ReceiverStream::new(rx))
                .await?
                .into_inner();
            let frame = tokio::time::timeout(std::time::Duration::from_secs(10), frames.message())
                .await
                .expect("frame within deadline")?;
            drop(tx);
            frame.ok_or_else(|| Status::aborted("stream ended without a frame"))
        }

        fn is_denied(result: &Result<v1::ServerFrame, Status>) -> bool {
            matches!(
                result.as_ref().map_err(Status::code),
                Err(tonic::Code::PermissionDenied | tonic::Code::Unauthenticated)
            )
        }

        async fn dest() -> (TempDir, Arc<AkortDaemon>) {
            let dir = TempDir::new();
            let daemon = open(&dir, "dest", &[Scope::Read], pin("gw", GW_NOISE)).await;
            (dir, daemon)
        }

        const LIVE: u64 = T0 as u64 + 60_000;

        #[tokio::test]
        async fn read_proof_route_admits_a_fresh_connection_bound_proof() {
            let (_dir, dest) = dest().await;
            let frame = first(&dest, direct(NOISE), proved(h_cd(NOISE), 1, LIVE))
                .await
                .expect("admitted");
            assert!(
                matches!(frame.frame, Some(server_frame::Frame::Ready(_))),
                "{frame:?}"
            );
        }

        #[tokio::test]
        async fn read_proof_route_denies_a_missing_proof() {
            let (_dir, dest) = dest().await;
            let result = first(&dest, direct(NOISE), subscribe()).await;
            assert!(is_denied(&result), "{result:?}");
        }

        #[tokio::test]
        async fn read_proof_route_denies_a_wrong_binding() {
            let (_dir, dest) = dest().await;
            let h_cg = canon::h_cg(GatewayBinding::NoiseHandshake(&NOISE));
            let result = first(&dest, direct(NOISE), proved(h_cg, 1, LIVE)).await;
            assert!(is_denied(&result), "h_cg presented as h_cd: {result:?}");
        }

        #[tokio::test]
        async fn read_proof_route_denies_a_proof_signed_over_another_connection() {
            let (_dir, dest) = dest().await;
            let result = first(&dest, direct([8; 32]), proved(h_cd(NOISE), 1, LIVE)).await;
            assert!(is_denied(&result), "{result:?}");
        }

        #[tokio::test]
        async fn read_proof_route_denies_a_replayed_nonce() {
            let (_dir, dest) = dest().await;
            let request = proved(h_cd(NOISE), 1, LIVE);
            first(&dest, direct(NOISE), request.clone())
                .await
                .expect("first use");
            let result = first(&dest, direct(NOISE), request).await;
            assert!(is_denied(&result), "{result:?}");
        }

        #[tokio::test]
        async fn read_proof_route_denies_an_expired_proof_and_a_revoked_device() {
            let (_dir, dest) = dest().await;
            let result = first(&dest, direct(NOISE), proved(h_cd(NOISE), 1, T0 as u64)).await;
            assert!(is_denied(&result), "expired: {result:?}");

            dest.host(|tx| revoke_device_key(tx, "phone"))
                .await
                .expect("host")
                .expect("revoke");
            let result = first(&dest, direct(NOISE), proved(h_cd(NOISE), 2, LIVE)).await;
            assert!(is_denied(&result), "revoked: {result:?}");
        }
    }
}
