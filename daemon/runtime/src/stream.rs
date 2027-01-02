use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::task::{Context, Poll};

use akort_daemon_authz::authz::ActorKind;
use akort_mesh::canon::{self, SYNC_EVENTS_METHOD};
use akort_proto::v1;
use akort_proto::v1::client_frame::Frame as ClientFrame;
use akort_proto::v1::server_frame::Frame;
use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
use rusqlite::OptionalExtension;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_stream::{Stream, StreamExt};
use tonic::Status;

use crate::daemon::{Actor, AkortDaemon};
use crate::mesh::peer_router::peer_session;
use crate::mesh::read_auth::{
    GatewayRead, GatewayReadRequest, ReadAuthorized, ReadRequest, authorize_gateway_read,
    subscribe_request_scope_digest, verify_read_proof,
};
use crate::mesh::{BootClock, ConnCtx, Scope};
use crate::state::Entity;
use crate::storage::{EventPage, change_identity, read_events};

mod activity;
mod audience;
mod imports;

use crate::event_scope::NODE_PIPELINING_KIND;
pub(crate) use crate::event_scope::non_empty;
pub use crate::event_scope::{EventScope, receipt_scope};
use imports::hidden_imports;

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

fn collection_matches(collection: &str, kind: &str) -> bool {
    // Journal rows go only to an interest that names their collection, never to `*`.
    if kind == v1::ActivityEvent::KIND {
        return collection == kind;
    }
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
                | "design_gates"
                | NODE_PIPELINING_KIND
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
        _ => false,
    }
}

fn target_matches(scope: &EventScope, target: &v1::Target) -> bool {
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
    target.is_none_or(|t| target_matches(scope, t))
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

/// Whether the caller must prove each read: every device and every relaying peer. Owner and agent callers do not.
fn proof_required(ctx: &ConnCtx, actor: &Actor) -> bool {
    ctx.mesh_peer.is_some() || matches!(actor.kind, ActorKind::Device)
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
    if !proof_required(ctx, actor) {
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
        Served::Here if !proof_required(ctx, actor) => return Ok((None, actor.clone())),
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
            stream_epoch: daemon.stream_epoch().to_owned(),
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
    let wanted = |event: &v1::Event, scope: &EventScope| {
        matches(
            &request.collection,
            &request.filter,
            request.target.as_ref(),
            event,
            scope,
        ) && audience::event_visible_to(&subscriber, event, scope)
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
            Ok(EventPage::Events(events)) if !events.is_empty() => events,
            unavailable => {
                tracing::warn!(
                    after,
                    head,
                    ?unavailable,
                    "event replay unavailable; the client must reload"
                );
                let _ = out.frame(gap(last, head, "replay_unavailable")).await;
                return;
            }
        };
        let replayed = events.iter().map(|(cursor, event, _)| (*cursor, event));
        let hidden = hidden_imports(&daemon, &subscriber, replayed).await;
        for (cursor, event, scope) in events {
            if revoked() || !out.is_current() {
                return;
            }
            let matched = !hidden.contains(&cursor) && wanted(&event, &scope);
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
                let fresh = batch.events.iter().filter(|(cursor, _, _)| *cursor > last);
                let fresh = fresh.map(|(cursor, event, _)| (*cursor, event));
                let hidden = hidden_imports(&daemon, &subscriber, fresh).await;
                for (cursor, event, scope) in batch.events.iter() {
                    if *cursor <= last {
                        continue;
                    }
                    if !hidden.contains(cursor) && wanted(event, scope) {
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
mod tests;
