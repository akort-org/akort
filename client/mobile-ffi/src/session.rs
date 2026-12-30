use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use akort_client::{
    AkortClient, AkortStore, BackendMode, Collection, ConnectedClient, ConnectionState,
    DeviceScope, GrpcAuth, InterestSpec, RemoteRoute, ShadowControls, StoreSnapshot,
    connect as connect_client, connect_with_auth, v1,
};
use parking_lot::Mutex;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::hosts::MobileRouteHop;
use crate::outbox::{MobileDeviceStorage, StoredThreadMission};
use crate::records::{
    DEFAULT_MAX_ROWS, MobileBackendMode, MobileError, MobileRecoveryBatch,
    MobileRecoveryLeadOutcome, MobileResumeAllResult, MobileSnapshot, project_snapshot,
};
use crate::wave4::MobileCapabilitySupport;

thread_local! {
    static IN_OBSERVER_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

#[uniffi::export(callback_interface)]
pub trait MobileObserver: Send + Sync {
    fn on_snapshot(&self, snapshot: MobileSnapshot);
}

#[derive(Default)]
pub(crate) struct LocalProjection {
    pub(crate) batches: BTreeMap<String, MobileRecoveryBatch>,
    pub(crate) outcomes: BTreeMap<(String, String), MobileRecoveryLeadOutcome>,
    pub(crate) harness_capabilities: BTreeMap<String, Vec<MobileCapabilitySupport>>,
    pub(crate) bump: u64,
}

struct ObserverEntry {
    active: AtomicBool,
    observer: Box<dyn MobileObserver>,
}

#[derive(uniffi::Object)]
pub struct MobileSession {
    pub(crate) runtime: Runtime,
    pub(crate) store: AkortStore,
    client: Arc<dyn AkortClient>,
    pub(crate) scope: DeviceScope,
    pub(crate) storage: Arc<MobileDeviceStorage>,
    shadow: Option<ShadowControls>,
    host_pins: Option<v1::HostPins>,
    max_rows: usize,
    offline: Arc<AtomicBool>,
    suspended: Arc<AtomicBool>,
    flush_on_live: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    transport_down: AtomicBool,
    pub(crate) local: Arc<Mutex<LocalProjection>>,
    local_tx: watch::Sender<u64>,
    observers: Arc<Mutex<BTreeMap<u64, Arc<ObserverEntry>>>>,
    next_sub_id: AtomicU64,
    emit_gate: Arc<Mutex<()>>,
    forwarder: Mutex<Option<JoinHandle<()>>>,
}

#[uniffi::export]
impl MobileSession {
    #[uniffi::constructor]
    pub fn connect(
        mode: MobileBackendMode,
        environment_id: String,
        principal_id: String,
        device_id: String,
        storage_dir: Option<String>,
    ) -> Result<Arc<Self>, MobileError> {
        Self::connect_backend(
            BackendMode::from(mode),
            None,
            environment_id,
            principal_id,
            device_id,
            storage_dir,
        )
    }

    pub fn snapshot(&self) -> MobileSnapshot {
        self.build_snapshot()
    }

    pub fn subscribe(&self, observer: Box<dyn MobileObserver>) -> Result<u64, MobileError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(MobileError::Closed);
        }
        let id = self.next_sub_id.fetch_add(1, Ordering::Relaxed) + 1;
        let entry = Arc::new(ObserverEntry {
            active: AtomicBool::new(true),
            observer,
        });
        self.observers.lock().insert(id, entry.clone());
        let initial = self.build_snapshot();
        deliver_one(&self.closed, &self.emit_gate, &entry, initial);
        Ok(id)
    }

    pub fn unsubscribe(&self, subscription_id: u64) {
        if let Some(entry) = self.observers.lock().remove(&subscription_id) {
            entry.active.store(false, Ordering::SeqCst);
        }
        if !IN_OBSERVER_CALLBACK.with(Cell::get) {
            let _drain = self.emit_gate.lock();
        }
    }

    pub fn is_offline(&self) -> bool {
        is_effectively_offline(
            self.offline.load(Ordering::SeqCst),
            self.suspended.load(Ordering::SeqCst),
            self.shadow.is_some(),
            self.store.snapshot().connection,
        )
    }

    /// Pauses the background sync stream when the mobile app enters the background; keeps session and observers alive.
    pub fn suspend(&self) -> Result<(), MobileError> {
        self.ensure_open()?;
        if self.suspended.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.store.close();
        self.notify_local_change();
        Ok(())
    }

    /// Re-establishes the sync stream on foregrounding and triggers an automatic outbox flush once live.
    pub fn resume(&self) -> Result<(), MobileError> {
        self.ensure_open()?;
        let was_suspended = self.suspended.swap(false, Ordering::SeqCst);
        self.flush_on_live.store(true, Ordering::SeqCst);
        if was_suspended || self.store.snapshot().connection == ConnectionState::Closed {
            let store = self.store.clone();
            let suspended = self.suspended.clone();
            let closed = self.closed.clone();
            self.runtime.spawn(async move {
                for _ in 0..20 {
                    if closed.load(Ordering::SeqCst) || suspended.load(Ordering::SeqCst) {
                        return;
                    }
                    store.start();
                    store.reconnect_now();
                    if store.snapshot().connection != ConnectionState::Closed {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
        } else {
            self.store.reconnect_now();
        }
        self.notify_local_change();
        Ok(())
    }

    pub fn is_suspended(&self) -> bool {
        self.suspended.load(Ordering::SeqCst)
    }

    pub fn open_mission_tree(&self, mission_id: String, root_agent_id: String) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        self.store.open_interest(InterestSpec {
            interest_id: mission_tree_interest(&mission_id),
            collection: Collection::Agents,
            target: v1::Target {
                environment_id: self.scope.environment_id.clone(),
                mission_id: Some(mission_id),
                entity_id: Some(root_agent_id),
                ..Default::default()
            },
            filter: String::new(),
            page_size: u32::try_from(DEFAULT_MAX_ROWS).unwrap_or(200),
        });
    }

    pub fn open_thread_queue(&self, thread_id: String) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        self.store.open_interest(InterestSpec {
            interest_id: thread_queue_interest(&thread_id),
            collection: Collection::Queue,
            target: v1::Target {
                environment_id: self.scope.environment_id.clone(),
                thread_id: Some(thread_id),
                ..Default::default()
            },
            filter: String::new(),
            page_size: u32::try_from(DEFAULT_MAX_ROWS).unwrap_or(200),
        });
    }

    pub fn close_mission_tree(&self, mission_id: String) {
        self.close_interest(&mission_tree_interest(&mission_id));
    }

    pub fn close_thread_queue(&self, thread_id: String) {
        self.close_interest(&thread_queue_interest(&thread_id));
    }

    pub fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let entries: Vec<Arc<ObserverEntry>> = {
            let mut guard = self.observers.lock();
            guard
                .values()
                .cloned()
                .collect::<Vec<_>>()
                .tap_clear(&mut guard)
        };
        for entry in entries {
            entry.active.store(false, Ordering::SeqCst);
        }
        if let Some(handle) = self.forwarder.lock().take() {
            handle.abort();
        }
        self.store.close();
        self.shutdown_transport();
        // Wait for any in-flight callback on another thread without deadlocking on re-entrant close().
        if !IN_OBSERVER_CALLBACK.with(Cell::get) {
            let _drain = self.emit_gate.lock();
        }
    }
}

trait TapClear<K, V> {
    fn tap_clear(self, map: &mut BTreeMap<K, V>) -> Self;
}

impl<K, V, T> TapClear<K, V> for T {
    fn tap_clear(self, map: &mut BTreeMap<K, V>) -> Self {
        map.clear();
        self
    }
}

impl Drop for MobileSession {
    fn drop(&mut self) {
        self.close();
    }
}

impl MobileSession {
    /// Connects any backend; `credential` is the bearer pairing issued for direct TLS hosts.
    pub(crate) fn connect_backend(
        backend_mode: BackendMode,
        credential: Option<String>,
        environment_id: String,
        principal_id: String,
        device_id: String,
        storage_dir: Option<String>,
    ) -> Result<Arc<Self>, MobileError> {
        let storage = match storage_dir {
            Some(dir) if !dir.trim().is_empty() => {
                Arc::new(MobileDeviceStorage::file_backed(PathBuf::from(dir))?)
            }
            _ => Arc::new(MobileDeviceStorage::in_memory()),
        };
        Self::connect_backend_with(
            backend_mode,
            credential,
            environment_id,
            principal_id,
            device_id,
            storage,
        )
    }

    /// [`Self::connect_backend`] on storage the caller shares with its other sessions.
    pub(crate) fn connect_backend_with(
        backend_mode: BackendMode,
        credential: Option<String>,
        environment_id: String,
        principal_id: String,
        device_id: String,
        storage: Arc<MobileDeviceStorage>,
    ) -> Result<Arc<Self>, MobileError> {
        let scope = DeviceScope {
            environment_id,
            principal_id,
            device_id,
        };
        let runtime = build_runtime()?;
        let connected = match &backend_mode {
            BackendMode::Shadow | BackendMode::GrpcTls { .. } | BackendMode::Coord { .. } => {
                let credential = credential.unwrap_or_default();
                runtime
                    .block_on(connect_with_auth(
                        backend_mode,
                        Some(GrpcAuth::new(
                            &scope.principal_id,
                            &scope.device_id,
                            credential,
                        )),
                    ))
                    .map_err(MobileError::from)?
            }
            _ => runtime
                .block_on(connect_client(backend_mode))
                .map_err(MobileError::from)?,
        };
        Self::init_with_runtime(runtime, connected, scope, storage, DEFAULT_MAX_ROWS)
    }

    pub fn from_connected(
        connected: ConnectedClient,
        scope: DeviceScope,
        storage: Arc<MobileDeviceStorage>,
        max_rows: usize,
    ) -> Result<Arc<Self>, MobileError> {
        let runtime = build_runtime()?;
        Self::init_with_runtime(runtime, connected, scope, storage, max_rows)
    }

    fn init_with_runtime(
        runtime: Runtime,
        connected: ConnectedClient,
        scope: DeviceScope,
        storage: Arc<MobileDeviceStorage>,
        max_rows: usize,
    ) -> Result<Arc<Self>, MobileError> {
        // Later snapshots read the outbox infallibly, so an undecodable file must refuse the session here.
        storage.list_offline_queue(&scope)?;
        let client = connected.client.clone();
        let store = AkortStore::with_storage(connected.client, scope.clone(), storage.clone());
        let (local_tx, mut local_rx) = watch::channel(0u64);
        let offline = Arc::new(AtomicBool::new(false));
        let suspended = Arc::new(AtomicBool::new(false));
        // What an earlier run left behind is reconciled at the first Live, like after a reconnect.
        let flush_on_live = Arc::new(AtomicBool::new(true));
        let auto_flush_in_flight = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let local = Arc::new(Mutex::new(LocalProjection::default()));
        let observers: Arc<Mutex<BTreeMap<u64, Arc<ObserverEntry>>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let emit_gate = Arc::new(Mutex::new(()));

        {
            let _guard = runtime.enter();
            store.open_environment_interest();
            store.start();
        }

        let is_shadow = connected.shadow.is_some();
        let mut store_rx = store.changes();
        let fwd_store = store.clone();
        let fwd_scope = scope.clone();
        let fwd_storage = storage.clone();
        let fwd_offline = offline.clone();
        let fwd_suspended = suspended.clone();
        let fwd_flush_on_live = flush_on_live.clone();
        let fwd_auto_flush = auto_flush_in_flight.clone();
        let fwd_closed = closed.clone();
        let fwd_local = local.clone();
        let fwd_local_tx = local_tx.clone();
        let fwd_observers = observers.clone();
        let fwd_gate = emit_gate.clone();

        let handle = runtime.spawn(async move {
            let initial = fwd_store.snapshot();
            let mut last_live_env_gen = (initial.connection == ConnectionState::Live)
                .then(|| initial.interest("environment").map(|i| i.generation))
                .flatten();
            let mut remembered = None;
            // The session may be Live before this task runs, and then no change would tell.
            let mut is_first_pass = true;
            loop {
                if !std::mem::take(&mut is_first_pass) {
                    tokio::select! {
                        res = store_rx.changed() => {
                            if res.is_err() {
                                break;
                            }
                        }
                        res = local_rx.changed() => {
                            if res.is_err() {
                                break;
                            }
                        }
                    }
                }
                if fwd_closed.load(Ordering::SeqCst) {
                    break;
                }
                let store_snap = fwd_store.snapshot();
                let conn = store_snap.connection;
                let rows = (store_snap.agents.clone(), store_snap.missions.clone());
                let is_remembered = remembered.as_ref().is_some_and(|(agents, missions)| {
                    Arc::ptr_eq(agents, &rows.0) && Arc::ptr_eq(missions, &rows.1)
                });
                if !is_remembered {
                    let is_closed = || fwd_closed.load(Ordering::SeqCst);
                    let shown = thread_missions(&store_snap);
                    match fwd_storage.remember_thread_missions(&fwd_scope, shown, is_closed) {
                        Ok(()) => remembered = Some(rows),
                        Err(error) => {
                            tracing::error!(%error, "the missions of the threads could not be stored");
                        }
                    }
                }
                if matches!(conn, ConnectionState::Reconnecting { .. }) {
                    fwd_flush_on_live.store(true, Ordering::SeqCst);
                }
                if conn == ConnectionState::Live
                    && let Some(env_gen) = store_snap.interest("environment").map(|i| i.generation)
                {
                    match last_live_env_gen {
                        None => last_live_env_gen = Some(env_gen),
                        Some(prev) if env_gen > prev => {
                            last_live_env_gen = Some(env_gen);
                            fwd_flush_on_live.store(true, Ordering::SeqCst);
                        }
                        _ => {}
                    }
                }
                let explicit_offline = fwd_offline.load(Ordering::SeqCst);
                let is_suspended = fwd_suspended.load(Ordering::SeqCst);
                if conn == ConnectionState::Live
                    && !explicit_offline
                    && !is_suspended
                    && fwd_flush_on_live.load(Ordering::SeqCst)
                    && !fwd_auto_flush.swap(true, Ordering::SeqCst)
                {
                    fwd_flush_on_live.store(false, Ordering::SeqCst);
                    // An outbox that cannot be read is flushed too, because the flush shows the error.
                    if fwd_storage.has_unsettled(&fwd_scope).unwrap_or(true) {
                        let af_store = fwd_store.clone();
                        let af_scope = fwd_scope.clone();
                        let af_storage = fwd_storage.clone();
                        let af_flag = fwd_auto_flush.clone();
                        let af_local = fwd_local.clone();
                        let af_local_tx = fwd_local_tx.clone();
                        tokio::spawn(async move {
                            // Its errors are in the storage, and the next snapshot shows them.
                            crate::drafts::flush_outbox_async(&af_store, &af_scope, &af_storage)
                                .await
                                .ok();
                            af_flag.store(false, Ordering::SeqCst);
                            let bump = {
                                let mut guard = af_local.lock();
                                guard.bump = guard.bump.wrapping_add(1);
                                guard.bump
                            };
                            af_local_tx.send_replace(bump);
                        });
                    } else {
                        fwd_auto_flush.store(false, Ordering::SeqCst);
                    }
                }
                let snap = build_snapshot_from(
                    &fwd_store,
                    &fwd_scope,
                    &fwd_storage,
                    explicit_offline,
                    is_suspended,
                    is_shadow,
                    max_rows,
                    &fwd_local,
                );
                let subs: Vec<Arc<ObserverEntry>> =
                    fwd_observers.lock().values().cloned().collect();
                for entry in subs {
                    if fwd_closed.load(Ordering::SeqCst) {
                        return;
                    }
                    deliver_one(&fwd_closed, &fwd_gate, &entry, snap.clone());
                }
            }
        });

        Ok(Arc::new(Self {
            runtime,
            store,
            client,
            scope,
            storage,
            shadow: connected.shadow,
            host_pins: connected.host_pins,
            max_rows: max_rows.max(1),
            offline,
            suspended,
            flush_on_live,
            closed,
            transport_down: AtomicBool::new(false),
            local,
            local_tx,
            observers,
            next_sub_id: AtomicU64::new(0),
            emit_gate,
            forwarder: Mutex::new(Some(handle)),
        }))
    }

    /// Signals the transport to drop its connection, once. It never waits on observers, so a caller closing
    /// several sessions can take every transport down before blocking on any one session's callbacks.
    pub(crate) fn shutdown_transport(&self) {
        if !self.transport_down.swap(true, Ordering::SeqCst) {
            self.client.shutdown();
        }
    }

    /// The verified pins from the connect-time refresh of a pinned TLS host, for the host store to persist.
    pub(crate) fn host_pins(&self) -> Option<v1::HostPins> {
        self.host_pins.clone()
    }

    /// Hands the connected client the operator's route order for a host (see `MobileHosts` modes).
    pub(crate) fn set_remote_route(
        &self,
        env_id: String,
        hops: Vec<MobileRouteHop>,
    ) -> Result<(), MobileError> {
        self.ensure_open()?;
        let route = RemoteRoute {
            env_id,
            hops: hops.into_iter().map(Into::into).collect(),
        };
        self.runtime
            .block_on(self.client.set_remote_route(route))
            .map_err(MobileError::from)
    }

    /// Forces the session offline; a seam for Rust tests, never exported to the apps.
    pub fn set_offline(&self, offline: bool) {
        self.offline.store(offline, Ordering::SeqCst);
        self.notify_local_change();
    }

    pub fn shadow_controls(&self) -> Option<ShadowControls> {
        self.shadow.clone()
    }

    pub fn store(&self) -> &AkortStore {
        &self.store
    }

    pub fn storage(&self) -> &Arc<MobileDeviceStorage> {
        &self.storage
    }

    pub fn scope(&self) -> &DeviceScope {
        &self.scope
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn apply_confirmed_recovery_batch(&self, batch: MobileRecoveryBatch) {
        let mut local = self.local.lock();
        let accept = local
            .batches
            .get(&batch.recovery_id)
            .is_none_or(|cur| batch.revision >= cur.revision);
        if !accept {
            return;
        }
        local.batches.insert(batch.recovery_id.clone(), batch);
        local.bump = local.bump.wrapping_add(1);
        let bump = local.bump;
        drop(local);
        self.local_tx.send_replace(bump);
    }

    pub fn apply_recovery_attempt_outcomes(&self, result: MobileResumeAllResult) {
        // Never touch confirmed RecoveryBatch or banner count from attempt pages.
        let mut local = self.local.lock();
        for outcome in result.outcomes {
            local.outcomes.insert(
                (result.recovery_id.clone(), outcome.lead_id.clone()),
                outcome,
            );
        }
        local.bump = local.bump.wrapping_add(1);
        let bump = local.bump;
        drop(local);
        self.local_tx.send_replace(bump);
    }

    pub fn wait_until(
        &self,
        pred: impl Fn(&MobileSnapshot) -> bool + Send + 'static,
        timeout: Duration,
    ) -> Result<MobileSnapshot, MobileError> {
        let store = self.store.clone();
        let scope = self.scope.clone();
        let storage = self.storage.clone();
        let offline = self.offline.clone();
        let suspended = self.suspended.clone();
        let is_shadow = self.shadow.is_some();
        let local = self.local.clone();
        let max_rows = self.max_rows;
        let mut store_rx = self.store.changes();
        let mut local_rx = self.local_tx.subscribe();

        self.runtime.block_on(async move {
            tokio::time::timeout(timeout, async move {
                loop {
                    let snap = build_snapshot_from(
                        &store,
                        &scope,
                        &storage,
                        offline.load(Ordering::SeqCst),
                        suspended.load(Ordering::SeqCst),
                        is_shadow,
                        max_rows,
                        &local,
                    );
                    if pred(&snap) {
                        return Ok(snap);
                    }
                    tokio::select! {
                        res = store_rx.changed() => {
                            if res.is_err() {
                                return Err(MobileError::Closed);
                            }
                        }
                        res = local_rx.changed() => {
                            if res.is_err() {
                                return Err(MobileError::Closed);
                            }
                        }
                    }
                }
            })
            .await
            .map_err(|_| MobileError::Transport {
                message: "timed out waiting for snapshot condition".to_owned(),
            })?
        })
    }

    pub(crate) fn notify_local_change(&self) {
        let bump = {
            let mut local = self.local.lock();
            local.bump = local.bump.wrapping_add(1);
            local.bump
        };
        self.local_tx.send_replace(bump);
    }

    pub(crate) fn close_interest(&self, interest_id: &str) {
        if !self.closed.load(Ordering::SeqCst) {
            self.store.close_interest(interest_id);
        }
    }

    pub(crate) fn ensure_open(&self) -> Result<(), MobileError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(MobileError::Closed);
        }
        Ok(())
    }

    pub(crate) fn ensure_online(&self, action: &str) -> Result<(), MobileError> {
        self.ensure_open()?;
        if self.is_offline() {
            return Err(crate::outbox::reject_offline_action(action));
        }
        Ok(())
    }

    pub(crate) fn build_snapshot(&self) -> MobileSnapshot {
        build_snapshot_from(
            &self.store,
            &self.scope,
            &self.storage,
            self.offline.load(Ordering::SeqCst),
            self.suspended.load(Ordering::SeqCst),
            self.shadow.is_some(),
            self.max_rows,
            &self.local,
        )
    }
}

pub(crate) fn mission_tree_interest(mission_id: &str) -> String {
    format!("tree-{mission_id}")
}

pub(crate) fn thread_queue_interest(thread_id: &str) -> String {
    format!("queue-{thread_id}")
}

pub(crate) fn thread_transcript_interest(thread_id: &str) -> String {
    format!("transcript-{thread_id}")
}

fn thread_missions(snapshot: &StoreSnapshot) -> Vec<StoredThreadMission> {
    let agents = snapshot.agents.iter();
    agents
        .filter(|(_, agent)| !agent.thread_id.is_empty())
        .filter_map(|(agent_id, agent)| {
            let mission_id = snapshot.agent_mission(agent_id)?;
            let owner_epoch = snapshot.missions.get(&mission_id)?.owner_epoch;
            (owner_epoch != 0).then(|| StoredThreadMission {
                thread_id: agent.thread_id.clone(),
                mission_id,
                owner_epoch,
            })
        })
        .collect()
}

fn is_effectively_offline(
    explicit_offline: bool,
    suspended: bool,
    is_shadow: bool,
    connection: ConnectionState,
) -> bool {
    explicit_offline || suspended || (!is_shadow && !matches!(connection, ConnectionState::Live))
}

#[allow(clippy::too_many_arguments)]
fn build_snapshot_from(
    store: &AkortStore,
    scope: &DeviceScope,
    storage: &MobileDeviceStorage,
    explicit_offline: bool,
    suspended: bool,
    is_shadow: bool,
    max_rows: usize,
    local: &Mutex<LocalProjection>,
) -> MobileSnapshot {
    let store_snap = store.snapshot();
    let is_offline = is_effectively_offline(
        explicit_offline,
        suspended,
        is_shadow,
        store_snap.connection,
    );
    let (outbox, outbox_error) = match storage.list_offline_queue(scope) {
        Ok(outbox) => (outbox, storage.outbox_error(scope)),
        Err(error) => (Vec::new(), Some(error.to_string())),
    };
    let local_guard = local.lock();
    project_snapshot(
        &store_snap,
        is_offline,
        max_rows,
        outbox,
        outbox_error,
        &local_guard,
    )
}

fn deliver_one(
    closed: &AtomicBool,
    emit_gate: &Mutex<()>,
    entry: &ObserverEntry,
    snapshot: MobileSnapshot,
) {
    let _gate = emit_gate.lock();
    if closed.load(Ordering::SeqCst) || !entry.active.load(Ordering::SeqCst) {
        return;
    }
    IN_OBSERVER_CALLBACK.with(|flag| {
        let prev = flag.replace(true);
        entry.observer.on_snapshot(snapshot);
        flag.set(prev);
    });
}

pub(crate) fn build_runtime() -> Result<Runtime, MobileError> {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("akort-mobile-ffi")
        .build()
        .map_err(|e| MobileError::Internal {
            message: format!("build tokio runtime: {e}"),
        })
}
