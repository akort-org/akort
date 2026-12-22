use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use akort_mesh::canon::{self, DestinationBinding};
use prost::Message;
use rand::RngCore;

use crate::ClientError;
use crate::mesh::{ChannelBinding, DeviceKeys, sign_read_proof};
use crate::v1;
use crate::v1::client_frame::Frame as ClientFrameKind;
use crate::v1::server_frame::Frame as ServerFrameKind;

/// Lifetime of a subscribe proof; the destination challenge outlives it by design.
pub const READ_PROOF_TTL_MS: u64 = 60_000;
const READ_NONCE_LEN: std::ops::RangeInclusive<usize> = 16..=64;

/// What a device signs with: its keys, identity, and the environment its connection terminates at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSigner {
    keys: Arc<DeviceKeys>,
    device_id: String,
    principal_id: String,
    home_env_id: String,
    label: String,
}

/// `SHA-256` over every `SubscribeRequest` field except its proofs (the `request_sha256` both proofs sign).
pub fn subscribe_request_digest(request: &v1::SubscribeRequest) -> [u8; 32] {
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

/// The proof's scope digest over the subscribe's collection, filter and target, exactly as the daemon recomputes it.
pub fn subscribe_scope_digest(request: &v1::SubscribeRequest) -> [u8; 32] {
    let target = request.target.as_ref();
    let opt = |field: fn(&v1::Target) -> &Option<String>| target.and_then(|t| field(t).as_deref());
    canon::subscribe_scope_digest(&canon::SubscribeScope {
        collection: &request.collection,
        filter: &request.filter,
        environment_id: target.map_or("", |t| t.environment_id.as_str()),
        project_id: opt(|t| &t.project_id),
        mission_id: opt(|t| &t.mission_id),
        node_id: opt(|t| &t.node_id),
        thread_id: opt(|t| &t.thread_id),
        turn_id: opt(|t| &t.turn_id),
        entity_id: opt(|t| &t.entity_id),
    })
}

impl DeviceSigner {
    pub fn new(
        keys: Arc<DeviceKeys>,
        device_id: impl Into<String>,
        principal_id: impl Into<String>,
        home_env_id: impl Into<String>,
    ) -> Self {
        Self {
            keys,
            device_id: device_id.into(),
            principal_id: principal_id.into(),
            home_env_id: home_env_id.into(),
            label: String::new(),
        }
    }

    /// The human label (hostname/platform) the origin lists this device under for revocation.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn keys(&self) -> &DeviceKeys {
        &self.keys
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn principal_id(&self) -> &str {
        &self.principal_id
    }

    /// The destination environment when the subscribe targets a peer reached through this connection.
    pub fn remote_destination<'a>(&self, request: &'a v1::SubscribeRequest) -> Option<&'a str> {
        let env = request.target.as_ref()?.environment_id.as_str();
        (!env.is_empty() && env != self.home_env_id).then_some(env)
    }

    /// Signs both S5 proofs for one (re)subscribe: `read_proof` for the destination `challenge` (`h_cd`)
    /// and `gateway_read_proof` for the connection's current `binding` (`h_cg`). Nothing is cached, so a
    /// reconnect's new binding can never meet a proof signed before it; `request` is untouched on error.
    pub fn prove_subscribe(
        &self,
        request: &mut v1::SubscribeRequest,
        challenge: &v1::ReadChallenge,
        binding: ChannelBinding,
        now_ms: u64,
    ) -> Result<(), ClientError> {
        let destination = self
            .remote_destination(request)
            .ok_or_else(|| {
                ClientError::InvalidArgument(
                    "subscribe targets the connected environment; it takes no read proof".into(),
                )
            })?
            .to_owned();
        self.check_challenge(challenge, &destination, now_ms)?;
        let destination_hash = canon::h_cd(DestinationBinding::DestChallenge(&challenge.nonce));
        let mut gateway_nonce = [0u8; 32];
        rand::rng().fill_bytes(&mut gateway_nonce);
        let read_proof = self.sign_subscribe(
            request,
            &destination,
            &challenge.nonce,
            &destination_hash,
            now_ms,
        )?;
        let gateway_read_proof = self.sign_subscribe(
            request,
            &destination,
            &gateway_nonce,
            &binding.gateway_hash(),
            now_ms,
        )?;
        request.read_proof = Some(read_proof);
        request.gateway_read_proof = Some(gateway_read_proof);
        Ok(())
    }

    /// The one `read_proof` a paired device sends its own host on every (re)subscribe, bound to the
    /// connection it subscribes on: `h_cg(TlsExporter)` on direct TLS (this host terminates it), or
    /// `h_cd(Noise h)` over a Mode 2 session. Its fresh nonce is consumed once by the host.
    pub fn prove_home_subscribe(
        &self,
        request: &mut v1::SubscribeRequest,
        binding: ChannelBinding,
        now_ms: u64,
    ) -> Result<(), ClientError> {
        if self.remote_destination(request).is_some() {
            return Err(ClientError::InvalidArgument(
                "a peer subscribe takes the dual gateway and destination proofs".into(),
            ));
        }
        let channel_binding_hash = match binding {
            ChannelBinding::TlsExporter(_) => binding.gateway_hash(),
            ChannelBinding::Noise(hash) => canon::h_cd(DestinationBinding::NoiseHandshake(&hash)),
        };
        let mut nonce = [0u8; 32];
        rand::rng().fill_bytes(&mut nonce);
        let home = self.home_env_id.clone();
        let read_proof =
            self.sign_subscribe(request, &home, &nonce, &channel_binding_hash, now_ms)?;
        request.read_proof = Some(read_proof);
        request.gateway_read_proof = None;
        Ok(())
    }

    fn sign_subscribe(
        &self,
        request: &v1::SubscribeRequest,
        destination: &str,
        nonce: &[u8],
        channel_binding_hash: &[u8; 32],
        now_ms: u64,
    ) -> Result<v1::DeviceReadProof, ClientError> {
        Ok(sign_read_proof(
            &self.keys,
            &canon::DeviceReadProofFields {
                device_id: &self.device_id,
                principal_id: &self.principal_id,
                destination_env_id: destination,
                method: canon::SYNC_EVENTS_METHOD,
                request_sha256: &subscribe_request_digest(request),
                subscription_id: Some(&request.interest_id),
                interest_scope_digest: &subscribe_scope_digest(request),
                channel_binding_hash,
                read_nonce: nonce,
                issued_at_ms: now_ms,
                expires_at_ms: now_ms + READ_PROOF_TTL_MS,
            },
            now_ms,
        )?)
    }

    fn check_challenge(
        &self,
        challenge: &v1::ReadChallenge,
        destination: &str,
        now_ms: u64,
    ) -> Result<(), ClientError> {
        let live = challenge
            .expires_at
            .as_ref()
            .and_then(|ts| canon::timestamp_ms(ts).ok())
            .is_some_and(|expires| expires > now_ms);
        if challenge.device_id != self.device_id
            || challenge.destination_env_id != destination
            || !READ_NONCE_LEN.contains(&challenge.nonce.len())
            || !live
        {
            return Err(ClientError::Unauthorized(
                "read challenge is not for this device and destination, or has expired".into(),
            ));
        }
        Ok(())
    }
}

/// Default per-interest byte budget for deltas buffered while a snapshot loads.
pub const DEFAULT_BUFFER_BUDGET: usize = 4 * 1024 * 1024;

/// Maximum attachments one `TranscriptItem` may carry.
pub const MAX_ATTACHMENTS_PER_ITEM: usize = akort_proto::MAX_ATTACHMENTS_PER_ITEM;
/// Encoded protobuf cap for one `Attachment`; bytes travel through `ArtifactService.FetchArtifact`.
pub const MAX_ATTACHMENT_METADATA_BYTES: usize = akort_proto::MAX_ATTACHMENT_METADATA_BYTES;
/// Total encoded attachment metadata cap across one `TranscriptItem`.
pub const MAX_TRANSCRIPT_ATTACHMENTS_BYTES: usize =
    MAX_ATTACHMENTS_PER_ITEM * MAX_ATTACHMENT_METADATA_BYTES;
/// In-memory row budget for one decoded `Attachment`, including heap strings.
pub const MAX_ATTACHMENT_ROW_BYTES: usize = 1_536;

/// In-memory bytes one decoded `Attachment` occupies: struct size plus heap strings.
pub fn estimate_attachment_bytes(attachment: &v1::Attachment) -> usize {
    let artifact_bytes = attachment.artifact.as_ref().map_or(0, |artifact| {
        artifact.environment_id.len() + artifact.kind.len() + artifact.id.len()
    });
    std::mem::size_of::<v1::Attachment>()
        + attachment.id.len()
        + attachment.media_type.len()
        + attachment.sha256.len()
        + attachment.name.len()
        + artifact_bytes
}

/// Strictly validates the attachments of one `TranscriptItem` against Wave 4 wire and memory caps.
pub fn validate_transcript_attachments(attachments: &[v1::Attachment]) -> Result<(), ClientError> {
    check_attachment_count(attachments.len()).map_err(ClientError::InvalidArgument)?;
    akort_proto::validate_attachments(attachments)
        .map_err(|error| ClientError::InvalidArgument(error.to_string()))?;
    let mut ids = HashSet::with_capacity(attachments.len());
    let mut total_encoded_bytes = 0usize;
    for attachment in attachments {
        let encoded_bytes = attachment.encoded_len();
        check_raw_attachment_len(encoded_bytes).map_err(ClientError::InvalidArgument)?;
        let row_bytes = estimate_attachment_bytes(attachment);
        if row_bytes > MAX_ATTACHMENT_ROW_BYTES {
            return Err(ClientError::InvalidArgument(format!(
                "attachment row is {row_bytes} bytes; maximum is {MAX_ATTACHMENT_ROW_BYTES}"
            )));
        }
        if !attachment.id.is_empty() && !ids.insert(attachment.id.as_str()) {
            return Err(ClientError::InvalidArgument(
                "duplicate attachment id".into(),
            ));
        }
        total_encoded_bytes = total_encoded_bytes.saturating_add(encoded_bytes);
        check_attachments_total(total_encoded_bytes).map_err(ClientError::InvalidArgument)?;
    }
    Ok(())
}

/// Per-attachment encoded-size cap shared by the raw wire guard and post-decode validation.
pub(crate) fn check_raw_attachment_len(len: usize) -> Result<(), String> {
    if len > MAX_ATTACHMENT_METADATA_BYTES {
        return Err(format!(
            "attachment metadata is {len} bytes; maximum is {MAX_ATTACHMENT_METADATA_BYTES}"
        ));
    }
    Ok(())
}

/// Per-item attachment count cap shared by the raw wire guard and post-decode validation.
pub(crate) fn check_attachment_count(count: usize) -> Result<(), String> {
    if count > MAX_ATTACHMENTS_PER_ITEM {
        return Err(format!(
            "transcript item has {count} attachments; maximum is {MAX_ATTACHMENTS_PER_ITEM}"
        ));
    }
    Ok(())
}

/// Per-item total encoded attachment cap shared by the raw wire guard and post-decode validation.
pub(crate) fn check_attachments_total(total: usize) -> Result<(), String> {
    if total > MAX_TRANSCRIPT_ATTACHMENTS_BYTES {
        return Err(format!(
            "transcript attachments exceed {MAX_TRANSCRIPT_ATTACHMENTS_BYTES} encoded bytes"
        ));
    }
    Ok(())
}

/// Validates and returns a transcript item's attachments slice.
pub fn decode_transcript_attachments(
    item: &v1::TranscriptItem,
) -> Result<&[v1::Attachment], ClientError> {
    validate_transcript_attachments(&item.attachments)?;
    Ok(&item.attachments)
}

/// Rejects oversized wire bytes before protobuf decoding, then strictly validates the decoded attachment.
pub fn decode_attachment_proto(bytes: &[u8]) -> Result<v1::Attachment, ClientError> {
    check_raw_attachment_len(bytes.len()).map_err(ClientError::InvalidArgument)?;
    let attachment = v1::Attachment::decode(bytes).map_err(|error| {
        ClientError::InvalidArgument(format!("invalid attachment metadata: {error}"))
    })?;
    validate_transcript_attachments(std::slice::from_ref(&attachment))?;
    Ok(attachment)
}

/// The collection an interest observes; `wire()` is the `SubscribeRequest.collection` string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Collection {
    All,
    Projects,
    Missions,
    Agents,
    Waves,
    Queue,
    Transcript,
    Requests,
    Plan,
    Prs,
    Routing,
    Environments,
    Recovery,
    Receipts,
    PrChecks,
    PrThreads,
    PrChanges,
    PrHunks,
    Markers,
    ScheduledTasks,
}

impl Collection {
    pub const ALL: [Collection; 20] = [
        Self::All,
        Self::Projects,
        Self::Missions,
        Self::Agents,
        Self::Waves,
        Self::Queue,
        Self::Transcript,
        Self::Requests,
        Self::Plan,
        Self::Prs,
        Self::Routing,
        Self::Environments,
        Self::Recovery,
        Self::Receipts,
        Self::PrChecks,
        Self::PrThreads,
        Self::PrChanges,
        Self::PrHunks,
        Self::Markers,
        Self::ScheduledTasks,
    ];

    pub fn wire(self) -> &'static str {
        match self {
            Self::All => "*",
            Self::Projects => "projects",
            Self::Missions => "missions",
            Self::Agents => "agents",
            Self::Waves => "waves",
            Self::Queue => "queue",
            Self::Transcript => "transcript",
            Self::Requests => "requests",
            Self::Plan => "plan",
            Self::Prs => "prs",
            Self::Routing => "routing",
            Self::Environments => "environments",
            Self::Recovery => "recovery",
            Self::Receipts => "receipts",
            Self::PrChecks => "pr_checks",
            Self::PrThreads => "review_threads",
            Self::PrChanges => "pr_changes",
            Self::PrHunks => "pr_hunks",
            Self::Markers => "markers",
            Self::ScheduledTasks => "scheduled_tasks",
        }
    }

    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "" | "*" => Some(Self::All),
            other => Self::ALL.into_iter().find(|c| c.wire() == other),
        }
    }
}

/// What one window or surface wants to observe on the environment stream.
#[derive(Debug, Clone, PartialEq)]
pub struct InterestSpec {
    pub interest_id: String,
    pub collection: Collection,
    pub target: v1::Target,
    pub filter: String,
    pub page_size: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterestPhase {
    Subscribing,
    Loading,
    Live,
}

/// Observable status of one interest for selectors and destructive-command gating.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterestStatus {
    pub interest_id: String,
    pub generation: u64,
    pub phase: InterestPhase,
    pub applied_cursor: Option<u64>,
    pub caught_up: bool,
}

/// What the store must do in response to a frame or snapshot completion.
#[derive(Debug, Clone, PartialEq)]
pub enum SyncAction {
    /// Fetch the interest's pages at `Window.at = cut`, then call `InterestTable::snapshot_installed`.
    LoadSnapshot {
        interest_id: String,
        generation: u64,
        cut: u64,
    },
    /// Apply `events` in order and call `InterestTable::applied`; once `cursor` is durable, call `InterestTable::committed`.
    Apply {
        interest_id: String,
        generation: u64,
        cursor: u64,
        events: Vec<v1::Event>,
    },
    /// Send this frame on the environment stream.
    Send(Box<v1::ClientFrame>),
}

#[derive(Debug)]
enum Phase {
    Subscribing {
        after: Option<u64>,
    },
    Loading {
        cut: u64,
        buffer: BTreeMap<u64, v1::DeltaFrame>,
        bytes: usize,
        caught_up: Option<u64>,
    },
    Live {
        staged: u64,
    },
}

#[derive(Debug)]
struct Interest {
    spec: InterestSpec,
    generation: u64,
    phase: Phase,
    /// The epoch this generation's cursors count in; unknown until the host names one.
    epoch: Option<String>,
    applied: Option<u64>,
    acknowledged: Option<u64>,
    caught_up: bool,
}

/// Pure `(interest_id, generation)` state machine; never acks loading interests and drops retired generations.
#[derive(Debug)]
pub struct InterestTable {
    environment_id: String,
    epoch: Option<String>,
    budget: usize,
    interests: BTreeMap<String, Interest>,
    /// Highest generation any closed interest had; a reopened one starts above it, so late work never matches.
    closed_generation: u64,
    dropped_retired: u64,
}

impl InterestTable {
    pub fn new(environment_id: impl Into<String>) -> Self {
        Self {
            environment_id: environment_id.into(),
            epoch: None,
            budget: DEFAULT_BUFFER_BUDGET,
            interests: BTreeMap::new(),
            closed_generation: 0,
            dropped_retired: 0,
        }
    }

    pub fn with_buffer_budget(mut self, bytes: usize) -> Self {
        self.budget = bytes;
        self
    }

    pub fn epoch(&self) -> Option<&str> {
        self.epoch.as_deref()
    }

    /// Records the stream epoch seen in a page `at` cursor; a changed epoch invalidates resume positions.
    pub fn observe_epoch(&mut self, epoch: &str) {
        if epoch.is_empty() {
            return;
        }
        if self.epoch.as_deref() != Some(epoch) {
            if self.epoch.is_some() {
                for interest in self.interests.values_mut() {
                    interest.applied = None;
                }
            }
            self.epoch = Some(epoch.to_owned());
        }
    }

    /// Number of frames dropped because they belonged to a retired generation.
    pub fn dropped_retired(&self) -> u64 {
        self.dropped_retired
    }

    pub fn spec(&self, interest_id: &str) -> Option<&InterestSpec> {
        self.interests.get(interest_id).map(|i| &i.spec)
    }

    pub fn specs(&self) -> impl Iterator<Item = &InterestSpec> {
        self.interests.values().map(|i| &i.spec)
    }

    pub fn is_current(&self, interest_id: &str, generation: u64) -> bool {
        self.interests
            .get(interest_id)
            .is_some_and(|i| i.generation == generation)
    }

    pub fn generation(&self, interest_id: &str) -> Option<u64> {
        self.interests.get(interest_id).map(|i| i.generation)
    }

    pub fn statuses(&self) -> Vec<InterestStatus> {
        self.interests
            .values()
            .map(|i| InterestStatus {
                interest_id: i.spec.interest_id.clone(),
                generation: i.generation,
                phase: match i.phase {
                    Phase::Subscribing { .. } => InterestPhase::Subscribing,
                    Phase::Loading { .. } => InterestPhase::Loading,
                    Phase::Live { .. } => InterestPhase::Live,
                },
                applied_cursor: i.applied,
                caught_up: i.caught_up,
            })
            .collect()
    }

    /// Registers or replaces an interest at a fresh cut with a strictly higher generation.
    pub fn subscribe(&mut self, spec: InterestSpec) -> v1::ClientFrame {
        let generation = self
            .interests
            .get(&spec.interest_id)
            .map_or(self.closed_generation, |i| i.generation)
            + 1;
        let interest = Interest {
            spec,
            generation,
            phase: Phase::Subscribing { after: None },
            epoch: None,
            applied: None,
            acknowledged: None,
            caught_up: false,
        };
        let frame = self.subscribe_frame(&interest, None);
        self.interests
            .insert(interest.spec.interest_id.clone(), interest);
        frame
    }

    pub fn close(&mut self, interest_id: &str) -> Option<v1::ClientFrame> {
        let closed = self.interests.remove(interest_id)?;
        self.closed_generation = self.closed_generation.max(closed.generation);
        Some(v1::ClientFrame {
            frame: Some(ClientFrameKind::Close(v1::Close {
                interest_id: closed.spec.interest_id,
                generation: closed.generation,
            })),
        })
    }

    /// Retires every generation; committed interests resume from their own cursor, others restart at a fresh cut.
    pub fn reconnect(&mut self) -> Vec<v1::ClientFrame> {
        let ids: Vec<String> = self.interests.keys().cloned().collect();
        ids.into_iter()
            .filter_map(|id| self.resubscribe(&id))
            .collect()
    }

    fn resubscribe(&mut self, interest_id: &str) -> Option<v1::ClientFrame> {
        let mut interest = self.interests.remove(interest_id)?;
        interest.generation += 1;
        interest.caught_up = false;
        let after = match interest.phase {
            Phase::Live { .. } => interest.applied,
            Phase::Subscribing { .. } | Phase::Loading { .. } => None,
        };
        if after.is_none() {
            interest.applied = None;
        }
        interest.phase = Phase::Subscribing { after };
        interest.epoch = after.and(self.epoch.clone());
        interest.acknowledged = None;
        let frame = self.subscribe_frame(&interest, after);
        self.interests.insert(interest_id.to_owned(), interest);
        Some(frame)
    }

    /// Retires only this interest's generation and reopens it at a fresh cut.
    pub fn rebase(&mut self, interest_id: &str) -> Option<v1::ClientFrame> {
        let interest = self.interests.get_mut(interest_id)?;
        interest.phase = Phase::Subscribing { after: None };
        interest.applied = None;
        self.resubscribe(interest_id)
    }

    fn subscribe_frame(&self, interest: &Interest, after: Option<u64>) -> v1::ClientFrame {
        let mut target = interest.spec.target.clone();
        if target.environment_id.is_empty() {
            target.environment_id = self.environment_id.clone();
        }
        v1::ClientFrame {
            frame: Some(ClientFrameKind::Subscribe(v1::SubscribeRequest {
                interest_id: interest.spec.interest_id.clone(),
                generation: interest.generation,
                target: Some(target),
                collection: interest.spec.collection.wire().to_owned(),
                filter: interest.spec.filter.clone(),
                after_cursor: after,
                stream_epoch: after.and(self.epoch.clone()),
                read_proof: None,
                gateway_read_proof: None,
            })),
        }
    }

    fn current_mut(&mut self, interest_id: &str, generation: u64) -> Option<&mut Interest> {
        match self.interests.get_mut(interest_id) {
            Some(interest) if interest.generation == generation => Some(interest),
            _ => {
                self.dropped_retired += 1;
                None
            }
        }
    }

    pub fn on_frame(&mut self, frame: v1::ServerFrame) -> Vec<SyncAction> {
        match frame.frame {
            Some(ServerFrameKind::Ready(ready)) => self.on_ready(ready),
            Some(ServerFrameKind::Delta(delta)) => self.on_delta(delta),
            Some(ServerFrameKind::Gap(gap)) => self.on_gap(gap),
            Some(ServerFrameKind::CaughtUp(caught_up)) => self.on_caught_up(caught_up),
            Some(ServerFrameKind::Metrics(_)) | None => Vec::new(),
        }
    }

    fn on_ready(&mut self, ready: v1::SubscribeReady) -> Vec<SyncAction> {
        let Some(interest) = self.current_mut(&ready.interest_id, ready.generation) else {
            return Vec::new();
        };
        let Phase::Subscribing { after } = interest.phase else {
            return Vec::new();
        };
        if after == Some(ready.snapshot_cursor) {
            interest.phase = Phase::Live {
                staged: ready.snapshot_cursor,
            };
            return Vec::new();
        }
        interest.applied = None;
        interest.phase = Phase::Loading {
            cut: ready.snapshot_cursor,
            buffer: BTreeMap::new(),
            bytes: 0,
            caught_up: None,
        };
        vec![SyncAction::LoadSnapshot {
            interest_id: ready.interest_id,
            generation: ready.generation,
            cut: ready.snapshot_cursor,
        }]
    }

    fn on_delta(&mut self, delta: v1::DeltaFrame) -> Vec<SyncAction> {
        let budget = self.budget;
        let Some(interest) = self.current_mut(&delta.interest_id, delta.generation) else {
            return Vec::new();
        };
        match &mut interest.phase {
            Phase::Subscribing { .. } => Vec::new(),
            Phase::Loading {
                cut, buffer, bytes, ..
            } => {
                if delta.cursor <= *cut || buffer.contains_key(&delta.cursor) {
                    return Vec::new();
                }
                let next_bytes = bytes.saturating_add(delta.encoded_len());
                if next_bytes > budget {
                    let id = interest.spec.interest_id.clone();
                    return self
                        .rebase(&id)
                        .map(|frame| SyncAction::Send(Box::new(frame)))
                        .into_iter()
                        .collect();
                }
                *bytes = next_bytes;
                buffer.insert(delta.cursor, delta);
                Vec::new()
            }
            Phase::Live { staged } => {
                if delta.cursor <= *staged {
                    return Vec::new();
                }
                *staged = delta.cursor;
                vec![SyncAction::Apply {
                    interest_id: delta.interest_id,
                    generation: delta.generation,
                    cursor: delta.cursor,
                    events: delta.event.into_iter().collect(),
                }]
            }
        }
    }

    fn on_gap(&mut self, gap: v1::GapFrame) -> Vec<SyncAction> {
        if self.current_mut(&gap.interest_id, gap.generation).is_none() {
            return Vec::new();
        }
        self.rebase(&gap.interest_id)
            .map(|frame| SyncAction::Send(Box::new(frame)))
            .into_iter()
            .collect()
    }

    fn on_caught_up(&mut self, frame: v1::CaughtUpFrame) -> Vec<SyncAction> {
        let Some(interest) = self.current_mut(&frame.interest_id, frame.generation) else {
            return Vec::new();
        };
        match &mut interest.phase {
            Phase::Subscribing { .. } => Vec::new(),
            Phase::Loading { caught_up, .. } => {
                *caught_up = Some(caught_up.unwrap_or(0).max(frame.cursor));
                Vec::new()
            }
            Phase::Live { staged } => {
                interest.caught_up = true;
                if frame.cursor < *staged
                    || interest
                        .applied
                        .is_some_and(|applied| applied >= frame.cursor)
                {
                    return Vec::new();
                }
                *staged = frame.cursor;
                vec![SyncAction::Apply {
                    interest_id: frame.interest_id,
                    generation: frame.generation,
                    cursor: frame.cursor,
                    events: Vec::new(),
                }]
            }
        }
    }

    /// Completes a snapshot load: returns `None` for a retired generation, else drains the buffer in cursor order.
    pub fn snapshot_installed(&mut self, interest_id: &str, generation: u64) -> Option<SyncAction> {
        let epoch = self.epoch.clone();
        let interest = self.current_mut(interest_id, generation)?;
        let Phase::Loading {
            cut,
            buffer,
            caught_up,
            ..
        } = std::mem::replace(&mut interest.phase, Phase::Live { staged: 0 })
        else {
            return None;
        };
        let last_delta = buffer.keys().next_back().copied().unwrap_or(cut);
        let cursor = last_delta.max(cut).max(caught_up.unwrap_or(0));
        interest.caught_up = caught_up.is_some();
        interest.phase = Phase::Live { staged: cursor };
        interest.epoch = epoch;
        Some(SyncAction::Apply {
            interest_id: interest_id.to_owned(),
            generation,
            cursor,
            events: buffer.into_values().filter_map(|d| d.event).collect(),
        })
    }

    /// Records that every event up to `cursor` is in the view and returns the epoch it counts in; `None` unless that is new and current.
    pub fn applied(&mut self, interest_id: &str, generation: u64, cursor: u64) -> Option<String> {
        let current_epoch = self.epoch.clone();
        let interest = self.current_mut(interest_id, generation)?;
        if !matches!(interest.phase, Phase::Live { .. })
            || interest.applied.is_some_and(|applied| applied >= cursor)
        {
            return None;
        }
        interest.applied = Some(cursor);
        let epoch = interest.epoch.clone().or(current_epoch);
        Some(epoch.unwrap_or_default())
    }

    /// The acknowledgment for a durable `cursor`, once per cursor and only while its generation is current.
    pub fn committed(
        &mut self,
        interest_id: &str,
        generation: u64,
        cursor: u64,
    ) -> Option<v1::ClientFrame> {
        let interest = self.current_mut(interest_id, generation)?;
        let is_applied = interest.applied.is_some_and(|applied| applied >= cursor);
        let is_known = interest.acknowledged.is_some_and(|acked| acked >= cursor);
        if !matches!(interest.phase, Phase::Live { .. }) || !is_applied || is_known {
            return None;
        }
        interest.acknowledged = Some(cursor);
        Some(v1::ClientFrame {
            frame: Some(ClientFrameKind::Ack(v1::AckFrame {
                cursor,
                interest_id: interest_id.to_owned(),
                generation,
            })),
        })
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Re-derives a proof's canonical message from its own fields and verifies the device signature.
    pub(crate) fn verify_proof(proof: &v1::DeviceReadProof, keys: &DeviceKeys) -> bool {
        let digest = |bytes: &[u8]| <[u8; 32]>::try_from(bytes).unwrap();
        let (request, scope, binding) = (
            digest(&proof.request_sha256),
            digest(&proof.interest_scope_digest),
            digest(&proof.channel_binding_hash),
        );
        let message = canon::device_read_proof(&canon::DeviceReadProofFields {
            device_id: &proof.device_id,
            principal_id: &proof.principal_id,
            destination_env_id: &proof.destination_env_id,
            method: &proof.method,
            request_sha256: &request,
            subscription_id: proof.subscription_id.as_deref(),
            interest_scope_digest: &scope,
            channel_binding_hash: &binding,
            read_nonce: &proof.read_nonce,
            issued_at_ms: canon::timestamp_ms(proof.issued_at.as_ref().unwrap()).unwrap(),
            expires_at_ms: canon::timestamp_ms(proof.expires_at.as_ref().unwrap()).unwrap(),
        });
        canon::verify(&keys.ed25519_public(), &message, &proof.device_ed25519_sig).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::verify_proof;
    use super::*;

    const NOW: u64 = 5_000_000;

    #[test]
    fn collection_wire_round_trips_for_all_variants() {
        assert_eq!(Collection::ALL.len(), 20);
        for collection in Collection::ALL {
            assert_eq!(Collection::from_wire(collection.wire()), Some(collection));
        }
        assert_eq!(Collection::ScheduledTasks.wire(), "scheduled_tasks");
        assert_eq!(
            Collection::from_wire("scheduled_tasks"),
            Some(Collection::ScheduledTasks)
        );
        assert_eq!(Collection::Projects.wire(), "projects");
        assert_eq!(
            Collection::from_wire("projects"),
            Some(Collection::Projects)
        );
        assert_eq!(Collection::PrThreads.wire(), "review_threads");
        assert_eq!(Collection::from_wire("pr_hunks"), Some(Collection::PrHunks));
        assert_eq!(Collection::from_wire("nope"), None);
    }

    fn signer() -> (DeviceSigner, Arc<DeviceKeys>) {
        let keys = Arc::new(DeviceKeys::generate().unwrap());
        (
            DeviceSigner::new(keys.clone(), "phone", "owner", "env-gateway"),
            keys,
        )
    }

    fn request(env: &str) -> v1::SubscribeRequest {
        v1::SubscribeRequest {
            interest_id: "environment".into(),
            generation: 3,
            target: Some(v1::Target {
                environment_id: env.into(),
                ..Default::default()
            }),
            collection: "missions".into(),
            filter: String::new(),
            after_cursor: Some(9),
            stream_epoch: Some("epoch-1".into()),
            read_proof: None,
            gateway_read_proof: None,
        }
    }

    fn challenge(device: &str, env: &str, nonce: u8) -> v1::ReadChallenge {
        v1::ReadChallenge {
            nonce: vec![nonce; 32],
            device_id: device.into(),
            destination_env_id: env.into(),
            expires_at: canon::timestamp_from_ms(NOW + 120_000).ok(),
        }
    }

    #[test]
    fn remote_subscribe_gets_a_destination_proof_and_a_gateway_proof() {
        let (signer, keys) = signer();
        let mut req = request("env-peer");
        let binding = ChannelBinding::TlsExporter([7; 32]);
        signer
            .prove_subscribe(&mut req, &challenge("phone", "env-peer", 1), binding, NOW)
            .unwrap();
        let (dest, gateway) = (
            req.read_proof.as_ref().unwrap(),
            req.gateway_read_proof.as_ref().unwrap(),
        );
        assert!(verify_proof(dest, &keys) && verify_proof(gateway, &keys));
        assert_eq!(
            dest.channel_binding_hash,
            canon::h_cd(DestinationBinding::DestChallenge(&[1; 32]))
        );
        assert_eq!(dest.read_nonce, vec![1; 32]);
        assert_eq!(gateway.channel_binding_hash, binding.gateway_hash());
        assert_ne!(gateway.read_nonce, dest.read_nonce);
        for proof in [dest, gateway] {
            assert_eq!(proof.destination_env_id, "env-peer");
            assert_eq!(proof.method, canon::SYNC_EVENTS_METHOD);
            assert_eq!(proof.request_sha256, subscribe_request_digest(&req));
            assert_eq!(proof.subscription_id.as_deref(), Some("environment"));
            assert_eq!(proof.interest_scope_digest, subscribe_scope_digest(&req));
        }
    }

    #[test]
    fn scope_digest_changes_with_target_or_filter() {
        let base = request("env-peer");
        let digest = subscribe_scope_digest(&base);
        let mut other_env = base.clone();
        other_env.target.as_mut().unwrap().environment_id = "env-other".into();
        let mut narrowed = base.clone();
        narrowed.target.as_mut().unwrap().mission_id = Some("m-1".into());
        let mut filtered = base.clone();
        filtered.filter = "state:running".into();
        let mut collection = base.clone();
        collection.collection = "agents".into();
        for changed in [other_env, narrowed, filtered, collection] {
            assert_ne!(subscribe_scope_digest(&changed), digest);
        }
        let mut cursor_only = base.clone();
        cursor_only.after_cursor = Some(10);
        assert_eq!(subscribe_scope_digest(&cursor_only), digest);
    }

    #[test]
    fn a_new_binding_or_request_never_reuses_an_earlier_proof() {
        let (signer, _) = signer();
        let prove = |req: &mut v1::SubscribeRequest, exporter: u8, nonce: u8| {
            signer
                .prove_subscribe(
                    req,
                    &challenge("phone", "env-peer", nonce),
                    ChannelBinding::TlsExporter([exporter; 32]),
                    NOW,
                )
                .unwrap();
        };
        let (mut first, mut after_reconnect) = (request("env-peer"), request("env-peer"));
        prove(&mut first, 1, 1);
        after_reconnect.generation += 1;
        prove(&mut after_reconnect, 2, 2);
        let (old, new) = (
            first.gateway_read_proof.unwrap(),
            after_reconnect.gateway_read_proof.unwrap(),
        );
        assert_ne!(old.channel_binding_hash, new.channel_binding_hash);
        assert_ne!(old.request_sha256, new.request_sha256);
        assert_ne!(old.device_ed25519_sig, new.device_ed25519_sig);
        assert_ne!(old.read_nonce, new.read_nonce);
    }

    #[test]
    fn local_targets_take_no_proof_and_bad_challenges_leave_the_request_untouched() {
        let (signer, _) = signer();
        let binding = ChannelBinding::TlsExporter([7; 32]);
        for env in ["env-gateway", ""] {
            let mut local = request(env);
            assert!(signer.remote_destination(&local).is_none());
            assert!(
                signer
                    .prove_subscribe(&mut local, &challenge("phone", env, 1), binding, NOW)
                    .is_err()
            );
            assert!(local.read_proof.is_none() && local.gateway_read_proof.is_none());
        }
        let mut no_target = request("env-peer");
        no_target.target = None;
        assert!(signer.remote_destination(&no_target).is_none());

        let mut expired = challenge("phone", "env-peer", 1);
        expired.expires_at = canon::timestamp_from_ms(NOW).ok();
        let mut short = challenge("phone", "env-peer", 1);
        short.nonce.truncate(8);
        for bad in [
            challenge("other", "env-peer", 1),
            challenge("phone", "env-other", 1),
            expired,
            short,
        ] {
            let mut req = request("env-peer");
            assert!(matches!(
                signer.prove_subscribe(&mut req, &bad, binding, NOW),
                Err(ClientError::Unauthorized(_))
            ));
            assert!(req.read_proof.is_none() && req.gateway_read_proof.is_none());
        }
    }

    fn delta_frame(cursor: u64, event_id: &str) -> v1::DeltaFrame {
        v1::DeltaFrame {
            cursor,
            interest_id: "A".into(),
            generation: 1,
            event: Some(v1::Event {
                event_id: event_id.into(),
                client_request_id: None,
                change: None,
            }),
        }
    }

    fn valid_attachment(id: &str) -> v1::Attachment {
        v1::Attachment {
            id: id.into(),
            media_type: "image/png".into(),
            byte_size: 12,
            sha256: "a".repeat(64),
            name: "shot.png".into(),
            width: Some(10),
            height: Some(20),
            artifact: Some(v1::Ref {
                kind: "artifact".into(),
                id: format!("artifact-{id}"),
                revision: 1,
                environment_id: "env-a".into(),
            }),
        }
    }

    #[test]
    fn a_reopened_interest_never_reuses_the_generation_of_the_closed_one() {
        let spec = InterestSpec {
            interest_id: "A".into(),
            collection: Collection::All,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        };
        let mut t = InterestTable::new("env-a");
        t.subscribe(spec.clone());
        let retired = t.generation("A").unwrap();
        t.close("A");
        t.subscribe(spec);
        assert!(!t.is_current("A", retired));
        assert!(t.generation("A").unwrap() > retired);
    }

    #[test]
    fn on_delta_rebases_oversized_frame_before_inserting_it() {
        let mut t = InterestTable::new("env-a").with_buffer_budget(16);
        t.subscribe(InterestSpec {
            interest_id: "A".into(),
            collection: Collection::All,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        });
        t.on_frame(v1::ServerFrame {
            frame: Some(ServerFrameKind::Ready(v1::SubscribeReady {
                interest_id: "A".into(),
                generation: 1,
                snapshot_cursor: 1,
            })),
        });
        let oversized = delta_frame(2, &"x".repeat(200));
        assert!(oversized.encoded_len() > 16);
        let actions = t.on_delta(oversized);
        let [SyncAction::Send(frame)] = actions.as_slice() else {
            panic!("expected rebase subscribe, got {actions:?}");
        };
        let Some(ClientFrameKind::Subscribe(subscribe)) = &frame.frame else {
            panic!("expected subscribe");
        };
        assert_eq!(subscribe.generation, 2);
        let interest = t.interests.get("A").unwrap();
        assert!(matches!(interest.phase, Phase::Subscribing { after: None }));
        assert!(t.snapshot_installed("A", 1).is_none());

        let mut t = InterestTable::new("env-a").with_buffer_budget(1024);
        t.subscribe(InterestSpec {
            interest_id: "A".into(),
            collection: Collection::All,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        });
        t.on_frame(v1::ServerFrame {
            frame: Some(ServerFrameKind::Ready(v1::SubscribeReady {
                interest_id: "A".into(),
                generation: 1,
                snapshot_cursor: 1,
            })),
        });
        let small = delta_frame(2, "evt-2");
        assert!(t.on_delta(small).is_empty());
        let Phase::Loading { buffer, bytes, .. } = &t.interests.get("A").unwrap().phase else {
            panic!("expected loading");
        };
        assert_eq!(buffer.len(), 1);
        assert_eq!(*bytes, buffer.values().next().unwrap().encoded_len());
    }

    #[test]
    fn transcript_attachment_decoder_enforces_wave_4_caps() {
        assert_eq!(MAX_ATTACHMENTS_PER_ITEM, 16);
        assert_eq!(MAX_ATTACHMENT_METADATA_BYTES, 1_024);
        assert_eq!(MAX_TRANSCRIPT_ATTACHMENTS_BYTES, 16_384);
        assert_eq!(MAX_ATTACHMENT_ROW_BYTES, 1_536);

        let max_attachments: Vec<v1::Attachment> = (0..MAX_ATTACHMENTS_PER_ITEM)
            .map(|i| valid_attachment(&format!("att-{i}")))
            .collect();
        assert!(validate_transcript_attachments(&max_attachments).is_ok());
        let item = v1::TranscriptItem {
            attachments: max_attachments.clone(),
            ..Default::default()
        };
        assert_eq!(
            decode_transcript_attachments(&item).unwrap().len(),
            MAX_ATTACHMENTS_PER_ITEM
        );

        let mut too_many = max_attachments.clone();
        too_many.push(valid_attachment("att-16"));
        assert!(matches!(
            validate_transcript_attachments(&too_many),
            Err(ClientError::InvalidArgument(_))
        ));

        let mut max_spec = valid_attachment("att-max");
        let minimal_len = max_spec.encoded_len();
        max_spec.name = "n".repeat(MAX_ATTACHMENT_METADATA_BYTES - minimal_len);
        while max_spec.encoded_len() < MAX_ATTACHMENT_METADATA_BYTES {
            max_spec.name.push('n');
        }
        assert_eq!(max_spec.encoded_len(), MAX_ATTACHMENT_METADATA_BYTES);
        assert!(estimate_attachment_bytes(&max_spec) <= MAX_ATTACHMENT_ROW_BYTES);
        assert!(validate_transcript_attachments(std::slice::from_ref(&max_spec)).is_ok());

        let encoded = max_spec.encode_to_vec();
        assert_eq!(decode_attachment_proto(&encoded).unwrap(), max_spec);

        let oversized_wire = vec![0u8; MAX_ATTACHMENT_METADATA_BYTES + 1];
        assert!(matches!(
            decode_attachment_proto(&oversized_wire),
            Err(ClientError::InvalidArgument(message)) if message.contains("1025")
        ));

        let oversized_metadata = v1::Attachment {
            name: "n".repeat(MAX_ATTACHMENT_METADATA_BYTES),
            ..valid_attachment("att-big")
        };
        assert!(matches!(
            validate_transcript_attachments(std::slice::from_ref(&oversized_metadata)),
            Err(ClientError::InvalidArgument(_))
        ));

        let mut bad_sha = valid_attachment("att-sha");
        bad_sha.sha256 = "not-hex".into();
        assert!(matches!(
            validate_transcript_attachments(std::slice::from_ref(&bad_sha)),
            Err(ClientError::InvalidArgument(_))
        ));

        let duplicate = vec![valid_attachment("dup"), valid_attachment("dup")];
        assert!(matches!(
            validate_transcript_attachments(&duplicate),
            Err(ClientError::InvalidArgument(_))
        ));
    }
}
