use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use prost::Message;

use crate::ClientError;
use crate::v1;
use crate::v1::client_frame::Frame as ClientFrameKind;
use crate::v1::server_frame::Frame as ServerFrameKind;

mod coverage;
mod load_failure;

pub(crate) use load_failure::LoadFailure;

/// Default per-interest byte budget for deltas buffered while a snapshot loads.
pub const DEFAULT_BUFFER_BUDGET: usize = 4 * 1024 * 1024;
/// `GapFrame.reason` of a host whose live channel lagged; its event log still has every change.
const LAGGED: &str = "overflow";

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
#[doc(hidden)]
pub fn check_raw_attachment_len(len: usize) -> Result<(), String> {
    if len > MAX_ATTACHMENT_METADATA_BYTES {
        return Err(format!(
            "attachment metadata is {len} bytes; maximum is {MAX_ATTACHMENT_METADATA_BYTES}"
        ));
    }
    Ok(())
}

/// Per-item attachment count cap shared by the raw wire guard and post-decode validation.
#[doc(hidden)]
pub fn check_attachment_count(count: usize) -> Result<(), String> {
    if count > MAX_ATTACHMENTS_PER_ITEM {
        return Err(format!(
            "transcript item has {count} attachments; maximum is {MAX_ATTACHMENTS_PER_ITEM}"
        ));
    }
    Ok(())
}

/// Per-item total encoded attachment cap shared by the raw wire guard and post-decode validation.
#[doc(hidden)]
pub fn check_attachments_total(total: usize) -> Result<(), String> {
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
    /// The activity journal; `All` leaves it out.
    Activity,
}

impl Collection {
    pub const ALL: [Collection; 21] = [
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
        Self::Activity,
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
            Self::Activity => "activity",
        }
    }

    /// Whether a new connection may go on after the last cursor; a restored host counts the journal's cursors again.
    fn resumes_across_connections(self) -> bool {
        self != Self::Activity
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterestPhase {
    Subscribing,
    Loading,
    Live,
    /// The host cannot serve it, for this reason; only a new stream session or opening it again retries.
    Failed(Arc<str>),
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
        /// Each event with the cursor of its own delta.
        events: Vec<(u64, v1::Event)>,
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
    Failed(Arc<str>),
}

#[derive(Debug)]
struct Interest {
    spec: InterestSpec,
    generation: u64,
    phase: Phase,
    /// The epoch this generation's cursors count in: what `Ready` named, then that of the installed snapshot.
    epoch: Option<String>,
    applied: Option<u64>,
    acknowledged: Option<u64>,
    caught_up: bool,
    /// The load missed deltas: this generation takes no more frames and a resume replays them.
    is_overflowed: bool,
    /// Where the last resume after a lag started; the next one must start later, or the interest loads again.
    lag_resume: Option<u64>,
    /// Loads that failed since the last one that was installed.
    failed_loads: u32,
}

impl Interest {
    /// Ends the buffer of a load at its last delta; the load goes on and a resume replays what follows.
    fn stop_buffering(&mut self, cause: &str) {
        let Phase::Loading {
            cut, buffer, bytes, ..
        } = &self.phase
        else {
            return;
        };
        self.is_overflowed = true;
        tracing::warn!(
            interest = %self.spec.interest_id,
            cause,
            buffered_bytes = *bytes,
            cursor = buffer.keys().next_back().unwrap_or(cut),
            "changes dropped while a snapshot loads; the host replays those after this cursor"
        );
    }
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

    /// The epoch the host named when it accepted this subscription; `None` when it named none.
    pub(crate) fn subscribed_epoch(&self, interest_id: &str) -> Option<&str> {
        self.interests.get(interest_id)?.epoch.as_deref()
    }

    pub fn statuses(&self) -> Vec<InterestStatus> {
        self.interests
            .values()
            .map(|i| InterestStatus {
                interest_id: i.spec.interest_id.clone(),
                generation: i.generation,
                phase: match &i.phase {
                    Phase::Subscribing { .. } => InterestPhase::Subscribing,
                    Phase::Loading { .. } => InterestPhase::Loading,
                    Phase::Live { .. } => InterestPhase::Live,
                    Phase::Failed(reason) => InterestPhase::Failed(Arc::clone(reason)),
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
            is_overflowed: false,
            lag_resume: None,
            failed_loads: 0,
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
            .filter_map(|id| {
                let resumes = self.interests[&id]
                    .spec
                    .collection
                    .resumes_across_connections();
                if resumes {
                    self.resubscribe(&id)
                } else {
                    self.rebase(&id)
                }
            })
            .collect()
    }

    fn resubscribe(&mut self, interest_id: &str) -> Option<v1::ClientFrame> {
        let mut interest = self.interests.remove(interest_id)?;
        interest.generation += 1;
        interest.caught_up = false;
        interest.is_overflowed = false;
        let after = match interest.phase {
            Phase::Live { .. } => interest.applied,
            // A resume the host has not answered yet still stands at its applied cursor.
            Phase::Subscribing { after } => after.and(interest.applied),
            Phase::Loading { .. } | Phase::Failed(_) => None,
        };
        if after.is_none() {
            interest.applied = None;
            interest.lag_resume = None;
        }
        interest.phase = Phase::Subscribing { after };
        interest.epoch = after.and(self.epoch.clone());
        interest.acknowledged = None;
        let frame = self.subscribe_frame(&interest, after);
        self.interests.insert(interest_id.to_owned(), interest);
        Some(frame)
    }

    /// Reopens an interest whose load overflowed right after its applied cursor; `None` when the load kept every delta.
    pub fn resume_after_overflow(
        &mut self,
        interest_id: &str,
        generation: u64,
    ) -> Option<v1::ClientFrame> {
        let interest = self.current_mut(interest_id, generation)?;
        if !interest.is_overflowed || !matches!(interest.phase, Phase::Live { .. }) {
            return None;
        }
        self.resubscribe(interest_id)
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
            None => Vec::new(),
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
        interest.epoch = Some(ready.stream_epoch).filter(|epoch| !epoch.is_empty());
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
        if interest.is_overflowed {
            return Vec::new();
        }
        match &mut interest.phase {
            Phase::Subscribing { .. } | Phase::Failed(_) => Vec::new(),
            Phase::Loading {
                cut, buffer, bytes, ..
            } => {
                if delta.cursor <= *cut || buffer.contains_key(&delta.cursor) {
                    return Vec::new();
                }
                let next_bytes = bytes.saturating_add(delta.encoded_len());
                if next_bytes > budget {
                    interest.stop_buffering("the buffer is full");
                    return Vec::new();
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
                    events: delta.event.map(|e| (delta.cursor, e)).into_iter().collect(),
                }]
            }
        }
    }

    fn on_gap(&mut self, gap: v1::GapFrame) -> Vec<SyncAction> {
        let Some(interest) = self.current_mut(&gap.interest_id, gap.generation) else {
            return Vec::new();
        };
        if matches!(interest.phase, Phase::Failed(_)) {
            return Vec::new();
        }
        if interest.is_overflowed {
            tracing::debug!(
                interest = %gap.interest_id,
                reason = %gap.reason,
                "gap in changes that a replay covers anyway"
            );
            return Vec::new();
        }
        let after = match interest.phase {
            Phase::Loading { .. } if gap.reason == LAGGED => {
                interest.stop_buffering("the host fell behind");
                return Vec::new();
            }
            Phase::Live { .. } if gap.reason == LAGGED => interest.applied,
            _ => None,
        };
        let frame = if after > interest.lag_resume {
            interest.lag_resume = after;
            tracing::warn!(
                interest = %gap.interest_id,
                reason = %gap.reason,
                cursor = after,
                "the host fell behind; resuming after the applied cursor"
            );
            self.resubscribe(&gap.interest_id)
        } else {
            tracing::warn!(
                interest = %gap.interest_id,
                reason = %gap.reason,
                cursor = interest.applied,
                "changes were lost; loading again at a fresh cut"
            );
            self.rebase(&gap.interest_id)
        };
        frame
            .map(|frame| SyncAction::Send(Box::new(frame)))
            .into_iter()
            .collect()
    }

    fn on_caught_up(&mut self, frame: v1::CaughtUpFrame) -> Vec<SyncAction> {
        let Some(interest) = self.current_mut(&frame.interest_id, frame.generation) else {
            return Vec::new();
        };
        if interest.is_overflowed {
            return Vec::new();
        }
        match &mut interest.phase {
            Phase::Subscribing { .. } | Phase::Failed(_) => Vec::new(),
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

    /// Completes a snapshot load: returns `None` for a retired generation, else drains the buffer in cursor order. Once that is applied, call `resume_after_overflow`.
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
        let caught_up = caught_up.filter(|_| !interest.is_overflowed);
        let last_delta = buffer.keys().next_back().copied().unwrap_or(cut);
        let cursor = last_delta.max(cut).max(caught_up.unwrap_or(0));
        interest.caught_up = caught_up.is_some();
        interest.phase = Phase::Live { staged: cursor };
        interest.epoch = epoch;
        interest.failed_loads = 0;
        Some(SyncAction::Apply {
            interest_id: interest_id.to_owned(),
            generation,
            cursor,
            events: buffer
                .into_iter()
                .filter_map(|(at, delta)| Some((at, delta.event?)))
                .collect(),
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
mod tests;
