use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use tokio::sync::Notify;

use crate::client::AkortClient;
use crate::outbox::{DeviceScope, DeviceStorage, HeldMessage};
use crate::sync::{InterestStatus, InterestTable};
use crate::transcripts::{ThreadSummaries, Transcripts};
use crate::v1;

mod account_listing;
mod activity;
mod api;
mod bounded;
mod bounded_rows;
mod cursor_flush;
mod design_gates;
mod draft_flush;
mod fetch;
mod history;
mod hot_tail;
mod limits;
mod listing;
mod load;
mod named_login;
mod page_reads;
mod prefetch;
mod provider_rows;
mod publish;
mod reduce;
mod replay;
mod request_rows;
mod row_bytes;
mod scheduled;
mod scoped_rows;
mod sent;
mod snapshot;
mod state_cell;
mod stream;
mod submit;
#[cfg(test)]
mod tests;
mod transcript_tail;
mod types;
mod validate;

pub use activity::ActivityFeed;
pub use api::{ActivityMarks, ResumedRecovery, StoredDrafts, next_draft_seq};
pub use design_gates::{DesignGateNeed, DesignGatesRead};
pub use hot_tail::ThreadPin;
pub use limits::*;
pub use named_login::{NamedLoginOutcome, named_login_outcome};
pub use provider_rows::ProviderListing;
pub use request_rows::RequestRows;
pub use row_bytes::*;
pub use sent::{SentCommand, SentPhase};
pub use snapshot::account_provider;
pub use types::*;

use cursor_flush::CursorLedger;
use hot_tail::{Feeds, HotTails, PinnedThreads};
use listing::ShortLists;
use page_reads::PageReads;
use prefetch::Prefetch;
use replay::RequestTurns;
use scheduled::ScheduledTasksWatermark;
use sent::owner::{Digest, Intent};
use state_cell::StateCell;
use stream::Uplink;

const OUTBOUND_CAPACITY: usize = 1024;
const ROUTE_EVENT_RESIDENCY: usize = 1000;
const SEEN_EVENT_IDS: usize = 4096;
const MAX_STAGE_CHUNK: usize = 512 * 1024;
/// Largest compaction selection sent inline; anything bigger is staged as a sealed manifest.
pub const INLINE_COMPACT_SELECTION: usize = 512;
const RESUME_GROUP: usize = 100;
const MAX_BACKOFF_MS: u64 = 30_000;

/// Immutable projection published after every applied change; unchanged collections share their `Arc`.
#[derive(Debug, Clone, Default)]
pub struct StoreSnapshot {
    pub revision: u64,
    pub environment_id: String,
    pub connection: ConnectionState,
    /// Event streams opened so far; it grows each time the connection becomes live, also when no snapshot showed the gap.
    pub live_connections: u64,
    pub interests: Arc<Vec<InterestStatus>>,
    pub projects: Arc<BTreeMap<String, v1::Project>>,
    pub projects_hydrated: bool,
    pub missions: Arc<BTreeMap<String, v1::Mission>>,
    pub agents: Arc<BTreeMap<String, v1::Agent>>,
    pub waves: Arc<BTreeMap<String, v1::Wave>>,
    pub queue: Arc<BTreeMap<String, v1::QueueItem>>,
    /// Loaded messages, one contiguous window per thread.
    pub transcript: Arc<Transcripts>,
    /// The latest time, line and turn of every known thread, loaded or not.
    pub thread_summaries: Arc<ThreadSummaries>,
    /// The transcript row of each recent request, published together with the row.
    pub request_rows: Arc<RequestRows>,
    /// Threads whose window says that older messages exist but are not loaded.
    pub threads_with_older: Arc<BTreeSet<String>>,
    /// List collections cut off at the client's page ceiling, as wire/list name to rows loaded.
    pub truncated_lists: Arc<BTreeMap<String, usize>>,
    pub requests: Arc<BTreeMap<String, v1::OwnerRequest>>,
    pub plan_nodes: Arc<BTreeMap<String, v1::PlanNode>>,
    pub plan_edges: Arc<BTreeMap<String, v1::Edge>>,
    pub findings: Arc<BTreeMap<String, v1::Finding>>,
    pub lane_gates: Arc<BTreeMap<String, v1::LaneGate>>,
    pub roi_summaries: Arc<BTreeMap<String, v1::MissionRoiSummary>>,
    pub file_locks: Arc<BTreeMap<String, v1::FileLock>>,
    pub prs: Arc<BTreeMap<String, v1::PullRequest>>,
    pub pins: Arc<BTreeMap<String, v1::Pin>>,
    pub accounts: Arc<BTreeMap<String, v1::Account>>,
    pub quotas: Arc<BTreeMap<String, v1::QuotaWindow>>,
    pub harnesses: Arc<BTreeMap<String, v1::Harness>>,
    pub models: Arc<BTreeMap<String, v1::Model>>,
    pub pools: Arc<BTreeMap<String, v1::Pool>>,
    pub route_events: Arc<BTreeMap<String, v1::RouteEvent>>,
    pub policies: Arc<BTreeMap<String, v1::FallbackPolicy>>,
    pub usage_samples: Arc<BTreeMap<String, v1::UsageSample>>,
    pub usage_pages_complete: bool,
    pub environments: Arc<BTreeMap<String, v1::Environment>>,
    pub connection_routes: Arc<BTreeMap<String, v1::ConnectionRoute>>,
    pub recovery_batches: Arc<BTreeMap<String, v1::RecoveryBatch>>,
    pub recovery_leads: Arc<BTreeMap<(String, String), v1::RecoveryLeadEntry>>,
    pub recovery_outcomes: Arc<BTreeMap<(String, String), v1::RecoveryLeadOutcome>>,
    pub dismissed_recoveries: Arc<BTreeSet<String>>,
    pub receipts: Arc<BTreeMap<String, v1::Receipt>>,
    /// Tentative changes of commands that the host has not answered yet.
    pub pending: Arc<BTreeMap<String, PendingCommand>>,
    /// By request id: sent commands whose result is not shown yet, and refused ones until they are dismissed.
    pub sent: Arc<BTreeMap<String, SentCommand>>,
    pub drafts: Arc<BTreeMap<String, String>>,
    pub stale: Arc<BTreeSet<String>>,
    pub account_sources: Arc<BTreeMap<String, v1::AccountSource>>,
    /// The host's folder of account homes; `None` until listed, or when the host reports none.
    pub accounts_root: Option<Arc<str>>,
    pub provider_listing: ProviderListing,
    pub model_approval_policies: Arc<BTreeMap<(String, String), v1::ModelApprovalPolicy>>,
    pub tab_bindings: Arc<BTreeMap<String, v1::BrowserTabBinding>>,
    pub thread_read_grants: Arc<BTreeMap<String, v1::ThreadReadGrant>>,
    pub plan_adoptions: Arc<BTreeMap<String, v1::PlanAdoption>>,
    pub design_gates: Arc<BTreeMap<String, v1::DesignGate>>,
    /// By step, from the last list of its mission; a step without an entry was not listed.
    pub design_gate_needs: Arc<BTreeMap<String, DesignGateNeed>>,
    /// Rises with everything that can change what a design gate says; a reader that has seen fewer lists the gates again.
    pub design_gate_epoch: u64,
    /// Lightweight design metadata only; design bytes are fetched out of band and never cached here.
    pub design_artifacts: Arc<BTreeMap<String, v1::DesignArtifact>>,
    pub update_status: Option<Arc<v1::UpdateStatus>>,
    /// Times the host said that its update status changed; a reader that has seen fewer reads the status again.
    pub update_status_invalidations: u64,
    pub activity: Arc<ActivityFeed>,
    pub import_manifests: Arc<BTreeMap<String, v1::ImportManifest>>,
    pub import_items: Arc<BTreeMap<String, v1::ImportItem>>,
    pub pr_guides: Arc<BTreeMap<String, v1::GuideEntry>>,
    pub pr_checks: Arc<BTreeMap<String, v1::PrCheck>>,
    pub pr_threads: Arc<BTreeMap<String, v1::ReviewThread>>,
    pub pr_changes: Arc<BTreeMap<String, v1::ChangedFile>>,
    pub pr_hunks: Arc<BTreeMap<String, v1::Hunk>>,
    pub markers: Arc<BTreeMap<String, v1::Marker>>,
    pub scheduled_tasks: Arc<BTreeMap<String, v1::ScheduledTask>>,
    /// PRs whose cached guide a delta invalidated; a global `guides` entry in `stale` covers every PR.
    pub stale_pr_guides: Arc<BTreeSet<String>>,
    /// Peer rows refused by a Wave 4 validator or byte budget; the stream keeps flowing.
    pub rejected_malformed_events: u64,
    pub indexes: StoreIndexes,
    #[cfg(test)]
    drop_probe: state_cell::tests::DropProbe,
}

/// Opaque secondary indexes the reducer keeps beside `requests` and `import_items` for `O(log N)` eviction and cascades.
#[derive(Debug, Clone, Default)]
pub struct StoreIndexes {
    resolved_request_ids: Arc<BTreeSet<String>>,
    import_items_by_manifest: Arc<BTreeMap<String, BTreeSet<String>>>,
}

struct State {
    view: StoreSnapshot,
    table: InterestTable,
    /// By request: commands that the device holds or is about to, each with its owner.
    intents: BTreeMap<String, Intent>,
    /// Attempts per request that are shown as pending while device storage records their intent.
    unrecorded: BTreeMap<String, Arc<()>>,
    /// By request: which command this process took under the id, for as long as it knows the receipt.
    digests: BTreeMap<String, Digest>,
    /// By request: messages that left their composer and whose intent is not recorded yet.
    messages: BTreeMap<String, Arc<HeldMessage>>,
    cursors: CursorLedger,
    seen: BTreeSet<String>,
    seen_order: VecDeque<String>,
    refresh_requests: u64,
    refresh_applied: BTreeMap<String, u64>,
    /// Highest generation of a scoped merge per base collection, so older global listings merge instead of dropping newer scoped rows.
    refresh_scoped_latest: BTreeMap<String, u64>,
    /// Refresh generation issued when an id-less guide invalidation arrived; older in-flight guide reads cannot land.
    global_guide_invalidated_gen: u64,
    scheduled_tasks_watermark: ScheduledTasksWatermark,
    project_sync: crate::project_sync::ProjectSyncState,
    in_flight_project_reads: usize,
    short_lists: ShortLists,
    page_reads: PageReads,
    tails: HotTails,
    feeds: Feeds,
    prefetch: Prefetch,
}

struct Inner {
    client: Arc<dyn AkortClient>,
    scope: DeviceScope,
    storage: Arc<dyn DeviceStorage>,
    state: StateCell,
    uplink: Arc<Uplink>,
    /// Held for the whole of a cursor commit, so there is at most one in flight.
    cursor_write: tokio::sync::Mutex<()>,
    turns: RequestTurns,
    setup: api::SetupChoice,
    marks: api::MarksState,
    flush_cursors_now: Arc<Notify>,
    drafts: draft_flush::DraftWrites,
    pinned_threads: Arc<PinnedThreads>,
}

/// Reactive snapshot + event-delta reducer over any `AkortClient`; one per paired environment, shared by every window.
#[derive(Clone)]
pub struct AkortStore {
    inner: Arc<Inner>,
}
