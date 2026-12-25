//! Deterministic in-memory peer implementing every `AkortClient` method against the Atlas fixture.

pub mod atlas;
mod chat_ux;
mod commands;
mod faults;
mod lists;
mod mesh;
mod pipelining;
mod projects;
mod providers;
mod recovery;
mod routing;
mod schedule;
mod search;
mod source_rules;
mod wave4_governance;
mod wave4_plan;
mod world;

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use prost::Message;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

pub use faults::ScenarioInput;

use self::world::{Session, StoredReceipt, World};
use crate::client::{
    AkortClient, ArtifactStream, Inbound, PairingInput, RemoteRoute, Rpc,
    for_each_extended_unary_rpc, for_each_unary_rpc,
};
use crate::v1::client_frame::Frame as ClientFrameKind;
use crate::v1::event::Change;
use akort_client_core::{
    ClientError, PairingFailure, client, command, identity, pairing, staging, sync, v1,
};
#[cfg(test)]
use akort_client_core::{Command, DeviceSigner, test_support};

const SESSION_CAPACITY: usize = 4096;

pub(crate) fn receipt_key(device_id: &str, client_request_id: &str) -> String {
    format!("{device_id}\0{client_request_id}")
}

thread_local! {
    static CALLER_DEVICE_ID: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

struct CallerDeviceGuard(Option<String>);

impl Drop for CallerDeviceGuard {
    fn drop(&mut self) {
        CALLER_DEVICE_ID.with(|cell| {
            *cell.borrow_mut() = self.0.take();
        });
    }
}

fn with_caller_device<T>(device_id: &str, f: impl FnOnce() -> T) -> T {
    let prev = CALLER_DEVICE_ID.with(|cell| cell.borrow_mut().replace(device_id.to_owned()));
    let _guard = CallerDeviceGuard(prev);
    f()
}

fn current_caller_device_id() -> String {
    CALLER_DEVICE_ID.with(|cell| {
        cell.borrow()
            .clone()
            .unwrap_or_else(|| crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned())
    })
}

type Gate = (oneshot::Sender<()>, oneshot::Receiver<()>);

pub(crate) struct Shared {
    pub(crate) world: Arc<Mutex<World>>,
    pub(crate) mesh: mesh::MeshHost,
    pub(crate) project_list_gate: Mutex<Option<Gate>>,
}

/// Validated command context handed to a handler under the single simulated writer.
pub(crate) struct Ctx {
    pub request_id: String,
    pub target: v1::Target,
    pub expected_revision: u64,
    pub device_id: String,
}

/// A handler's committed result; rejections are returned as `Err(Issue)` before any mutation.
pub(crate) struct Committed {
    pub phase: v1::ReceiptPhase,
    pub revision: u64,
    pub result: Option<v1::Ref>,
}

impl Committed {
    pub fn completed(result: v1::Ref) -> Self {
        Self {
            phase: v1::ReceiptPhase::Completed,
            revision: result.revision,
            result: Some(result),
        }
    }

    pub fn completed_without_result(revision: u64) -> Self {
        Self {
            phase: v1::ReceiptPhase::Completed,
            revision,
            result: None,
        }
    }

    pub fn accepted(result: v1::Ref) -> Self {
        Self {
            phase: v1::ReceiptPhase::Accepted,
            revision: result.revision,
            result: Some(result),
        }
    }
}

/// Typed rejection; boxed because `Issue` is large.
pub(crate) type Rejection = Box<v1::Issue>;

pub(crate) type Outcome = Result<Committed, Rejection>;

pub(crate) fn issue(code: v1::IssueCode) -> Rejection {
    Box::new(v1::Issue {
        code: Some(code as i32),
        ..Default::default()
    })
}

pub(crate) fn revision_conflict(current: u64) -> Rejection {
    Box::new(v1::Issue {
        code: Some(v1::IssueCode::RevisionConflict as i32),
        current_revision: Some(current),
        ..Default::default()
    })
}

/// Requires `expected` to equal the entity's current revision.
pub(crate) fn check_revision(expected: u64, current: u64) -> Result<(), Rejection> {
    if expected == current {
        Ok(())
    } else {
        Err(revision_conflict(current))
    }
}

/// The in-memory `AkortClient`. Cloning shares one simulated host.
#[derive(Clone)]
pub struct ShadowBackend {
    shared: Arc<Shared>,
    caller_device_id: String,
}

/// Development-only fault and clock driver for a `ShadowBackend`; never part of production RPCs.
#[derive(Clone)]
pub struct ShadowControls {
    shared: Arc<Shared>,
}

impl ShadowBackend {
    /// A fresh host seeded with the deterministic Atlas fixture, plus its controls.
    pub fn atlas() -> (Self, ShadowControls) {
        let mut world = World::default();
        atlas::seed(&mut world);
        let shared = Arc::new(Shared {
            world: Arc::new(Mutex::new(world)),
            mesh: mesh::MeshHost::new(),
            project_list_gate: Mutex::new(None),
        });
        (
            Self {
                shared: shared.clone(),
                caller_device_id: crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
            },
            ShadowControls { shared },
        )
    }

    /// Rebinds this client handle to a specific authenticated caller device on the same simulated host.
    pub fn with_device_id(mut self, device_id: impl Into<String>) -> Self {
        self.caller_device_id = device_id.into();
        self
    }

    pub fn caller_device_id(&self) -> &str {
        &self.caller_device_id
    }
}

impl ShadowControls {
    pub fn seed_onboarding_imports(&self) {
        atlas::seed_onboarding_imports(&mut self.shared.world.lock());
    }

    /// Stores `(name, path)` folders on a project; the demo's paths do not exist here, so `UpdateProject` refuses them.
    pub fn seed_project_folders(&self, project_id: &str, folders: &[(&str, &str)]) -> bool {
        projects::seed_tracked_folders(&mut self.shared.world.lock(), project_id, folders)
    }

    /// Gives every account of `harness_key` without a sign-in source its own folder below the demo's accounts root.
    pub fn seed_account_homes(&self, harness_key: &str) {
        wave4_governance::seed_account_homes(&mut self.shared.world.lock(), harness_key);
    }

    pub fn inject(&self, input: ScenarioInput) -> Rpc<()> {
        let shared = self.shared.clone();
        Box::pin(async move { shared.inject(input) })
    }

    /// Acknowledgments received from clients, in arrival order.
    pub fn acks(&self) -> Vec<v1::AckFrame> {
        self.shared.world.lock().acks.clone()
    }

    pub fn head(&self) -> v1::Cursor {
        let world = self.shared.world.lock();
        world.cursor(world.head)
    }

    pub fn now(&self) -> DateTime<Utc> {
        self.shared.world.lock().now
    }

    /// Number of wave wakes delivered since construction.
    pub fn wake_count(&self) -> u64 {
        self.shared.world.lock().wake_count
    }

    /// Committed dispatches per RPC method, excluding idempotent replays.
    pub fn dispatch_count(&self, method: &str) -> u64 {
        self.shared
            .world
            .lock()
            .dispatch_count
            .get(method)
            .copied()
            .unwrap_or(0)
    }

    /// Tool call ID → environment that executed it.
    pub fn tool_executions(&self) -> BTreeMap<String, String> {
        self.shared.world.lock().tool_executions.clone()
    }

    /// Number of live SyncEvents sessions.
    pub fn session_count(&self) -> usize {
        self.shared.world.lock().sessions.len()
    }

    /// The mission's recorded pause checkpoint, if the tree is currently paused.
    pub fn mission_checkpoint(&self, mission_id: &str) -> Option<v1::Ref> {
        self.shared.world.lock().mission_checkpoint(mission_id)
    }

    /// Removes a project without emitting a delta to simulate server-side deletion across a replay gap.
    pub fn remove_project_silently(&self, project_id: &str) -> bool {
        self.shared
            .world
            .lock()
            .projects
            .remove(project_id)
            .is_some()
    }

    /// Deletes a project and emits a live `Change::Deleted` delta, simulating a server-side deletion.
    pub fn delete_project(&self, project_id: &str) -> bool {
        let mut w = self.shared.world.lock();
        let Some(removed) = w.projects.remove(project_id) else {
            return false;
        };
        let rev = world::ref_rev(&removed.r#ref) + 1;
        let r = w.r("projects", project_id, rev);
        w.emit(Change::Deleted(r));
        true
    }

    /// Emits a `Change::Project` delta without mutating the snapshot table, for testing `keep_newer` and buffered deltas.
    pub fn emit_project_delta(&self, project: v1::Project) {
        self.shared.world.lock().emit(Change::Project(project));
    }

    /// Sends a `GapFrame` to every live session holding `interest_id` and advances `log_floor` past `head`.
    pub fn emit_gap(&self, interest_id: &str, reason: &str) {
        let mut w = self.shared.world.lock();
        let from = w.head;
        w.head += 1;
        w.log_floor = w.head;
        let to = w.head;
        for session in &w.sessions {
            if let Some(interest) = session.interests.get(interest_id) {
                let _ = session.tx.try_send(Ok(world::frame_gap(
                    interest_id,
                    interest.generation,
                    from,
                    to,
                    reason,
                )));
            }
        }
    }

    /// Pauses the next `list_project_records` call until the returned sender fires, notifying on entry.
    pub fn pause_next_project_list(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        *self.shared.project_list_gate.lock() = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    /// Records destination acceptance of a prepared transfer so `HandoffMission` can retire the source.
    pub fn confirm_transfer(&self, handoff_id: &str) -> Result<v1::Handoff, ClientError> {
        let mut w = self.shared.world.lock();
        let handoff = w
            .handoffs
            .get(handoff_id)
            .cloned()
            .ok_or_else(|| ClientError::NotFound(format!("handoff {handoff_id}")))?;
        if handoff.state != Some(v1::HandoffState::Preparing as i32) {
            return Err(ClientError::InvalidArgument(
                "handoff is not preparing".into(),
            ));
        }
        let reachable = w
            .environments
            .get(&handoff.destination_environment_id)
            .is_some_and(|e| {
                e.stale_since.is_none()
                    && !w
                        .host_unreachable
                        .contains(&handoff.destination_environment_id)
            });
        if !reachable {
            return Err(ClientError::Transport(
                "destination environment unreachable".into(),
            ));
        }
        let preparation_revision = world::ref_rev(&handoff.r#ref);
        let checkpoint = handoff
            .checkpoint_ref
            .clone()
            .filter(|cp| !cp.id.is_empty())
            .ok_or_else(|| ClientError::InvalidArgument("missing checkpoint".into()))?;
        if preparation_revision == 0 || handoff.handoff_fence == 0 {
            return Err(ClientError::InvalidArgument("invalid transfer".into()));
        }
        let ack = world::TransferAck {
            destination_environment_id: handoff.destination_environment_id.clone(),
            preparation_revision,
            checkpoint_id: checkpoint.id.clone(),
            handoff_fence: handoff.handoff_fence,
        };
        let receipt_id = format!("{}:transfer:{handoff_id}", handoff.source_environment_id);
        let receipt_rev = w
            .host_receipts
            .get(&receipt_id)
            .map(|r| world::ref_rev(&r.r#ref) + 1)
            .unwrap_or(1);
        w.host_receipts.insert(
            receipt_id.clone(),
            v1::HostReceipt {
                r#ref: Some(world::rref(
                    "host_receipts",
                    &receipt_id,
                    receipt_rev,
                    &handoff.destination_environment_id,
                )),
                origin_environment_id: handoff.source_environment_id.clone(),
                message_id: format!("transfer:{handoff_id}"),
                payload_sha256: Vec::new(),
                receipt: Some(v1::Receipt {
                    client_request_id: format!("transfer:{handoff_id}"),
                    target: Some(v1::Target {
                        environment_id: handoff.source_environment_id.clone(),
                        mission_id: Some(handoff.mission_id.clone()),
                        entity_id: Some(handoff_id.to_owned()),
                        owner_epoch: handoff.handoff_fence,
                        ..Default::default()
                    }),
                    phase: Some(v1::ReceiptPhase::Completed as i32),
                    revision: preparation_revision,
                    result: Some(checkpoint),
                    ..Default::default()
                }),
            },
        );
        w.transfer_acknowledgments
            .insert(handoff_id.to_owned(), ack);
        Ok(handoff)
    }
}

impl Shared {
    /// Runs one command under the writer: validate identity, dedupe by request ID, apply, record receipt, publish.
    pub(crate) fn command<R: Message>(
        &self,
        method: &'static str,
        request: &R,
        meta: Option<&v1::CommandMeta>,
        apply: impl FnOnce(&mut World, &Ctx) -> Outcome,
    ) -> Result<v1::Receipt, ClientError> {
        let meta = meta.ok_or_else(|| ClientError::InvalidArgument("meta is required".into()))?;
        akort_proto::parse_request_id("meta.client_request_id", &meta.client_request_id)?;
        let caller_device_id = current_caller_device_id();
        if meta.device_id != caller_device_id {
            return Err(ClientError::Unauthorized(format!(
                "meta.device_id `{}` does not match authenticated device `{caller_device_id}`",
                meta.device_id
            )));
        }
        let target = meta
            .target
            .clone()
            .ok_or_else(|| ClientError::InvalidArgument("meta.target is required".into()))?;
        let ctx = Ctx {
            request_id: meta.client_request_id.clone(),
            target,
            expected_revision: meta.expected_revision,
            device_id: caller_device_id,
        };
        self.run(method, request, ctx, apply)
    }

    /// Like `command` for explicit envelopes whose `idempotency_key` doubles as `client_request_id`.
    pub(crate) fn keyed<R: Message>(
        &self,
        method: &'static str,
        request: &R,
        key: &str,
        apply: impl FnOnce(&mut World, &Ctx) -> Outcome,
    ) -> Result<v1::Receipt, ClientError> {
        akort_proto::parse_request_id("idempotency_key", key)?;
        let env = self.world.lock().env_id.clone();
        let ctx = Ctx {
            request_id: key.to_owned(),
            target: v1::Target {
                environment_id: env,
                ..Default::default()
            },
            expected_revision: 0,
            device_id: current_caller_device_id(),
        };
        self.run(method, request, ctx, apply)
    }

    fn run<R: Message>(
        &self,
        method: &'static str,
        request: &R,
        ctx: Ctx,
        apply: impl FnOnce(&mut World, &Ctx) -> Outcome,
    ) -> Result<v1::Receipt, ClientError> {
        let digest = staging::digest(&request.encode_to_vec());
        let key = receipt_key(&ctx.device_id, &ctx.request_id);
        let mut world = self.world.lock();
        if let Some(stored) = world.receipts.get(&key) {
            let stored_owner_epoch = stored
                .receipt
                .target
                .as_ref()
                .map_or(0, |target| target.owner_epoch);
            if stored.method == method
                && stored.digest == digest
                && stored_owner_epoch == ctx.target.owner_epoch
            {
                return Ok(stored.receipt.clone());
            }
            let winner = world.r("receipt", &ctx.request_id, stored.receipt.revision);
            return Ok(v1::Receipt {
                client_request_id: ctx.request_id.clone(),
                target: Some(ctx.target.clone()),
                phase: Some(v1::ReceiptPhase::Rejected as i32),
                revision: 0,
                committed_at: Some(world.cursor(world.head)),
                result: None,
                issue: Some(v1::Issue {
                    code: Some(v1::IssueCode::IdempotencyConflict as i32),
                    winner: Some(winner),
                    ..Default::default()
                }),
            });
        }
        let env_ok =
            ctx.target.environment_id.is_empty() || ctx.target.environment_id == world.env_id;
        world.request_id = Some(ctx.request_id.clone());
        let outcome = if env_ok {
            apply(&mut world, &ctx)
        } else {
            Err(issue(v1::IssueCode::NotFound))
        };
        let receipt = match outcome {
            Ok(committed) => {
                *world.dispatch_count.entry(method).or_default() += 1;
                v1::Receipt {
                    client_request_id: ctx.request_id.clone(),
                    target: Some(ctx.target.clone()),
                    phase: Some(committed.phase as i32),
                    revision: committed.revision,
                    committed_at: None,
                    result: committed.result,
                    issue: None,
                }
            }
            Err(issue) => v1::Receipt {
                client_request_id: ctx.request_id.clone(),
                target: Some(ctx.target.clone()),
                phase: Some(v1::ReceiptPhase::Rejected as i32),
                revision: issue.current_revision.unwrap_or(0),
                committed_at: None,
                result: None,
                issue: Some(*issue),
            },
        };
        let mut receipt = receipt;
        let cursor = world.head + 1;
        receipt.committed_at = Some(world.cursor(cursor));
        world.emit(Change::Receipt(receipt.clone()));
        world.request_id = None;
        world.receipts.insert(
            key,
            StoredReceipt {
                method,
                digest,
                device_id: ctx.device_id.clone(),
                receipt: receipt.clone(),
            },
        );
        world.complete_acked_receipts();
        if std::mem::take(&mut world.lose_next_reply) {
            return Err(ClientError::Transport("reply lost after commit".into()));
        }
        Ok(receipt)
    }

    pub(crate) fn get_receipt(
        &self,
        query: v1::ReceiptQuery,
    ) -> Result<v1::ReceiptLookup, ClientError> {
        let caller_device_id = current_caller_device_id();
        if query.device_id.is_empty() || query.device_id != caller_device_id {
            return Err(ClientError::Unauthorized(
                "cross-device receipt access denied".into(),
            ));
        }
        let world = self.world.lock();
        if !query.environment_id.is_empty() && query.environment_id != world.env_id {
            return Err(ClientError::NotFound(format!(
                "environment {}",
                query.environment_id
            )));
        }
        let key = receipt_key(&caller_device_id, &query.client_request_id);
        let found = world
            .receipts
            .get(&key)
            .filter(|stored| stored.device_id == caller_device_id);
        Ok(v1::ReceiptLookup {
            lookup: Some(match found {
                Some(stored) => v1::receipt_lookup::Lookup::Receipt(stored.receipt.clone()),
                None => v1::receipt_lookup::Lookup::Absent(v1::ReceiptAbsent {
                    client_request_id: query.client_request_id,
                }),
            }),
        })
    }

    fn caller_is_owner(&self) -> bool {
        let caller = current_caller_device_id();
        !self.mesh.is_paired(&caller)
            && matches!(
                caller.as_str(),
                crate::identity::DEFAULT_DESKTOP_DEVICE_ID | "device-desktop"
            )
    }

    /// `method` is the name of the daemon's request.
    pub(crate) fn require_owner(&self, method: &'static str) -> Result<(), ClientError> {
        if self.caller_is_owner() {
            return Ok(());
        }
        Err(ClientError::Unauthorized(format!(
            "paired device is not authorized for owner-only command {method}"
        )))
    }

    pub(crate) fn require_owner_read(&self) -> Result<(), ClientError> {
        if self.caller_is_owner() {
            return Ok(());
        }
        Err(ClientError::Unauthorized(
            "owner-only read denied for paired device".into(),
        ))
    }

    async fn wait_project_list_gate(&self) {
        let gate = self.project_list_gate.lock().take();
        if let Some((entered_tx, release_rx)) = gate {
            let _ = entered_tx.send(());
            let _ = release_rx.await;
        }
    }

    pub(crate) fn render_design_preview(
        &self,
        _request: v1::RenderDesignPreviewRequest,
    ) -> Result<v1::RenderDesignPreviewResponse, ClientError> {
        Ok(v1::RenderDesignPreviewResponse {
            unavailable_reason: "akort-design preview is unavailable in shadow mode".into(),
            ..Default::default()
        })
    }

    fn open_session(self: &Arc<Self>, outbound: ReceiverStream<v1::ClientFrame>) -> Inbound {
        let (tx, rx) = mpsc::channel(SESSION_CAPACITY);
        let session_id = {
            let mut world = self.world.lock();
            world.next_session += 1;
            let id = world.next_session;
            world.sessions.push(Session {
                id,
                tx,
                interests: BTreeMap::new(),
                closed: false,
            });
            id
        };
        let shared = self.clone();
        tokio::spawn(async move {
            let mut outbound = outbound;
            while let Some(frame) = outbound.next().await {
                let mut world = shared.world.lock();
                match frame.frame {
                    Some(ClientFrameKind::Subscribe(subscribe)) => {
                        world.subscribe(session_id, subscribe);
                    }
                    Some(ClientFrameKind::Ack(ack)) => world.acks.push(ack),
                    Some(ClientFrameKind::Close(close)) => world.close_interest(session_id, &close),
                    None => {}
                }
            }
            shared
                .world
                .lock()
                .sessions
                .retain(|session| session.id != session_id);
        });
        Box::pin(ReceiverStream::new(rx))
    }
}

macro_rules! impl_shadow_extended_methods {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                let shared = self.shared.clone();
                let caller_device_id = self.caller_device_id.clone();
                Box::pin(async move {
                    let response = with_caller_device(&caller_device_id, || shared.$method(request));
                    if stringify!($method) == "list_project_records" {
                        shared.wait_project_list_gate().await;
                    }
                    response
                })
            }
        )*)*
    };
}

macro_rules! impl_shadow_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for ShadowBackend {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    let shared = self.shared.clone();
                    let caller_device_id = self.caller_device_id.clone();
                    Box::pin(async move {
                        with_caller_device(&caller_device_id, || shared.$method(request))
                    })
                }
            )*)*

            for_each_extended_unary_rpc!(impl_shadow_extended_methods);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                let shared = self.shared.clone();
                Box::pin(async move { Ok(shared.open_session(outbound)) })
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                let shared = self.shared.clone();
                let caller_device_id = self.caller_device_id.clone();
                Box::pin(async move {
                    with_caller_device(&caller_device_id, || shared.fetch_artifact(request))
                })
            }

            fn create_pairing_offer(
                &self,
                request: v1::CreatePairingOfferRequest,
            ) -> Rpc<v1::CreatePairingOfferResponse> {
                let shared = self.shared.clone();
                Box::pin(async move { shared.create_pairing_offer(request) })
            }

            fn pair_with_offer(&self, offer: PairingInput) -> Rpc<v1::PairingResult> {
                let pending = self.pair_start(offer);
                Box::pin(async move { {
                    let mut pending = pending?;
                    pending.finish().await
                } })
            }

            fn get_host_pins(&self, request: v1::GetHostPinsRequest) -> Rpc<v1::GetHostPinsResponse> {
                let shared = self.shared.clone();
                Box::pin(async move { shared.get_host_pins(request) })
            }

            fn forward_signed_command(&self, envelope: v1::ForwardedCommandEnvelope) -> Rpc<v1::Receipt> {
                let shared = self.shared.clone();
                Box::pin(async move { shared.forward_signed_command(envelope) })
            }

            fn issue_read_challenge(
                &self,
                request: v1::IssueReadChallengeRequest,
            ) -> Rpc<v1::IssueReadChallengeResponse> {
                let shared = self.shared.clone();
                Box::pin(async move { shared.issue_read_challenge(request) })
            }

            fn set_remote_route(&self, route: RemoteRoute) -> Rpc<()> {
                let shared = self.shared.clone();
                Box::pin(async move { shared.set_remote_route(route) })
            }
        }
    };
}
for_each_unary_rpc!(impl_shadow_client);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atlas::{
        ACCOUNT_NORTH, AGENT_LOCATION_STREAM, ENV_LOCAL, HARNESS_CODEX, MISSION_LIVE, MODEL_GPT5,
        POOL_CODEX_ATLAS,
    };

    fn pause_request(
        request_id: &str,
        device_id: &str,
        owner_epoch: u64,
        expected_revision: u64,
    ) -> v1::PauseTreeRequest {
        v1::PauseTreeRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: request_id.to_owned(),
                target: Some(v1::Target {
                    environment_id: ENV_LOCAL.to_owned(),
                    mission_id: Some(MISSION_LIVE.to_owned()),
                    owner_epoch,
                    ..Default::default()
                }),
                expected_revision,
                device_id: device_id.to_owned(),
            }),
        }
    }

    #[tokio::test]
    async fn receipts_are_keyed_by_device_and_reject_cross_device_or_wildcard_lookup() {
        let (backend, _) = ShadowBackend::atlas();
        assert_eq!(
            backend.caller_device_id(),
            crate::identity::DEFAULT_DESKTOP_DEVICE_ID
        );
        let backend_a = backend.clone().with_device_id("device-a");
        let backend_b = backend.clone().with_device_id("device-b");
        let backend_c = backend.with_device_id("device-c");
        let req_id = uuid::Uuid::now_v7().to_string();

        // Spoofing another device's meta.device_id on command submission is rejected.
        let spoofed = backend_a
            .pause_tree(pause_request(&req_id, "device-b", 1, 1))
            .await;
        assert!(matches!(spoofed, Err(ClientError::Unauthorized(_))));

        let dev_a = backend_a
            .pause_tree(pause_request(&req_id, "device-a", 1, 1))
            .await
            .unwrap();
        let dev_b = backend_b
            .pause_tree(pause_request(&req_id, "device-b", 1, 2))
            .await
            .unwrap();
        assert_eq!(dev_a.client_request_id, req_id);
        assert_eq!(dev_b.client_request_id, req_id);

        let same = backend_a
            .get_receipt(v1::ReceiptQuery {
                environment_id: ENV_LOCAL.to_owned(),
                device_id: "device-a".to_owned(),
                client_request_id: req_id.clone(),
            })
            .await
            .unwrap();
        assert_eq!(
            same.lookup,
            Some(v1::receipt_lookup::Lookup::Receipt(dev_a))
        );

        // Querying another device's receipts is rejected with Unauthorized.
        let cross_query = backend_c
            .get_receipt(v1::ReceiptQuery {
                environment_id: ENV_LOCAL.to_owned(),
                device_id: "device-a".to_owned(),
                client_request_id: req_id.clone(),
            })
            .await;
        assert!(matches!(cross_query, Err(ClientError::Unauthorized(_))));

        // Querying own device for a request ID owned only by other devices returns Absent.
        let own_absent = backend_c
            .get_receipt(v1::ReceiptQuery {
                environment_id: ENV_LOCAL.to_owned(),
                device_id: "device-c".to_owned(),
                client_request_id: req_id.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(
            own_absent.lookup,
            Some(v1::receipt_lookup::Lookup::Absent(_))
        ));

        // Wildcard empty device_id lookup is rejected.
        let wildcard = backend_a
            .get_receipt(v1::ReceiptQuery {
                environment_id: ENV_LOCAL.to_owned(),
                device_id: String::new(),
                client_request_id: req_id,
            })
            .await;
        assert!(matches!(wildcard, Err(ClientError::Unauthorized(_))));
    }

    #[tokio::test]
    async fn set_account_status_receipt_reconciles_under_caller_device_id() {
        let (backend, _) = ShadowBackend::atlas();
        let req_id = uuid::Uuid::now_v7().to_string();
        let receipt = backend
            .set_account_status(v1::SetAccountStatusRequest {
                harness_id: HARNESS_CODEX.to_owned(),
                account_id: ACCOUNT_NORTH.to_owned(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusDisconnected as i32),
                drain_policy: Some(v1::AccountDrainPolicy::AccountDrainKeepPins as i32),
                idempotency_key: req_id.clone(),
            })
            .await
            .unwrap();
        let lookup = backend
            .get_receipt(v1::ReceiptQuery {
                environment_id: ENV_LOCAL.to_owned(),
                device_id: crate::identity::DEFAULT_DESKTOP_DEVICE_ID.to_owned(),
                client_request_id: req_id.clone(),
            })
            .await
            .unwrap();
        assert_eq!(
            lookup.lookup,
            Some(v1::receipt_lookup::Lookup::Receipt(receipt))
        );

        let empty_lookup = backend
            .get_receipt(v1::ReceiptQuery {
                environment_id: ENV_LOCAL.to_owned(),
                device_id: String::new(),
                client_request_id: req_id,
            })
            .await;
        assert!(matches!(empty_lookup, Err(ClientError::Unauthorized(_))));
    }

    #[tokio::test]
    async fn deferred_route_settlement_updates_only_originating_device_receipt() {
        let (backend, controls) = ShadowBackend::atlas();
        let device_a = backend.clone().with_device_id("device-a");
        let device_b = backend.with_device_id("device-b");
        let shared_req_id = uuid::Uuid::now_v7().to_string();

        // Device B records a distinct command under the same client_request_id.
        let dev_b_receipt = device_b
            .pause_tree(pause_request(&shared_req_id, "device-b", 1, 1))
            .await
            .unwrap();
        assert_eq!(
            dev_b_receipt.phase,
            Some(v1::ReceiptPhase::Completed as i32)
        );

        // Ensure AGENT_LOCATION_STREAM is running so NextTurn queues a PendingRouteSwitch.
        {
            let mut world = controls.shared.world.lock();
            if let Some(rec) = world.agents.get_mut(AGENT_LOCATION_STREAM) {
                rec.agent.state = Some(v1::AgentState::Running as i32);
            }
        }
        let current_gen = controls
            .shared
            .world
            .lock()
            .pins
            .get(AGENT_LOCATION_STREAM)
            .map_or(0, |p| p.generation);

        // Device A submits a deferred NextTurn route switch with the same client_request_id.
        let dev_a_accepted = device_a
            .set_agent_route(v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: shared_req_id.clone(),
                    target: Some(v1::Target {
                        environment_id: ENV_LOCAL.to_owned(),
                        mission_id: Some(MISSION_LIVE.to_owned()),
                        entity_id: Some(AGENT_LOCATION_STREAM.to_owned()),
                        owner_epoch: 1,
                        ..Default::default()
                    }),
                    expected_revision: current_gen,
                    device_id: "device-a".to_owned(),
                }),
                agent_id: AGENT_LOCATION_STREAM.to_owned(),
                target_route: Some(v1::RouteTarget {
                    environment_id: ENV_LOCAL.to_owned(),
                    harness_key: HARNESS_CODEX.to_owned(),
                    model_key: MODEL_GPT5.to_owned(),
                    pool_key: POOL_CODEX_ATLAS.to_owned(),
                    effort_key: Some("high".to_owned()),
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                target_account_key: None,
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: current_gen,
            })
            .await
            .unwrap();
        assert_eq!(
            dev_a_accepted.phase,
            Some(v1::ReceiptPhase::Accepted as i32)
        );

        // Settle device A's deferred route switch by superseding it with a second NextTurn request.
        let supersede_req_id = uuid::Uuid::now_v7().to_string();
        let _ = device_a
            .set_agent_route(v1::SetAgentRouteRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: supersede_req_id,
                    target: Some(v1::Target {
                        environment_id: ENV_LOCAL.to_owned(),
                        mission_id: Some(MISSION_LIVE.to_owned()),
                        entity_id: Some(AGENT_LOCATION_STREAM.to_owned()),
                        owner_epoch: 1,
                        ..Default::default()
                    }),
                    expected_revision: current_gen,
                    device_id: "device-a".to_owned(),
                }),
                agent_id: AGENT_LOCATION_STREAM.to_owned(),
                target_route: Some(v1::RouteTarget {
                    environment_id: ENV_LOCAL.to_owned(),
                    harness_key: HARNESS_CODEX.to_owned(),
                    model_key: MODEL_GPT5.to_owned(),
                    pool_key: POOL_CODEX_ATLAS.to_owned(),
                    effort_key: Some("medium".to_owned()),
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                target_account_key: None,
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: current_gen,
            })
            .await
            .unwrap();

        // Device A's receipt is now settled as Rejected; Device B's receipt is untouched.
        let dev_a_after = device_a
            .get_receipt(v1::ReceiptQuery {
                environment_id: ENV_LOCAL.to_owned(),
                device_id: "device-a".to_owned(),
                client_request_id: shared_req_id.clone(),
            })
            .await
            .unwrap();
        let Some(v1::receipt_lookup::Lookup::Receipt(settled_a)) = dev_a_after.lookup else {
            panic!("expected device-a receipt");
        };
        assert_eq!(settled_a.phase, Some(v1::ReceiptPhase::Rejected as i32));

        let dev_b_after = device_b
            .get_receipt(v1::ReceiptQuery {
                environment_id: ENV_LOCAL.to_owned(),
                device_id: "device-b".to_owned(),
                client_request_id: shared_req_id,
            })
            .await
            .unwrap();
        assert_eq!(
            dev_b_after.lookup,
            Some(v1::receipt_lookup::Lookup::Receipt(dev_b_receipt))
        );
    }

    #[tokio::test]
    async fn retry_rejects_mismatched_digest_or_owner_epoch() {
        let (backend, _) = ShadowBackend::atlas();
        let backend = backend.with_device_id("device-a");
        let req_id = uuid::Uuid::now_v7().to_string();

        let first = backend
            .pause_tree(pause_request(&req_id, "device-a", 1, 1))
            .await
            .unwrap();
        let replay = backend
            .pause_tree(pause_request(&req_id, "device-a", 1, 1))
            .await
            .unwrap();
        assert_eq!(first, replay);

        let epoch_mismatch = backend
            .pause_tree(pause_request(&req_id, "device-a", 2, 1))
            .await
            .unwrap();
        assert_eq!(
            epoch_mismatch.phase,
            Some(v1::ReceiptPhase::Rejected as i32)
        );
        assert_eq!(
            epoch_mismatch.issue.and_then(|i| i.code),
            Some(v1::IssueCode::IdempotencyConflict as i32)
        );

        let digest_mismatch = backend
            .pause_tree(pause_request(&req_id, "device-a", 1, 99))
            .await
            .unwrap();
        assert_eq!(
            digest_mismatch.phase,
            Some(v1::ReceiptPhase::Rejected as i32)
        );
        assert_eq!(
            digest_mismatch.issue.and_then(|i| i.code),
            Some(v1::IssueCode::IdempotencyConflict as i32)
        );
    }

    #[tokio::test]
    async fn onboarding_imports_seed_on_demand_and_commit_end_to_end() {
        let (backend, controls) = ShadowBackend::atlas();
        let empty = backend
            .list_imports(v1::ListImportsRequest::default())
            .await
            .unwrap();
        assert!(empty.rows.is_empty(), "atlas() starts with no imports");

        controls.seed_onboarding_imports();
        controls.seed_onboarding_imports();
        let manifests = backend
            .list_imports(v1::ListImportsRequest::default())
            .await
            .unwrap()
            .rows;
        assert_eq!(manifests.len(), 3);

        let mut thread_counts = BTreeMap::<String, usize>::new();
        for manifest in &manifests {
            let mref = manifest.r#ref.clone().unwrap();
            let items = backend
                .list_import_items(v1::ListImportItemsRequest {
                    window: Some(v1::Window {
                        page: Some(v1::PageRequest {
                            page_size: 200,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    manifest_ref: Some(mref),
                })
                .await
                .unwrap()
                .rows;
            assert!(!items.is_empty());
            for item in &items {
                assert!(item.workspace_root.is_some());
                assert!(item.updated_at.is_some());
                if item.item_kind.as_deref() == Some("thread") {
                    *thread_counts
                        .entry(item.workspace_root.clone().unwrap())
                        .or_default() += 1;
                }
            }
        }
        assert_eq!(thread_counts.get("~/projects/akort"), Some(&42));
        assert_eq!(thread_counts.get("~/projects/akort-design"), Some(&28));
        assert_eq!(thread_counts.get("~/projects/sunrise"), Some(&19));
        assert_eq!(thread_counts.get("~/projects/vortex-web"), Some(&14));
        assert_eq!(thread_counts.get("~/projects/openwa"), Some(&6));
        assert_eq!(thread_counts.get("~/projects/kabinet-erp"), Some(&9));
        assert!(thread_counts.contains_key("~/projects/trendruum-go"));
        assert!(thread_counts.contains_key("~/projects/legacy-cli"));

        let codex_ref = manifests
            .iter()
            .find(|m| m.r#ref.as_ref().map(|r| r.id.as_str()) == Some(atlas::IMPORT_SHADOW_CODEX))
            .and_then(|m| m.r#ref.clone())
            .unwrap();
        let staged = backend
            .stage_import(v1::StageImportRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: uuid::Uuid::now_v7().to_string(),
                    device_id: "desktop-local".into(),
                    target: Some(v1::Target::default()),
                    expected_revision: codex_ref.revision,
                }),
                manifest_ref: Some(codex_ref),
                duplicate_policy: Some(v1::DuplicatePolicy::Skip as i32),
                selected_item_ids: vec![
                    format!("{}:000000", atlas::IMPORT_SHADOW_CODEX),
                    format!("{}:000001", atlas::IMPORT_SHADOW_CODEX),
                ],
            })
            .await
            .unwrap();
        assert_eq!(staged.phase, Some(v1::ReceiptPhase::Completed as i32));
        let staged_ref = staged.result.unwrap();
        let committed = backend
            .commit_import(v1::CommitImportRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: uuid::Uuid::now_v7().to_string(),
                    device_id: "desktop-local".into(),
                    target: Some(v1::Target::default()),
                    expected_revision: staged_ref.revision,
                }),
                manifest_ref: Some(staged_ref),
            })
            .await
            .unwrap();
        assert_eq!(committed.phase, Some(v1::ReceiptPhase::Completed as i32));
    }
}
