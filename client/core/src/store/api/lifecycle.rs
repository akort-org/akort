use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use tokio::sync::{Notify, watch};

use crate::client::{AkortClient, Rpc};
use crate::command::Command;
use crate::outbox::{DeviceScope, DeviceStorage, MemoryDeviceStorage};
use crate::store::cursor_flush::CursorLedger;
use crate::store::hot_tail::{Feeds, HotTails, PinnedThreads};
use crate::store::listing::ShortLists;
use crate::store::page_reads::PageReads;
use crate::store::prefetch::{self, Prefetch};
use crate::store::scheduled::ScheduledTasksWatermark;
use crate::store::state_cell::{Operation, StateCell};
use crate::store::stream::{Uplink, supervise};
use crate::store::{AkortStore, ConnectionState, Inner, State, StoreSnapshot};
use crate::sync::{Collection, InterestSpec, InterestTable};
use crate::{ClientError, v1};

impl AkortStore {
    pub fn new(client: Arc<dyn AkortClient>, scope: DeviceScope) -> Self {
        Self::with_storage(client, scope, Arc::new(MemoryDeviceStorage::new()))
    }

    pub fn with_storage(
        client: Arc<dyn AkortClient>,
        scope: DeviceScope,
        storage: Arc<dyn DeviceStorage>,
    ) -> Self {
        let view = StoreSnapshot {
            environment_id: scope.environment_id.clone(),
            ..Default::default()
        };
        let state = State {
            table: InterestTable::new(scope.environment_id.clone()),
            view,
            intents: BTreeMap::new(),
            unrecorded: BTreeMap::new(),
            digests: BTreeMap::new(),
            messages: BTreeMap::new(),
            cursors: CursorLedger::default(),
            seen: BTreeSet::new(),
            seen_order: VecDeque::new(),
            refresh_requests: 0,
            refresh_applied: BTreeMap::new(),
            refresh_scoped_latest: BTreeMap::new(),
            global_guide_invalidated_gen: 0,
            scheduled_tasks_watermark: ScheduledTasksWatermark::default(),
            project_sync: crate::project_sync::ProjectSyncState::default(),
            in_flight_project_reads: 0,
            short_lists: ShortLists::default(),
            page_reads: PageReads::default(),
            tails: HotTails::default(),
            feeds: Feeds::default(),
            prefetch: Prefetch::default(),
        };
        let pinned_threads = Arc::<PinnedThreads>::default();
        let uplink = Arc::new(Uplink::default());
        Self {
            inner: Arc::new(Inner {
                client,
                storage,
                state: StateCell::new(state, uplink.clone(), pinned_threads.clone()),
                scope,
                uplink,
                cursor_write: tokio::sync::Mutex::new(()),
                turns: Default::default(),
                setup: Default::default(),
                marks: Default::default(),
                flush_cursors_now: Arc::new(Notify::new()),
                drafts: Default::default(),
                pinned_threads,
            }),
        }
    }

    pub fn client(&self) -> Arc<dyn AkortClient> {
        self.inner.client.clone()
    }

    pub fn scope(&self) -> &DeviceScope {
        &self.inner.scope
    }

    /// The latest complete projection, including the caller's own calls; cheap to clone and safe to hold across frames.
    pub fn snapshot(&self) -> Arc<StoreSnapshot> {
        self.inner.state.snapshot()
    }

    /// Revision notifications for GPUI `Entity<AkortStore>` or UniFFI observers; no polling or idle repaint.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.inner.state.revisions()
    }

    /// Resolves with the first snapshot satisfying `pred`, waiting on change notifications only.
    pub fn wait_for(
        &self,
        pred: impl Fn(&StoreSnapshot) -> bool + Send + 'static,
    ) -> Rpc<Arc<StoreSnapshot>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let mut rx = inner.state.revisions();
            loop {
                let snapshot = inner.state.snapshot();
                if pred(&snapshot) {
                    return Ok(snapshot);
                }
                rx.changed().await.map_err(|_| ClientError::Closed)?;
            }
        })
    }

    /// Starts the per-environment transport supervisor; reconnects with jittered capped backoff.
    pub fn start(&self) {
        let is_supervised = {
            let mut link = self.inner.uplink.lock();
            link.closed = false;
            std::mem::replace(&mut link.supervising, true)
        };
        self.inner.resume_cursors();
        self.inner.ensure_draft_flusher();
        if is_supervised {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            // Prefetching has its own turn beside the stream, and ends with it.
            tokio::select! {
                () = supervise(weak.clone()) => {}
                () = prefetch::run(weak.clone()) => {}
            }
            if let Some(inner) = weak.upgrade() {
                inner.uplink.lock().supervising = false;
            }
        });
    }

    /// Closes the environment stream. Agents keep running on their host.
    pub fn close(&self) {
        let mut link = self.inner.uplink.lock();
        link.closed = true;
        link.outbound = None;
        drop(link);
        self.inner.set_connection(ConnectionState::Closed);
        self.inner.uplink.wake.notify_one();
        self.inner.hurry_cursors();
    }

    /// Saves applied cursors now instead of within half a second; `close` starts this, a host that exits can await it.
    pub fn flush_cursors(&self) -> Rpc<()> {
        let inner = self.inner.clone();
        Box::pin(async move { inner.flush_cursors().await })
    }

    /// Explicit Retry, network-up or foreground: drop the current stream and reconnect immediately.
    pub fn reconnect_now(&self) {
        self.inner.uplink.lock().outbound = None;
        self.inner.uplink.wake.notify_one();
    }

    /// Registers (or replaces) an interest; its snapshot loads at the server's cut and later deltas apply in order.
    pub fn open_interest(&self, spec: InterestSpec) {
        self.inner.state.submit(Operation::OpenInterest(spec));
    }

    /// Opens `spec` again if its load failed for good; does nothing when a click or a reconnect has already started a load.
    pub fn reopen_failed_interest(&self, spec: InterestSpec) {
        self.inner.state.submit(Operation::ReopenFailed(spec));
    }

    pub fn close_interest(&self, interest_id: &str) {
        let operation = Operation::CloseInterest(interest_id.to_owned());
        self.inner.state.submit(operation);
    }

    /// Opens the environment-wide interest covering missions, waves, requests, plan, PRs, routing, machines and recovery.
    pub fn open_environment_interest(&self) {
        self.open_interest(InterestSpec {
            interest_id: "environment".to_owned(),
            collection: Collection::All,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        });
    }

    /// Never waits for the reducer, like opening and closing interests: `snapshot` shows it at once, observers once it is applied.
    pub fn set_draft(&self, thread_id: &str, text: &str) {
        self.inner.state.submit(Operation::SetDraft {
            thread_id: thread_id.to_owned(),
            text: text.to_owned(),
        });
    }

    /// Hides the banner without authorizing execution; the batch stays accessible.
    pub fn dismiss_recovery(&self, recovery_id: &str) {
        let mut state = self.inner.state.lock();
        Arc::make_mut(&mut state.view.dismissed_recoveries).insert(recovery_id.to_owned());
        self.inner.publish(&mut state);
    }

    pub fn register_push_token(
        &self,
        device_id: &str,
        platform: &str,
        token: &str,
        endpoint: Option<String>,
        topic: Option<String>,
        unregister: bool,
    ) -> Rpc<v1::Receipt> {
        self.submit_built(Command::register_push_token(
            self.meta(self.target(), 0),
            device_id,
            platform,
            token,
            endpoint,
            topic,
            unregister,
        ))
    }
}
