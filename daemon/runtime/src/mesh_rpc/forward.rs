//! The command half of S5 forwarding: who is calling, and running a relayed command as its signing device.

use std::sync::Arc;

use akort_daemon_authz::authz;
use akort_mesh::canon;
use tonic::{Request, Status};

use crate::daemon::{AkortDaemon, AuthorizeCheck, Command, CommandIdentity};
use crate::identity::{Actor, PeerTransport};
use crate::mesh::forward::{
    check_destination, gateway_ingress_check, now_ms, relay_to_destination, required_scope,
};
use crate::mesh::{ConnCtx, MeshPeer, Transport, conn_ctx, connection_actor};
use crate::server::{ACTOR_HEADER, CREDENTIAL_HEADER, DEVICE_HEADER};
use crate::storage::{CommandEnvelope, PreReplayGuard};
use crate::v1;

fn denied(reason: impl Into<String>) -> Status {
    Status::permission_denied(reason.into())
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
        sender: actor.kind.clone(),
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

        /// `relay` must be a live pinned peer; the destination checks run in the writer.
        pub(crate) async fn dispatch(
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
    ProjectService: UpsertProject => UpsertProjectRequest,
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
    if let Some(actor) = connection_actor(daemon.mesh(), ctx) {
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
