use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::{Context, Poll};

use akort_mesh::canon::{self, SYNC_EVENTS_METHOD};
use akort_proto::v1;
use akort_proto::v1::client_frame::Frame as ClientFrame;
use akort_proto::v1::event::Change;
use akort_proto::v1::event_stream_service_client::EventStreamServiceClient;
use akort_proto::v1::server_frame::Frame;
use rusqlite::OptionalExtension;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_stream::{Stream, StreamExt};
use tonic::Status;

use crate::authz::ActorKind;
use crate::daemon::{Actor, AkortDaemon};
use crate::mesh::peer_router::peer_session;
use crate::mesh::read_auth::{
    GatewayRead, GatewayReadRequest, ReadAuthorized, ReadRequest, authorize_gateway_read,
    subscribe_request_scope_digest, verify_read_proof,
};
use crate::mesh::{BootClock, ConnCtx, Scope};
use crate::state::DaemonState;
use crate::storage::{change_identity, read_events};

const OUTBOUND_DEPTH: usize = 256;
const REPLAY_PAGE: usize = 512;

/// What lets a frame of a proof-gated interest leave: no authz epoch move, no proof expiry, and
/// its interest still open. A frame costs one atomic epoch load and one atomic state load, and
/// reads no clock. Proof expiries are signed wall-clock times, so `lapse` arms the mesh clock's
/// `realtime_deadline` once, at the earlier of the gateway's and the destination's proof expiry,
/// and moves the gate to `EXPIRED` when it fires. That deadline re-arms across clock steps (S7)
/// and the fake mesh clock drives it in tests. A closed or replaced interest aborts its `lapse`,
/// so it `retire`s the gate first: frames still queued behind it are skipped, never emitted
/// unchecked.
struct Gate {
    epoch: watch::Receiver<u64>,
    state: AtomicU8,
    expires_at_ms: i64,
}

const LIVE: u8 = 0;
const EXPIRED: u8 = 1;
const RETIRED: u8 = 2;

/// What happens to a queued frame of a gated interest.
enum Fate {
    Emit,
    /// Its interest is gone; drop the frame and carry on.
    Skip,
    /// Access lapsed; the stream ends.
    End,
}

impl Gate {
    /// `None` when the device's authz epoch already moved since the proof verified.
    /// `destination_expires_at_ms` is the relayed destination `read_proof`'s expiry on the gateway
    /// path, where `authorized` is only the gateway's own proof. Both are for the same device
    /// (`authorize_gateway_read` requires it), so one epoch subscription covers both.
    fn new(
        daemon: &AkortDaemon,
        authorized: &ReadAuthorized,
        destination_expires_at_ms: Option<u64>,
    ) -> Option<Arc<Self>> {
        let runtime = daemon.mesh();
        // Subscribing before the epoch check leaves no bump unobserved in between.
        let epoch = runtime.subscribe_authz(&authorized.device_id);
        if !authorized.is_current(runtime) {
            return None;
        }
        let expires_at_ms = authorized
            .expires_at_ms
            .min(destination_expires_at_ms.unwrap_or(u64::MAX));
        Some(Arc::new(Self {
            epoch,
            state: AtomicU8::new(LIVE),
            expires_at_ms: i64::try_from(expires_at_ms).unwrap_or(i64::MAX),
        }))
    }

    fn fate(&self) -> Fate {
        match self.state.load(Ordering::Acquire) {
            LIVE if matches!(self.epoch.has_changed(), Ok(false)) => Fate::Emit,
            RETIRED => Fate::Skip,
            _ => Fate::End,
        }
    }

    fn is_current(&self) -> bool {
        matches!(self.fate(), Fate::Emit)
    }

    /// The interest this gate guards was closed or replaced.
    fn retire(&self) {
        self.state.store(RETIRED, Ordering::Release);
    }

    /// Resolves on an epoch move or at expiry, so an idle stream still ends on time. Frames still
    /// queued when it resolves are dropped at emission.
    async fn lapse(&self, clock: Arc<dyn BootClock>) -> Status {
        let mut epoch = self.epoch.clone();
        tokio::select! {
            _ = epoch.changed() => Status::permission_denied("read access changed"),
            _ = clock.realtime_deadline(self.expires_at_ms) => {
                let _ = self.state.compare_exchange(
                    LIVE,
                    EXPIRED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                Status::permission_denied("read proof expired")
            }
        }
    }
}

struct Queued {
    frame: Result<v1::ServerFrame, Status>,
    gate: Option<Arc<Gate>>,
}

/// The server half of a `SyncEvents` stream. Every proof-gated frame is checked as it is polled,
/// so a downgrade or expiry drops what is still queued instead of delivering it.
pub struct Outbound {
    rx: mpsc::Receiver<Queued>,
    ended: bool,
}

impl Stream for Outbound {
    type Item = Result<v1::ServerFrame, Status>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.ended {
            return Poll::Ready(None);
        }
        loop {
            match this.rx.poll_recv(cx) {
                Poll::Ready(Some(Queued { frame, gate })) => {
                    match gate.as_ref().map_or(Fate::Emit, |gate| gate.fate()) {
                        Fate::Emit => return Poll::Ready(Some(frame)),
                        Fate::Skip => continue,
                        Fate::End => {}
                    }
                    this.ended = true;
                    this.rx.close();
                    while this.rx.try_recv().is_ok() {}
                    return Poll::Ready(Some(Err(Status::permission_denied(
                        "read access changed or expired",
                    ))));
                }
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// An interest's way to the client: its frames carry that interest's gate.
#[derive(Clone)]
struct Sink {
    tx: mpsc::Sender<Queued>,
    gate: Option<Arc<Gate>>,
}

impl Sink {
    async fn queue(&self, frame: Result<v1::ServerFrame, Status>) -> bool {
        let gate = self.gate.clone();
        self.tx.send(Queued { frame, gate }).await.is_ok()
    }

    async fn frame(&self, frame: Frame) -> bool {
        self.queue(Ok(v1::ServerFrame { frame: Some(frame) })).await
    }

    fn is_current(&self) -> bool {
        self.gate.as_ref().is_none_or(|gate| gate.is_current())
    }
}

async fn fail(out: &mpsc::Sender<Queued>, status: Status) {
    let _ = out
        .send(Queued {
            frame: Err(status),
            gate: None,
        })
        .await;
}

fn is_scheduled_task_kind(kind: &str) -> bool {
    matches!(kind, "scheduled_tasks" | "scheduled_task")
}

fn collection_matches(collection: &str, kind: &str) -> bool {
    if collection.is_empty() || collection == "*" || collection == kind {
        return true;
    }
    match collection {
        "plan" => matches!(
            kind,
            "plan_nodes"
                | "findings"
                | "edges"
                | "file_locks"
                | "milestones"
                | "landing_stages"
                | "structural_changes"
        ),
        "routing" => matches!(
            kind,
            "pins"
                | "accounts"
                | "route_events"
                | "policies"
                | "fallback_entries"
                | "harnesses"
                | "models"
                | "pools"
                | "roles"
                | "quotas"
                | "usage"
                | "mcp_servers"
        ),
        "environments" => matches!(kind, "environments" | "routes" | "devices" | "handoffs"),
        "prs" => matches!(kind, "prs" | "pr_checks" | "review_threads"),
        "recovery" => matches!(kind, "recovery_batches" | "recovery_leads"),
        "scheduled_tasks" => is_scheduled_task_kind(kind),
        _ => false,
    }
}

/// Where an event belongs, fixed at commit (a deletion keeps its row's last scope) for live and replay.
#[derive(Clone, PartialEq, prost::Message)]
pub struct EventScope {
    #[prost(string, optional, tag = "1")]
    pub mission_id: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub thread_id: Option<String>,
    #[prost(string, optional, tag = "3")]
    pub node_id: Option<String>,
    /// Every entity an entity-targeted interest may name to receive this event (owners, ancestors).
    #[prost(string, repeated, tag = "4")]
    pub entities: Vec<String>,
    #[prost(string, optional, tag = "5")]
    pub project_id: Option<String>,
}

fn agent_mission(state: &DaemonState, agent_id: &str) -> Option<String> {
    state
        .internal
        .agents
        .get(agent_id)
        .map(|meta| meta.mission_id.clone())
}

fn mission_project(state: &DaemonState, mission_id: &str) -> Option<String> {
    state
        .tables
        .missions
        .get(mission_id)
        .map(|mission| mission.project_id.clone())
        .filter(|project_id| !project_id.is_empty())
}

fn node_mission(state: &DaemonState, node_id: &str) -> Option<String> {
    state
        .internal
        .nodes
        .get(node_id)
        .map(|meta| meta.mission_id.clone())
}

fn thread_owner(state: &DaemonState, thread_id: &str) -> Option<String> {
    state
        .tables
        .agents
        .iter()
        .find(|(_, agent)| agent.thread_id == thread_id)
        .map(|(agent_id, _)| agent_id.clone())
}

/// `start` and every ancestor above it, so a subtree interest on any of them matches.
fn lineage(state: &DaemonState, start: Option<&str>) -> Vec<String> {
    let mut chain = Vec::new();
    let mut current = start.map(str::to_owned);
    while let Some(id) = current {
        if chain.len() >= 10_000 {
            break;
        }
        current = state
            .tables
            .agents
            .get(&id)
            .and_then(|agent| agent.parent_id.clone());
        chain.push(id);
    }
    chain
}

pub fn receipt_scope(receipt: &v1::Receipt) -> EventScope {
    let target = receipt.target.as_ref();
    let field = |pick: fn(&v1::Target) -> &Option<String>| {
        target.and_then(|t| non_empty(pick(t)).map(str::to_owned))
    };
    let mut entities = vec![receipt.client_request_id.clone()];
    entities.extend(field(|t| &t.entity_id));
    EventScope {
        mission_id: field(|t| &t.mission_id),
        thread_id: field(|t| &t.thread_id),
        node_id: field(|t| &t.node_id),
        entities,
        project_id: field(|t| &t.project_id),
    }
}

pub(crate) fn event_scope(state: &DaemonState, change: &Change) -> EventScope {
    let (kind, id) = change_identity(change);
    let mut scope = EventScope {
        entities: vec![id.clone()],
        ..Default::default()
    };
    match change {
        Change::Agent(agent) => {
            scope.mission_id = agent_mission(state, &id);
            scope.thread_id = Some(agent.thread_id.clone());
            scope
                .entities
                .extend(lineage(state, agent.parent_id.as_deref()));
        }
        Change::Mission(mission) => {
            scope.mission_id = Some(id);
            if !mission.project_id.is_empty() {
                scope.project_id = Some(mission.project_id.clone());
            }
            scope.entities.push(mission.root_id.clone());
        }
        Change::Project(_) => {
            scope.project_id = Some(id);
        }
        Change::Wave(wave) => {
            scope.mission_id = agent_mission(state, &wave.parent_id);
            scope.entities.extend(lineage(state, Some(&wave.parent_id)));
        }
        Change::QueueItem(v1::QueueItem { thread_id, .. })
        | Change::TranscriptItem(v1::TranscriptItem { thread_id, .. }) => {
            let owner = thread_owner(state, thread_id);
            scope.mission_id = owner.as_deref().and_then(|a| agent_mission(state, a));
            scope.thread_id = Some(thread_id.clone());
            scope.entities.extend(owner);
        }
        Change::OwnerRequest(request) => {
            scope.mission_id = agent_mission(state, &request.source_id);
            scope.entities.push(request.source_id.clone());
        }
        Change::PlanNode(_) => {
            scope.mission_id = node_mission(state, &id);
            scope.node_id = Some(id);
        }
        Change::Finding(finding) => {
            scope.mission_id = node_mission(state, &finding.lane_id);
            scope.node_id = Some(finding.lane_id.clone());
            scope.entities.push(finding.lane_id.clone());
        }
        Change::Pin(pin) => {
            scope.mission_id = agent_mission(state, &pin.agent_id);
            scope.entities.push(pin.account_key.clone());
        }
        Change::RouteEvent(route) => {
            scope.mission_id = agent_mission(state, &route.agent_id);
            scope.entities.push(route.agent_id.clone());
        }
        Change::Edge(edge) => {
            scope.mission_id = node_mission(state, &edge.dependent_id)
                .or_else(|| node_mission(state, &edge.prerequisite_id));
            scope.node_id = Some(edge.dependent_id.clone());
            scope.entities.push(edge.dependent_id.clone());
            scope.entities.push(edge.prerequisite_id.clone());
        }
        Change::QuotaWindow(quota) => {
            scope.entities.push(quota.account_key.clone());
        }
        Change::ConnectionRoute(route) => {
            scope.entities.push(route.environment_id.clone());
        }
        Change::PullRequest(pr) => {
            if !pr.lane_id.is_empty() {
                scope.mission_id = node_mission(state, &pr.lane_id);
                scope.node_id = Some(pr.lane_id.clone());
                scope.entities.push(pr.lane_id.clone());
            }
        }
        Change::ScheduledTask(task) => {
            if !task.project_id.is_empty() {
                scope.project_id = Some(task.project_id.clone());
                scope.entities.push(task.project_id.clone());
            }
            if let Some(mid) = non_empty(&task.bound_mission_id) {
                scope.mission_id = Some(mid.to_owned());
                scope.entities.push(mid.to_owned());
            }
        }
        Change::Account(_) | Change::Environment(_) | Change::RecoveryBatch(_) => {}
        Change::Receipt(receipt) => {
            let mut scope = receipt_scope(receipt);
            if scope.project_id.is_none()
                && let Some(mission_id) = scope.mission_id.as_deref()
            {
                scope.project_id = mission_project(state, mission_id);
            }
            return scope;
        }
        Change::RecoveryLead(lead) => {
            scope.mission_id = agent_mission(state, &lead.lead_id);
            scope.entities.push(lead.lead_id.clone());
            scope.entities.push(lead.recovery_id.clone());
        }
        Change::Deleted(r) | Change::Invalidated(r) => match kind.as_str() {
            "project" | "projects" => scope.project_id = Some(r.id.clone()),
            "missions" => {
                scope.mission_id = Some(r.id.clone());
                scope.project_id = mission_project(state, &r.id);
            }
            "agents" => {
                scope.mission_id = agent_mission(state, &r.id);
                scope.thread_id = state
                    .get::<v1::Agent>(&r.id)
                    .map(|agent| agent.thread_id.clone());
            }
            "plan_nodes" => {
                scope.mission_id = node_mission(state, &r.id);
                scope.node_id = Some(r.id.clone());
            }
            "todos" => {
                if let Some(todo) = state.get::<v1::Todo>(&r.id) {
                    scope.mission_id = agent_mission(state, &todo.agent_id);
                    scope.entities.push(todo.agent_id.clone());
                }
            }
            "review_threads" => {
                if let Some(thread) = state.get::<v1::ReviewThread>(&r.id) {
                    scope.entities.push(thread.pr_id.clone());
                    if let Some(pr) = state.get::<v1::PullRequest>(&thread.pr_id)
                        && !pr.lane_id.is_empty()
                    {
                        scope.mission_id = node_mission(state, &pr.lane_id);
                        scope.node_id = Some(pr.lane_id.clone());
                    }
                }
            }
            kind if is_scheduled_task_kind(kind) => {
                if let Some(task) = state.get::<v1::ScheduledTask>(&r.id) {
                    if !task.project_id.is_empty() {
                        scope.project_id = Some(task.project_id.clone());
                        scope.entities.push(task.project_id.clone());
                    }
                    if let Some(mid) = non_empty(&task.bound_mission_id) {
                        scope.mission_id = Some(mid.to_owned());
                        scope.entities.push(mid.to_owned());
                    }
                }
            }
            _ => {}
        },
    }
    if scope.project_id.is_none()
        && let Some(mission_id) = scope.mission_id.as_deref()
    {
        scope.project_id = mission_project(state, mission_id);
    }
    scope.entities.retain(|entity| !entity.is_empty());
    scope.entities.dedup();
    scope
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|s| !s.is_empty())
}

fn target_matches(kind: &str, scope: &EventScope, target: &v1::Target) -> bool {
    let wants = |want: &Option<String>, have: &Option<String>| {
        non_empty(want).is_none_or(|want| have.as_deref() == Some(want))
    };
    wants(&target.project_id, &scope.project_id)
        && wants(&target.mission_id, &scope.mission_id)
        && wants(&target.thread_id, &scope.thread_id)
        && wants(&target.node_id, &scope.node_id)
        && non_empty(&target.entity_id)
            .is_none_or(|want| scope.entities.iter().any(|entity| entity == want))
}

pub fn matches(
    collection: &str,
    filter: &str,
    target: Option<&v1::Target>,
    event: &v1::Event,
    scope: &EventScope,
) -> bool {
    let Some(change) = &event.change else {
        return false;
    };
    let (kind, id) = change_identity(change);
    if !collection_matches(collection, &kind) {
        return false;
    }
    if !filter.is_empty() && !id.contains(filter) {
        return false;
    }
    target.is_none_or(|t| target_matches(&kind, scope, t))
}

struct Interest {
    generation: u64,
    acked: u64,
    task: JoinHandle<()>,
    guard: Option<JoinHandle<()>>,
    gate: Option<Arc<Gate>>,
}

impl Interest {
    /// Ends the interest's tasks. Its gate is retired first, because aborting the expiry task
    /// leaves frames already queued with no one watching their deadline.
    fn halt(&self) {
        if let Some(gate) = &self.gate {
            gate.retire();
        }
        self.task.abort();
        if let Some(guard) = &self.guard {
            guard.abort();
        }
    }

    fn stop(self) {
        self.halt();
    }
}

pub fn sync_events<S>(daemon: Arc<AkortDaemon>, actor: Actor, ctx: ConnCtx, inbound: S) -> Outbound
where
    S: Stream<Item = Result<v1::ClientFrame, Status>> + Send + Unpin + 'static,
{
    let (out, rx) = mpsc::channel(OUTBOUND_DEPTH);
    tokio::spawn(run(daemon, actor, ctx, inbound, out));
    Outbound { rx, ended: false }
}

/// Where a subscribe's environment is served.
enum Served {
    Here,
    /// A linked peer, reached through this host as gateway.
    Peer,
}

/// Whether the caller must prove each read: a paired device or a relaying peer. Owner, agent and
/// legacy-device callers carry no proof and are served as before.
fn proof_required(daemon: &AkortDaemon, ctx: &ConnCtx, actor: &Actor) -> bool {
    ctx.mesh_peer.is_some()
        || (matches!(actor.kind, ActorKind::Device)
            && daemon.mesh().device_grant(&actor.device).is_some())
}

const NOT_SERVED: &str = "stream environment is not served by this host";
const NO_LOCAL_PEER_STREAMS: &str = "peer environments cannot be streamed by local callers on this host; subscribe from a paired device";

/// Self is served here; a peer environment only through the gateway for a proving caller; else not found.
async fn route(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    actor: &Actor,
    environment: &str,
) -> Result<Served, Status> {
    if environment == daemon.environment_id() {
        return Ok(Served::Here);
    }
    if ctx.mesh_peer.is_some() {
        return Err(Status::not_found(NOT_SERVED));
    }
    if !proof_required(daemon, ctx, actor) {
        return Err(Status::not_found(NO_LOCAL_PEER_STREAMS));
    }
    pinned_peer(daemon, environment)
        .await
        .ok_or_else(|| Status::not_found(NOT_SERVED))
}

async fn pinned_peer(daemon: &Arc<AkortDaemon>, environment: &str) -> Option<Served> {
    let env = environment.to_owned();
    let pinned = daemon
        .store
        .read_sql(move |conn| {
            Ok(conn
                .query_row(
                    "SELECT noise_x25519_pub FROM mesh_peer_pins WHERE env_id = ?1 AND revoked = 0",
                    [env],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()?)
        })
        .await
        .ok()??;
    let noise_static: [u8; 32] = pinned.try_into().ok()?;
    let peer = daemon.mesh().peer_by_static(&noise_static)?;
    (peer.env_id == environment).then_some(Served::Peer)
}

fn subscribe_sha256(request: &v1::SubscribeRequest) -> [u8; 32] {
    let target = request.target.as_ref().map(|t| canon::TargetFields {
        environment_id: &t.environment_id,
        project_id: t.project_id.as_deref(),
        mission_id: t.mission_id.as_deref(),
        node_id: t.node_id.as_deref(),
        thread_id: t.thread_id.as_deref(),
        turn_id: t.turn_id.as_deref(),
        entity_id: t.entity_id.as_deref(),
        owner_epoch: t.owner_epoch,
    });
    canon::subscribe_request_sha256(&canon::SubscribeRequestFields {
        interest_id: &request.interest_id,
        generation: request.generation,
        target,
        collection: &request.collection,
        filter: &request.filter,
        after_cursor: request.after_cursor,
        stream_epoch: request.stream_epoch.as_deref(),
    })
}

/// A proof covers exactly this subscription: its `subscription_id` is the `interest_id` and its
/// scope digest is the one derived from the request's collection, filter and target. Checked before any nonce is consumed.
fn bound_to_subscription(
    proof: &v1::DeviceReadProof,
    request: &v1::SubscribeRequest,
) -> Result<(), Status> {
    if proof.subscription_id.as_deref() != Some(request.interest_id.as_str()) {
        return Err(Status::permission_denied(
            "read proof subscription_id is not the interest_id",
        ));
    }
    if proof.interest_scope_digest != subscribe_request_scope_digest(request) {
        return Err(Status::permission_denied(
            "read proof interest scope is not the subscribed scope",
        ));
    }
    Ok(())
}

/// Every subscribe and resubscribe, replay included, is admitted on its own fresh proof.
/// Returns the revocation/expiry gate (if proof-gated) plus the verified subscriber `Actor`
/// whose principal governs import transcript visibility (for relayed reads, the proof's verified
/// principal, never the relaying transport peer).
async fn admit(
    daemon: &Arc<AkortDaemon>,
    ctx: &ConnCtx,
    actor: &Actor,
    request: &v1::SubscribeRequest,
    served: &Served,
) -> Result<(Option<Arc<Gate>>, Actor), Status> {
    let sha256 = subscribe_sha256(request);
    let read = ReadRequest {
        method: SYNC_EVENTS_METHOD,
        request_sha256: &sha256,
        scope: Scope::Read,
        scope_digest: &subscribe_request_scope_digest(request),
    };
    let authorized = match served {
        Served::Here if !proof_required(daemon, ctx, actor) => return Ok((None, actor.clone())),
        Served::Here => {
            let proof = request
                .read_proof
                .as_ref()
                .ok_or_else(|| Status::unauthenticated("read_proof is required"))?;
            // A relaying peer proves for its device; a direct caller proves for itself.
            if ctx.mesh_peer.is_none()
                && (proof.device_id != actor.device || proof.principal_id != actor.principal)
            {
                return Err(Status::permission_denied(
                    "read proof does not belong to the caller",
                ));
            }
            bound_to_subscription(proof, request)?;
            verify_read_proof(daemon, ctx, actor, proof, read).await?
        }
        Served::Peer => {
            for proof in [&request.gateway_read_proof, &request.read_proof]
                .into_iter()
                .flatten()
            {
                bound_to_subscription(proof, request)?;
            }
            let gateway = GatewayReadRequest {
                gateway_read_proof: request.gateway_read_proof.as_ref(),
                read_proof: request.read_proof.as_ref(),
                read,
                live_tail: true,
            };
            match authorize_gateway_read(daemon, ctx, actor, gateway).await? {
                GatewayRead::Upstream { authorized } => authorized,
                GatewayRead::Hit { .. } => {
                    return Err(Status::internal("a live tail is never served from cache"));
                }
            }
        }
    };
    let subscriber = match served {
        Served::Here => Actor::device(
            authorized.principal_id.clone(),
            authorized.device_id.clone(),
        ),
        Served::Peer => actor.clone(),
    };
    // On the gateway path `authorized` is the gateway's own proof; the relayed destination
    // `read_proof` expires separately and the stream must not outlive either. It was verified, so
    // an unreadable expiry cannot happen; it fails closed as already expired.
    let destination_expires_at_ms = match served {
        Served::Here => None,
        Served::Peer => Some(
            request
                .read_proof
                .as_ref()
                .and_then(|proof| proof.expires_at.as_ref())
                .and_then(|at| canon::timestamp_ms(at).ok())
                .unwrap_or(0),
        ),
    };
    Gate::new(daemon, &authorized, destination_expires_at_ms)
        .map(|gate| (Some(gate), subscriber))
        .ok_or_else(|| Status::permission_denied("read access changed"))
}

async fn run<S>(
    daemon: Arc<AkortDaemon>,
    actor: Actor,
    ctx: ConnCtx,
    mut inbound: S,
    out: mpsc::Sender<Queued>,
) where
    S: Stream<Item = Result<v1::ClientFrame, Status>> + Send + Unpin + 'static,
{
    if matches!(actor.kind, ActorKind::Bridge { .. }) {
        fail(
            &out,
            Status::permission_denied("bridge credentials cannot stream events"),
        )
        .await;
        return;
    }
    // Subscribe before checking revocation so no commit between the two is missed.
    let mut revocations = daemon.store.events.subscribe();
    if daemon.is_device_revoked(&actor.device) {
        fail(&out, Status::permission_denied("device revoked")).await;
        return;
    }
    let (lapsed_tx, mut lapsed) = mpsc::channel::<Status>(1);
    let mut interests: HashMap<String, Interest> = HashMap::new();
    loop {
        tokio::select! {
            biased;
            Some(status) = lapsed.recv() => {
                for interest in interests.into_values() {
                    interest.stop();
                }
                fail(&out, status).await;
                return;
            }
            batch = revocations.recv() => {
                match batch {
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                        if daemon.is_device_revoked(&actor.device) {
                            for interest in interests.into_values() {
                                interest.stop();
                            }
                            fail(&out, Status::permission_denied("device revoked")).await;
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            frame = inbound.next() => {
                let Some(Ok(frame)) = frame else {
                    break;
                };
                if daemon.is_device_revoked(&actor.device) {
                    for interest in interests.into_values() {
                        interest.stop();
                    }
                    fail(&out, Status::permission_denied("device revoked")).await;
                    return;
                }
                match frame.frame {
                    Some(ClientFrame::Subscribe(request)) => {
                        let environment = request
                            .target
                            .as_ref()
                            .map(|t| t.environment_id.as_str())
                            .unwrap_or_default();
                        let served = match route(&daemon, &ctx, &actor, environment).await {
                            Ok(served) => served,
                            Err(status) => {
                                fail(&out, status).await;
                                break;
                            }
                        };
                        if request.interest_id.is_empty() {
                            fail(&out, Status::invalid_argument("interest_id is required")).await;
                            break;
                        }
                        if let Some(existing) = interests.get(&request.interest_id) {
                            if request.generation <= existing.generation {
                                continue;
                            }
                            existing.halt();
                        }
                        let (gate, subscriber) =
                            match admit(&daemon, &ctx, &actor, &request, &served).await {
                                Ok(admitted) => admitted,
                                Err(status) => {
                                    fail(&out, status).await;
                                    break;
                                }
                            };
                        let guard = gate.clone().map(|gate| {
                            let clock = daemon.mesh().clock().clone();
                            let lapsed = lapsed_tx.clone();
                            tokio::spawn(async move {
                                let _ = lapsed.try_send(gate.lapse(clock).await);
                            })
                        });
                        let id = request.interest_id.clone();
                        let generation = request.generation;
                        let sink = Sink {
                            tx: out.clone(),
                            gate: gate.clone(),
                        };
                        let task = match served {
                            Served::Here => tokio::spawn(serve_interest(
                                daemon.clone(),
                                actor.device.clone(),
                                subscriber,
                                request,
                                sink,
                            )),
                            Served::Peer => tokio::spawn(serve_upstream(
                                daemon.clone(),
                                request,
                                sink,
                            )),
                        };
                        interests.insert(
                            id,
                            Interest {
                                generation,
                                acked: 0,
                                task,
                                guard,
                                gate,
                            },
                        );
                    }
                    Some(ClientFrame::Ack(ack)) => {
                        if let Some(interest) = interests.get_mut(&ack.interest_id)
                            && interest.generation == ack.generation
                        {
                            interest.acked = interest.acked.max(ack.cursor);
                            tracing::trace!(interest = %ack.interest_id, cursor = interest.acked, "ack");
                        }
                    }
                    Some(ClientFrame::Close(close)) => {
                        if interests
                            .get(&close.interest_id)
                            .is_some_and(|interest| interest.generation == close.generation)
                            && let Some(interest) = interests.remove(&close.interest_id)
                        {
                            interest.stop();
                        }
                    }
                    None => {
                        fail(&out, Status::invalid_argument("empty client frame")).await;
                        break;
                    }
                }
            }
        }
    }
    for interest in interests.into_values() {
        interest.stop();
    }
}

/// Relays one interest to its destination over a fresh mesh connection. The destination re-verifies
/// the request's `read_proof`; every relayed frame still leaves through this interest's gate.
async fn serve_upstream(daemon: Arc<AkortDaemon>, mut request: v1::SubscribeRequest, sink: Sink) {
    let env_id = request
        .target
        .as_ref()
        .map(|t| t.environment_id.clone())
        .unwrap_or_default();
    let upstream = async {
        let session = peer_session(&daemon, &env_id).await?;
        // The gateway proof is bound to the client's connection and means nothing past this host.
        request.gateway_read_proof = None;
        let (tx, rx) = mpsc::channel(1);
        let subscribe = v1::ClientFrame {
            frame: Some(ClientFrame::Subscribe(request)),
        };
        tx.send(subscribe)
            .await
            .map_err(|_| Status::internal("upstream request closed"))?;
        let response = EventStreamServiceClient::new(session.channel)
            .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await?;
        Ok::<_, Status>((tx, response.into_inner()))
    };
    let (_requests, mut frames) = match upstream.await {
        Ok(opened) => opened,
        Err(status) => {
            if status.code() == tonic::Code::Unavailable {
                daemon.mesh().peer_router().invalidate(&env_id);
            }
            let _ = sink.queue(Err(status)).await;
            return;
        }
    };
    while let Some(frame) = frames.next().await {
        let failed = frame
            .as_ref()
            .is_err_and(|s| s.code() == tonic::Code::Unavailable);
        if failed {
            daemon.mesh().peer_router().invalidate(&env_id);
        }
        let ended = frame.is_err();
        if !sink.queue(frame).await || ended {
            return;
        }
    }
}

async fn resolve_stream_viewer<'a>(
    daemon: &AkortDaemon,
    subscriber: &'a Actor,
) -> Option<crate::authz::Viewer<'a>> {
    let (role, allow) = match &subscriber.kind {
        ActorKind::Agent { role_key, .. } => {
            let role_key = role_key.clone();
            daemon
                .store
                .read_sql(move |conn| {
                    Ok((
                        crate::authz::effective_role_class(conn, &role_key),
                        crate::authz::role_allowlist(conn, &role_key),
                    ))
                })
                .await
                .ok()?
        }
        _ => (None, None),
    };
    Some(crate::authz::Viewer::new(subscriber, role, allow))
}

fn event_has_imported_transcript(event: &v1::Event) -> bool {
    matches!(
        event.change.as_ref(),
        Some(Change::TranscriptItem(item))
            if item.thread_id.starts_with(crate::import::IMPORT_THREAD_PREFIX)
    )
}

fn imported_event_visible_with_viewer(
    daemon: &AkortDaemon,
    viewer: Option<&crate::authz::Viewer<'_>>,
    event: &v1::Event,
) -> bool {
    let Some(Change::TranscriptItem(item)) = event.change.as_ref() else {
        return true;
    };
    if !item
        .thread_id
        .starts_with(crate::import::IMPORT_THREAD_PREFIX)
    {
        return true;
    }
    let Some(viewer) = viewer else {
        return false;
    };
    daemon.read(|state| crate::authz::imported_transcript_item_visible_to(state, viewer, item))
}

async fn serve_interest(
    daemon: Arc<AkortDaemon>,
    device_id: String,
    subscriber: Actor,
    request: v1::SubscribeRequest,
    out: Sink,
) {
    let interest_id = request.interest_id.clone();
    let generation = request.generation;
    // Subscribe before reading the head so no commit between the two is missed.
    let mut live = daemon.store.events.subscribe();
    let revoked = || {
        daemon.is_device_revoked(&device_id)
            || (!subscriber.device.is_empty()
                && subscriber.device != device_id
                && daemon.is_device_revoked(&subscriber.device))
    };
    if revoked() {
        return;
    }
    let head = daemon.head();
    let same_epoch = request
        .stream_epoch
        .as_deref()
        .is_none_or(|epoch| epoch == daemon.stream_epoch());
    let start = match request.after_cursor {
        Some(after) if same_epoch && after <= head => after,
        _ => head,
    };
    if !out
        .frame(Frame::Ready(v1::SubscribeReady {
            interest_id: interest_id.clone(),
            generation,
            snapshot_cursor: start,
        }))
        .await
    {
        return;
    }
    let delta = |cursor: u64, event: v1::Event| {
        Frame::Delta(v1::DeltaFrame {
            cursor,
            interest_id: interest_id.clone(),
            generation,
            event: Some(event),
        })
    };
    let gap = |from: u64, to: u64, reason: &str| {
        Frame::Gap(v1::GapFrame {
            interest_id: interest_id.clone(),
            generation,
            from_cursor: from,
            to_cursor: to,
            reason: reason.to_owned(),
        })
    };
    let caught_up = |cursor: u64| {
        Frame::CaughtUp(v1::CaughtUpFrame {
            interest_id: interest_id.clone(),
            generation,
            cursor,
        })
    };
    let mut last = start;
    while last < head {
        if revoked() || !out.is_current() {
            return;
        }
        let env = daemon.environment_id().to_owned();
        let epoch = daemon.stream_epoch().to_owned();
        let after = last;
        let page = daemon
            .store
            .read_sql(move |conn| read_events(conn, &env, &epoch, after, head, REPLAY_PAGE))
            .await;
        let events = match page {
            Ok(events) if !events.is_empty() => events,
            _ => {
                let _ = out.frame(gap(last, head, "replay_unavailable")).await;
                return;
            }
        };
        let replay_viewer = if events
            .iter()
            .any(|(_, ev, _)| event_has_imported_transcript(ev))
        {
            resolve_stream_viewer(&daemon, &subscriber).await
        } else {
            None
        };
        for (cursor, event, scope) in events {
            if revoked() || !out.is_current() {
                return;
            }
            // Events committed before scopes were persisted cannot be filtered faithfully.
            let Some(scope) = scope else {
                let _ = out.frame(gap(last, head, "replay_unscoped")).await;
                return;
            };
            let matched =
                matches(
                    &request.collection,
                    &request.filter,
                    request.target.as_ref(),
                    &event,
                    &scope,
                ) && imported_event_visible_with_viewer(&daemon, replay_viewer.as_ref(), &event);
            if matched && !out.frame(delta(cursor, event)).await {
                return;
            }
            last = cursor;
        }
    }
    if revoked() || !out.is_current() || !out.frame(caught_up(head)).await {
        return;
    }
    last = head;
    loop {
        match live.recv().await {
            Ok(batch) => {
                if revoked() || !out.is_current() {
                    return;
                }
                if batch.head <= last {
                    continue;
                }
                let batch_viewer = if batch
                    .events
                    .iter()
                    .any(|(_, ev, _)| event_has_imported_transcript(ev))
                {
                    resolve_stream_viewer(&daemon, &subscriber).await
                } else {
                    None
                };
                for (cursor, event, scope) in batch.events.iter() {
                    if *cursor <= last {
                        continue;
                    }
                    let matched = matches(
                        &request.collection,
                        &request.filter,
                        request.target.as_ref(),
                        event,
                        scope,
                    ) && imported_event_visible_with_viewer(
                        &daemon,
                        batch_viewer.as_ref(),
                        event,
                    );
                    if matched {
                        if !out.frame(delta(*cursor, event.clone())).await {
                            return;
                        }
                        if crate::failpoint_async!(
                            daemon.mesh(),
                            crate::mesh::failpoint::Point::StreamAfterLiveQueue
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                }
                last = batch.head;
                if revoked() || !out.frame(caught_up(last)).await {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                if revoked() {
                    return;
                }
                let _ = out.frame(gap(last, daemon.head(), "overflow")).await;
                return;
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use akort_mesh::canon::DestinationBinding;
    use ed25519_dalek::SigningKey;

    use super::*;
    use crate::daemon::DaemonConfig;
    use crate::mesh::clock::FakeBootClock;
    use crate::mesh::{
        ChannelBinding, DeviceGrant, Locality, PeerPin, ScopeSet, Transport, insert_device_key,
        pin_peer,
    };

    const T0: i64 = 1_800_000_000_000;
    const DEVICE_X25519: [u8; 32] = [9; 32];

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("akort-stream-{}", uuid::Uuid::now_v7()));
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

    async fn open(dir: &TempDir, clock: &Arc<FakeBootClock>) -> Arc<AkortDaemon> {
        let daemon = AkortDaemon::open(
            DaemonConfig::new(&dir.0)
                .with_environment("env-a", "env-a")
                .with_mesh_clock(clock.clone()),
        )
        .expect("open daemon");
        let grant = DeviceGrant {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            ed25519_pub: device_key().verifying_key().to_bytes(),
            x25519_pub: DEVICE_X25519,
            scopes: ScopeSet::of(&[Scope::Read]),
            revoked: false,
        };
        let peer = PeerPin {
            env_id: "env-b".into(),
            ed25519_pub: [1; 32],
            noise_x25519_pub: [7; 32],
            sealing_x25519_pub: [0; 32],
            revoked: false,
        };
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

    fn phone() -> Actor {
        Actor::device("owner", "phone")
    }

    fn direct() -> ConnCtx {
        ConnCtx {
            locality: Locality::Remote,
            transport: Transport::CoordNoise,
            binding: ChannelBinding::Noise([4; 32]),
            mesh_peer: None,
            device_static: Some(DEVICE_X25519),
        }
    }

    fn subscribe(env: &str, generation: u64) -> v1::SubscribeRequest {
        v1::SubscribeRequest {
            interest_id: "i".into(),
            generation,
            target: Some(v1::Target {
                environment_id: env.into(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// `request` with a `read_proof` that expires `ttl_ms` after `T0`.
    fn proved(request: v1::SubscribeRequest, nonce: u8, ttl_ms: u64) -> v1::SubscribeRequest {
        let (scope, subscription) = (
            subscribe_request_scope_digest(&request),
            request.interest_id.clone(),
        );
        proved_as(request, nonce, ttl_ms, scope, Some(&subscription))
    }

    /// Like `proved`, but signing an arbitrary scope and `subscription_id`.
    fn proved_as(
        mut request: v1::SubscribeRequest,
        nonce: u8,
        ttl_ms: u64,
        interest: [u8; 32],
        subscription_id: Option<&str>,
    ) -> v1::SubscribeRequest {
        let sha256 = subscribe_sha256(&request);
        let binding = canon::h_cd(DestinationBinding::NoiseHandshake(&[4; 32]));
        let (issued_at_ms, expires_at_ms) = (T0 as u64, T0 as u64 + ttl_ms);
        let message = canon::device_read_proof(&canon::DeviceReadProofFields {
            device_id: "phone",
            principal_id: "owner",
            destination_env_id: "env-a",
            method: SYNC_EVENTS_METHOD,
            request_sha256: &sha256,
            subscription_id,
            interest_scope_digest: &interest,
            channel_binding_hash: &binding,
            read_nonce: &[nonce; 16],
            issued_at_ms,
            expires_at_ms,
        });
        request.read_proof = Some(v1::DeviceReadProof {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            destination_env_id: "env-a".into(),
            subscription_id: subscription_id.map(str::to_owned),
            interest_scope_digest: interest.to_vec(),
            channel_binding_hash: binding.to_vec(),
            read_nonce: vec![nonce; 16],
            issued_at: canon::timestamp_from_ms(issued_at_ms).ok(),
            expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
            device_ed25519_sig: canon::sign(&device_key(), &message).to_vec(),
            method: SYNC_EVENTS_METHOD.into(),
            request_sha256: sha256.to_vec(),
        });
        request
    }

    type Inbound = mpsc::Sender<Result<v1::ClientFrame, Status>>;

    fn open_stream(
        daemon: &Arc<AkortDaemon>,
        actor: Actor,
        ctx: ConnCtx,
        request: v1::SubscribeRequest,
    ) -> (Inbound, Outbound) {
        let (tx, rx) = mpsc::channel(4);
        let frames = sync_events(
            daemon.clone(),
            actor,
            ctx,
            tokio_stream::wrappers::ReceiverStream::new(rx),
        );
        tx.try_send(Ok(v1::ClientFrame {
            frame: Some(ClientFrame::Subscribe(request)),
        }))
        .expect("subscribe");
        (tx, frames)
    }

    async fn next(frames: &mut Outbound) -> Option<Result<v1::ServerFrame, Status>> {
        tokio::time::timeout(Duration::from_secs(10), frames.next())
            .await
            .expect("frame within deadline")
    }

    async fn first_error(frames: &mut Outbound) -> Status {
        loop {
            match next(frames).await.expect("stream open") {
                Ok(_) => {}
                Err(status) => return status,
            }
        }
    }

    fn authorized(daemon: &AkortDaemon, expires_at_ms: u64) -> ReadAuthorized {
        ReadAuthorized {
            device_id: "phone".into(),
            principal_id: "owner".into(),
            destination_env_id: "env-a".into(),
            interest_scope_digest: subscribe_request_scope_digest(&subscribe("env-a", 1)),
            expires_at_ms,
            authz_epoch: daemon.mesh().authz_epoch("phone"),
        }
    }

    fn ready() -> v1::ServerFrame {
        v1::ServerFrame {
            frame: Some(Frame::CaughtUp(v1::CaughtUpFrame::default())),
        }
    }

    fn queue(gate: &Arc<Gate>, rx: usize) -> (mpsc::Sender<Queued>, Outbound) {
        let (tx, frames) = mpsc::channel(8);
        for _ in 0..rx {
            tx.try_send(Queued {
                frame: Ok(ready()),
                gate: Some(gate.clone()),
            })
            .expect("queue");
        }
        (
            tx,
            Outbound {
                rx: frames,
                ended: false,
            },
        )
    }

    #[tokio::test]
    async fn bridge_actor_stream_is_refused_before_subscribing_or_delivering_events() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let (_tx, mut frames) = open_stream(
            &daemon,
            Actor::bridge("tok-1", "default"),
            direct(),
            subscribe("env-a", 1),
        );
        let denied = next(&mut frames)
            .await
            .expect("stream item")
            .expect_err("bridge denied");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert_eq!(denied.message(), "bridge credentials cannot stream events");
        assert!(next(&mut frames).await.is_none(), "no events are delivered");
    }

    #[tokio::test]
    async fn a_downgrade_drops_every_queued_frame() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let gate =
            Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 60_000), None).expect("gate");
        let (_tx, mut frames) = queue(&gate, 3);

        assert!(next(&mut frames).await.expect("frame").is_ok());
        daemon.mesh().bump_authz_epoch("phone");
        let denied = next(&mut frames).await.expect("item").expect_err("denied");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(next(&mut frames).await.is_none(), "queued frames are gone");
    }

    fn lapsing(gate: &Arc<Gate>, clock: &Arc<FakeBootClock>) -> JoinHandle<Status> {
        let (gate, clock): (_, Arc<dyn BootClock>) = (gate.clone(), clock.clone());
        tokio::spawn(async move { gate.lapse(clock).await })
    }

    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_frame_queued_before_expiry_is_dropped_at_emission() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let gate = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 150), None).expect("gate");
        let (_tx, mut frames) = queue(&gate, 2);
        let lapse = lapsing(&gate, &clock);

        clock.advance(Duration::from_millis(149));
        settle().await;
        assert!(!lapse.is_finished(), "the deadline has not fired yet");
        assert!(
            next(&mut frames).await.expect("frame").is_ok(),
            "still inside the proof's lifetime"
        );

        clock.advance(Duration::from_millis(1));
        let status = lapse.await.expect("lapse task");
        assert_eq!(status.message(), "read proof expired");
        let denied = next(&mut frames).await.expect("item").expect_err("expired");
        assert_eq!(denied.code(), tonic::Code::PermissionDenied);
        assert!(
            next(&mut frames).await.is_none(),
            "the queued frame is gone"
        );
    }

    #[tokio::test]
    async fn the_earlier_of_the_gateway_and_destination_proofs_ends_the_stream() {
        for (gateway_ms, destination_ms) in [(60_000, 100), (100, 60_000), (100, 100)] {
            let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
            let daemon = open(&dir, &clock).await;
            let verified = authorized(&daemon, T0 as u64 + gateway_ms);
            let gate =
                Gate::new(&daemon, &verified, Some(T0 as u64 + destination_ms)).expect("gate");
            let (_tx, mut frames) = queue(&gate, 1);
            let lapse = lapsing(&gate, &clock);

            clock.advance(Duration::from_millis(99));
            settle().await;
            assert!(!lapse.is_finished(), "{gateway_ms}/{destination_ms}");
            clock.advance(Duration::from_millis(1));
            let status = lapse.await.expect("lapse task");
            assert_eq!(status.message(), "read proof expired");
            let denied = next(&mut frames).await.expect("item").expect_err("expired");
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);
            assert!(next(&mut frames).await.is_none());
        }
    }

    #[tokio::test]
    async fn a_clock_step_past_the_expiry_ends_the_stream_and_a_step_back_re_arms_it() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let gate = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 1_000), None).expect("gate");
        let (_tx, mut frames) = queue(&gate, 1);
        let lapse = lapsing(&gate, &clock);

        clock.set_realtime(T0 - 5_000);
        settle().await;
        assert!(!lapse.is_finished());
        assert!(next(&mut frames).await.expect("frame").is_ok());
        clock.set_realtime(T0 + 1_000);
        assert_eq!(
            lapse.await.expect("lapse task").message(),
            "read proof expired"
        );
        assert!(!gate.is_current());
    }

    /// An interest as `run` holds it, with its expiry task armed on the fake clock.
    fn interest(gate: &Arc<Gate>, generation: u64, clock: &Arc<FakeBootClock>) -> Interest {
        let (guarded, clock): (_, Arc<dyn BootClock>) = (gate.clone(), clock.clone());
        Interest {
            generation,
            acked: 0,
            task: tokio::spawn(std::future::pending::<()>()),
            guard: Some(tokio::spawn(async move {
                let _ = guarded.lapse(clock).await;
            })),
            gate: Some(gate.clone()),
        }
    }

    fn marker() -> v1::ServerFrame {
        v1::ServerFrame {
            frame: Some(Frame::Ready(Default::default())),
        }
    }

    fn gated(gate: &Arc<Gate>) -> Queued {
        Queued {
            frame: Ok(ready()),
            gate: Some(gate.clone()),
        }
    }

    #[tokio::test]
    async fn a_closed_interests_queued_frames_are_never_emitted_after_expiry() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let gate = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 150), None).expect("gate");
        let (tx, mut frames) = queue(&gate, 2);
        let closed = interest(&gate, 1, &clock);

        closed.stop();
        clock.advance(Duration::from_millis(500));
        settle().await;
        tx.try_send(gated(&gate))
            .expect("a late frame of the dead interest");
        tx.try_send(Queued {
            frame: Ok(marker()),
            gate: None,
        })
        .expect("another interest's frame");

        let first = next(&mut frames)
            .await
            .expect("item")
            .expect("not an error");
        assert!(
            matches!(first.frame, Some(Frame::Ready(_))),
            "nothing of the closed interest is emitted, and the stream is not torn down"
        );
    }

    #[tokio::test]
    async fn a_resubscribe_drops_the_old_generations_frames_and_gives_the_new_one_its_own_gate() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let old = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 150), None).expect("gate");
        let new = Gate::new(&daemon, &authorized(&daemon, T0 as u64 + 60_000), None).expect("gate");
        let (tx, mut frames) = queue(&old, 2);
        let replaced = interest(&old, 1, &clock);
        let current = interest(&new, 2, &clock);

        replaced.halt();
        tx.try_send(Queued {
            frame: Ok(marker()),
            gate: Some(new.clone()),
        })
        .expect("the new generation's frame");
        clock.advance(Duration::from_millis(500));
        settle().await;

        let first = next(&mut frames)
            .await
            .expect("item")
            .expect("not an error");
        assert!(
            matches!(first.frame, Some(Frame::Ready(_))),
            "the old generation's queued frames are dropped; the new one outlives their expiry"
        );
        assert!(!current.guard.as_ref().expect("guard").is_finished());
        current.stop();
    }

    #[tokio::test]
    async fn a_gate_is_refused_once_the_epoch_moved_after_verification() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let verified = authorized(&daemon, T0 as u64 + 60_000);
        daemon.mesh().bump_authz_epoch("phone");
        assert!(Gate::new(&daemon, &verified, None).is_none());
    }

    #[tokio::test]
    async fn a_proof_scoped_by_the_shared_helper_is_admitted() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let mut request = subscribe("env-a", 1);
        request.collection = "missions".into();
        request.filter = "open".into();
        let target = request.target.as_mut().expect("target");
        target.mission_id = Some("m-1".into());
        target.node_id = Some("n-1".into());
        let scope = subscribe_request_scope_digest(&request);
        let subscription = request.interest_id.clone();
        let request = proved_as(request, 1, 60_000, scope, Some(&subscription));
        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
        let first = next(&mut frames).await.expect("ready").expect("admitted");
        assert!(matches!(first.frame, Some(Frame::Ready(_))));
    }

    #[tokio::test]
    async fn a_paired_device_needs_a_fresh_proof_on_every_subscribe() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;

        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), subscribe("env-a", 1));
        let missing = first_error(&mut frames).await;
        assert_eq!(missing.code(), tonic::Code::Unauthenticated);

        let request = proved(subscribe("env-a", 1), 1, 60_000);
        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request.clone());
        let first = next(&mut frames).await.expect("ready").expect("ok");
        assert!(matches!(first.frame, Some(Frame::Ready(_))));

        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
        let replayed = first_error(&mut frames).await;
        assert_eq!(replayed.message(), "read nonce already used");

        let mut other = proved(subscribe("env-a", 1), 2, 60_000);
        other.after_cursor = Some(0);
        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), other);
        let swapped = first_error(&mut frames).await;
        assert_eq!(
            swapped.code(),
            tonic::Code::PermissionDenied,
            "proof covers another request"
        );
    }

    #[tokio::test]
    async fn a_proof_names_this_interest_and_collection_on_every_resubscribe() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let mut request = subscribe("env-a", 1);
        request.collection = "plan".into();

        let wrong = [
            proved_as(
                request.clone(),
                1,
                60_000,
                subscribe_request_scope_digest(&subscribe("env-a", 1)),
                Some("i"),
            ),
            proved_as(
                request.clone(),
                2,
                60_000,
                subscribe_request_scope_digest(&request),
                Some("other"),
            ),
            proved_as(
                request.clone(),
                3,
                60_000,
                subscribe_request_scope_digest(&request),
                None,
            ),
        ];
        for bad in wrong {
            let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), bad);
            let denied = first_error(&mut frames).await;
            assert_eq!(denied.code(), tonic::Code::PermissionDenied);
            assert!(denied.message().starts_with("read proof "), "{denied:?}");
        }

        let (tx, mut frames) = open_stream(
            &daemon,
            phone(),
            direct(),
            proved(request.clone(), 4, 60_000),
        );
        assert!(matches!(
            next(&mut frames).await.expect("ready").expect("ok").frame,
            Some(Frame::Ready(_))
        ));
        let mut resubscribe = request;
        resubscribe.generation = 2;
        resubscribe.after_cursor = Some(0);
        let stale = proved(resubscribe.clone(), 5, 60_000);
        let mut stolen = stale.clone();
        stolen.interest_id = "j".into();
        tx.send(Ok(v1::ClientFrame {
            frame: Some(ClientFrame::Subscribe(stolen)),
        }))
        .await
        .expect("resubscribe");
        assert_eq!(
            first_error(&mut frames).await.code(),
            tonic::Code::PermissionDenied
        );
    }

    #[tokio::test]
    async fn a_proof_signed_for_a_narrow_scope_cannot_subscribe_wider() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;
        let mut narrow = subscribe("env-a", 1);
        narrow.collection = "plan".into();
        narrow.filter = "a".into();
        if let Some(target) = narrow.target.as_mut() {
            target.mission_id = Some("m1".into());
        }
        let signed = proved(narrow.clone(), 1, 60_000);

        let widen: [fn(&mut v1::SubscribeRequest); 5] = [
            |r| r.filter.clear(),
            |r| r.collection = "*".into(),
            |r| r.target.as_mut().expect("target").mission_id = None,
            |r| r.target.as_mut().expect("target").entity_id = Some("e".into()),
            |r| r.target.as_mut().expect("target").thread_id = Some("t".into()),
        ];
        for (i, widen) in widen.into_iter().enumerate() {
            let mut wide = narrow.clone();
            widen(&mut wide);
            assert_ne!(
                subscribe_request_scope_digest(&wide),
                subscribe_request_scope_digest(&narrow)
            );

            // The narrow proof attached to the wider request.
            let mut stolen = wide.clone();
            stolen.read_proof = signed.read_proof.clone();
            // A proof that signs the wider request but only the narrow scope.
            let nonce = 10 + i as u8;
            let understated = proved_as(
                wide,
                nonce,
                60_000,
                subscribe_request_scope_digest(&narrow),
                Some("i"),
            );
            for request in [stolen, understated] {
                let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
                let denied = first_error(&mut frames).await;
                assert_eq!(denied.code(), tonic::Code::PermissionDenied);
                assert_eq!(
                    denied.message(),
                    "read proof interest scope is not the subscribed scope"
                );
            }
        }

        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), signed);
        assert!(matches!(
            next(&mut frames).await.expect("ready").expect("ok").frame,
            Some(Frame::Ready(_))
        ));
    }

    #[tokio::test]
    async fn the_stream_ends_when_the_proof_expires_or_access_is_revoked() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;

        let request = proved(subscribe("env-a", 1), 1, 60_000);
        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
        assert!(matches!(
            next(&mut frames).await.expect("ready").expect("ok").frame,
            Some(Frame::Ready(_))
        ));
        clock.advance(Duration::from_secs(61));
        let expired = first_error(&mut frames).await;
        assert_eq!(expired.code(), tonic::Code::PermissionDenied);
        assert!(
            ["read proof expired", "read access changed or expired"].contains(&expired.message()),
            "either the idle-stream timer or the emission check ends it: {}",
            expired.message()
        );
        assert!(next(&mut frames).await.is_none());

        clock.set_realtime(T0);
        let request = proved(subscribe("env-a", 1), 3, 60_000);
        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), request);
        assert!(matches!(
            next(&mut frames).await.expect("ready").expect("ok").frame,
            Some(Frame::Ready(_))
        ));
        daemon.mesh().bump_authz_epoch("phone");
        let revoked = first_error(&mut frames).await;
        assert_eq!(revoked.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn environments_route_to_self_a_peer_gateway_or_not_found() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;

        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), subscribe("env-zzz", 1));
        let unknown = first_error(&mut frames).await;
        assert_eq!(unknown.code(), tonic::Code::NotFound);
        assert_eq!(unknown.message(), NOT_SERVED);

        let (_tx, mut frames) = open_stream(&daemon, phone(), direct(), subscribe("env-b", 1));
        let no_gateway_proof = first_error(&mut frames).await;
        assert_eq!(no_gateway_proof.code(), tonic::Code::Unauthenticated);

        let local = ConnCtx::from_peer_transport(crate::PeerTransport::InProcess);
        let (_tx, mut frames) = open_stream(&daemon, Actor::owner(), local, subscribe("env-b", 1));
        let owner_to_peer = first_error(&mut frames).await;
        assert_eq!(
            owner_to_peer.code(),
            tonic::Code::NotFound,
            "local callers stay on this host"
        );
    }

    async fn collect_until_caught_up(frames: &mut Outbound) -> Vec<v1::TranscriptItem> {
        let mut items = Vec::new();
        loop {
            match next(frames).await.expect("frame").expect("ok").frame {
                Some(Frame::Delta(delta)) => {
                    if let Some(v1::event::Change::TranscriptItem(item)) =
                        delta.event.and_then(|e| e.change)
                    {
                        items.push(item);
                    }
                }
                Some(Frame::CaughtUp(_)) => return items,
                Some(Frame::Ready(_)) => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }

    fn imported_item(
        tx: &mut crate::storage::Tx,
        id: &str,
        thread_id: &str,
        author_id: String,
        text: &str,
    ) {
        tx.put(v1::TranscriptItem {
            r#ref: Some(tx.make_ref("transcript", id, 1)),
            thread_id: thread_id.into(),
            turn_id: format!("turn-{thread_id}"),
            ordinal: 1,
            body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                author_id,
                text: text.into(),
                ..Default::default()
            })),
            ..Default::default()
        });
    }

    #[tokio::test]
    async fn sync_events_enforces_import_visibility_on_live_replay_and_relayed_reads() {
        let (dir, clock) = (TempDir::new(), Arc::new(FakeBootClock::new(T0)));
        let daemon = open(&dir, &clock).await;

        let bob_key = SigningKey::from_bytes(&[9; 32]);
        let bob_grant = DeviceGrant {
            device_id: "bob-phone".into(),
            principal_id: "principal-bob".into(),
            ed25519_pub: bob_key.verifying_key().to_bytes(),
            x25519_pub: [8; 32],
            scopes: ScopeSet::of(&[Scope::Read]),
            revoked: false,
        };
        daemon
            .host(move |tx| insert_device_key(tx, &bob_grant, b"bob-cert", 0))
            .await
            .expect("host")
            .expect("insert bob");

        let alice_author =
            crate::import::encode_imported_author(&crate::import::ImportedThreadScope {
                import_id: "imp-alice".into(),
                creator: "principal-alice".into(),
                mission_id: None,
                scrubbed: true,
            });
        let phone_author =
            crate::import::encode_imported_author(&crate::import::ImportedThreadScope {
                import_id: "imp-phone".into(),
                creator: "owner".into(),
                mission_id: None,
                scrubbed: true,
            });
        let bob_author =
            crate::import::encode_imported_author(&crate::import::ImportedThreadScope {
                import_id: "imp-bob".into(),
                creator: "principal-bob".into(),
                mission_id: None,
                scrubbed: true,
            });

        // 1. Live delivery to direct paired device `phone` (principal="owner").
        let mut live_req = subscribe("env-a", 1);
        live_req.collection = "transcript".into();
        let (_live_tx, mut live_frames) =
            open_stream(&daemon, phone(), direct(), proved(live_req, 10, 60_000));
        assert!(collect_until_caught_up(&mut live_frames).await.is_empty());

        let (a_auth, p_auth, b_auth) = (
            alice_author.clone(),
            phone_author.clone(),
            bob_author.clone(),
        );
        daemon
            .host(move |tx| {
                imported_item(tx, "tx-alice", "import-imp-alice", a_auth, "alice secret");
                imported_item(
                    tx,
                    "tx-legacy",
                    "import-legacy",
                    "import:legacy".into(),
                    "legacy unscrubbed",
                );
                imported_item(tx, "tx-phone", "import-imp-phone", p_auth, "phone own");
                imported_item(tx, "tx-bob", "import-imp-bob", b_auth, "bob own");
                imported_item(tx, "tx-normal", "thread-1", "agent-1".into(), "normal");
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed transcript events");

        let live_threads: Vec<String> = collect_until_caught_up(&mut live_frames)
            .await
            .into_iter()
            .map(|item| item.thread_id)
            .collect();
        assert_eq!(
            live_threads,
            vec!["import-imp-phone".to_owned(), "thread-1".to_owned()],
            "paired device live stream must hide foreign and legacy unscrubbed imports"
        );

        // 2. Replay from cursor 0 for direct paired device `phone`.
        let mut replay_req = subscribe("env-a", 1);
        replay_req.collection = "transcript".into();
        replay_req.after_cursor = Some(0);
        let (_replay_tx, mut replay_frames) =
            open_stream(&daemon, phone(), direct(), proved(replay_req, 11, 60_000));
        let replay_threads: Vec<String> = collect_until_caught_up(&mut replay_frames)
            .await
            .into_iter()
            .map(|item| item.thread_id)
            .collect();
        assert_eq!(
            replay_threads,
            vec!["import-imp-phone".to_owned(), "thread-1".to_owned()],
            "paired device replay must hide foreign and legacy unscrubbed imports"
        );

        // 3. Replay from cursor 0 for local Owner: sees scrubbed imports, NEVER legacy unscrubbed.
        let mut owner_req = subscribe("env-a", 1);
        owner_req.collection = "transcript".into();
        owner_req.after_cursor = Some(0);
        let local = ConnCtx::from_peer_transport(crate::PeerTransport::InProcess);
        let (_owner_tx, mut owner_frames) = open_stream(&daemon, Actor::owner(), local, owner_req);
        let owner_threads: Vec<String> = collect_until_caught_up(&mut owner_frames)
            .await
            .into_iter()
            .map(|item| item.thread_id)
            .collect();
        assert!(
            owner_threads.iter().all(|t| t != "import-legacy"),
            "owner replay must never emit unscrubbed legacy import rows: {owner_threads:?}"
        );
        assert!(owner_threads.iter().any(|t| t == "import-imp-alice"));
        assert!(owner_threads.iter().any(|t| t == "import-imp-phone"));

        // 4. Relayed read: transport actor is unrelated, verified proof carries principal-bob.
        let relayed_ctx = ConnCtx {
            locality: Locality::Remote,
            transport: Transport::CoordNoise,
            binding: ChannelBinding::Noise([7; 32]),
            mesh_peer: Some(crate::mesh::MeshPeer {
                env_id: "env-b".into(),
                noise_static: [7; 32],
            }),
            device_static: None,
        };
        let challenge = crate::mesh::read_auth::issue_read_challenge(
            &daemon,
            &relayed_ctx,
            v1::IssueReadChallengeRequest {
                device_id: "bob-phone".into(),
                destination_env_id: "env-a".into(),
            },
        )
        .await
        .expect("issue relayed challenge")
        .challenge
        .expect("challenge body");
        let nonce = challenge.nonce;
        let mut relayed_req = subscribe("env-a", 1);
        relayed_req.collection = "transcript".into();
        relayed_req.after_cursor = Some(0);
        let sha256 = subscribe_sha256(&relayed_req);
        let scope = subscribe_request_scope_digest(&relayed_req);
        let binding = canon::h_cd(DestinationBinding::DestChallenge(&nonce));
        let (issued_at_ms, expires_at_ms) = (T0 as u64, T0 as u64 + 60_000);
        let message = canon::device_read_proof(&canon::DeviceReadProofFields {
            device_id: "bob-phone",
            principal_id: "principal-bob",
            destination_env_id: "env-a",
            method: SYNC_EVENTS_METHOD,
            request_sha256: &sha256,
            subscription_id: Some("i"),
            interest_scope_digest: &scope,
            channel_binding_hash: &binding,
            read_nonce: &nonce,
            issued_at_ms,
            expires_at_ms,
        });
        relayed_req.read_proof = Some(v1::DeviceReadProof {
            device_id: "bob-phone".into(),
            principal_id: "principal-bob".into(),
            destination_env_id: "env-a".into(),
            subscription_id: Some("i".into()),
            interest_scope_digest: scope.to_vec(),
            channel_binding_hash: binding.to_vec(),
            read_nonce: nonce,
            issued_at: canon::timestamp_from_ms(issued_at_ms).ok(),
            expires_at: canon::timestamp_from_ms(expires_at_ms).ok(),
            device_ed25519_sig: canon::sign(&bob_key, &message).to_vec(),
            method: SYNC_EVENTS_METHOD.into(),
            request_sha256: sha256.to_vec(),
        });
        let (_relayed_tx, mut relayed_frames) = open_stream(
            &daemon,
            Actor::device("owner", "relay-gateway"),
            relayed_ctx,
            relayed_req,
        );
        let relayed_threads: Vec<String> = collect_until_caught_up(&mut relayed_frames)
            .await
            .into_iter()
            .map(|item| item.thread_id)
            .collect();
        assert_eq!(
            relayed_threads,
            vec!["import-imp-bob".to_owned(), "thread-1".to_owned()],
            "relayed SyncEvents must enforce visibility using the verified proof principal"
        );
    }
}
