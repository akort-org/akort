//! Permits around the steps of a launch, with the real keeper on a computer where limits do not work.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use akort_daemon_containment::resources::{
    HostFuture, HostRead, HostWrite, ProjectLimit, ResourceHost, Resources, Unavailable, scopes,
};
use parking_lot::Mutex;

use super::*;
use crate::Io;
use crate::containment::ContainmentPolicy;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::mcp::{ExternalMcpPool, McpTokenAuthority};
use crate::pool::{
    Prepared, ReattachRefused, Reattached, RuntimeAdapter, RuntimeClass, SessionBinding,
    SessionLaunch, TerminateOutcome, in_process_launch,
};

const LIMIT: Duration = Duration::from_secs(20);
const HOMELESS: &str = "homeless";

/// A store with only the rows of launches in it; `HOMELESS` is an agent without a project.
struct Store {
    sql: Mutex<rusqlite::Connection>,
    written: watch::Sender<u64>,
}

impl Store {
    fn new() -> Arc<Self> {
        let mut sql = rusqlite::Connection::open_in_memory().unwrap();
        crate::storage::migrate_schema(&mut sql).unwrap();
        Arc::new(Self {
            sql: Mutex::new(sql),
            written: watch::Sender::new(0),
        })
    }

    /// The kind of every row, whether or not its launch ended.
    fn kinds(&self) -> Vec<String> {
        let sql = self.sql.lock();
        let mut rows = sql
            .prepare("SELECT kind FROM resource_scopes ORDER BY kind")
            .unwrap();
        let kinds = rows.query_map([], |row| row.get(0)).unwrap();
        kinds.map(Result::unwrap).collect()
    }

    /// The keeper settles a returned permit's row on its own time.
    async fn settles_on(&self, wanted: &[&str]) {
        let mut written = self.written.subscribe();
        let settled = tokio::time::timeout(LIMIT, async {
            while self.kinds() != wanted {
                written.changed().await.unwrap();
            }
        });
        let settled = settled.await;
        assert!(settled.is_ok(), "{:?} instead of {wanted:?}", self.kinds());
    }
}

impl ResourceHost for Store {
    fn agent_project(&self, agent_id: &str) -> Option<String> {
        (agent_id != HOMELESS).then(|| "project".to_owned())
    }

    fn wishes(&self) -> BTreeMap<String, ProjectLimit> {
        BTreeMap::new()
    }

    fn write<'a>(&'a self, write: HostWrite) -> HostFuture<'a, ()> {
        Box::pin(async move {
            let outcome = write(&self.sql.lock()).map_err(|error| error.to_string());
            self.written.send_modify(|writes| *writes += 1);
            outcome
        })
    }

    fn scopes<'a>(&'a self, read: HostRead) -> HostFuture<'a, Vec<scopes::ScopeRow>> {
        Box::pin(async move { read(&self.sql.lock()).map_err(|error| error.to_string()) })
    }
}

/// Takes its place like a contained launch would, then ends as the test says.
struct Starter {
    class: RuntimeClass,
    policy: ContainmentPolicy,
    hangs: AtomicBool,
    fails_with: Mutex<Option<PoolError>>,
    seen: Mutex<Vec<(&'static str, bool)>>,
}

impl Starter {
    async fn step(&self, step: &'static str, key: &SessionKey) -> Result<(), PoolError> {
        let placed = self.policy.launch_prefix(&key.agent_id).is_ok();
        self.seen.lock().push((step, placed));
        if self.hangs.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.fails_with.lock().clone().map_or(Ok(()), Err)
    }
}

impl RuntimeAdapter for Starter {
    fn adapter_key(&self) -> &'static str {
        "starter"
    }

    fn runtime_class(&self) -> RuntimeClass {
        self.class
    }

    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        _spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            self.step("prepare", key)
                .await
                .map(|()| Prepared::default())
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        _spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.step("spawn", key).await?;
            Ok(in_process_launch("ext".into(), binding))
        })
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        _spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(async move {
            self.step("resume", key).await?;
            Ok(in_process_launch(external_session_id.to_owned(), binding))
        })
    }

    fn reattach<'a>(
        &'a self,
        _key: &'a SessionKey,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async { Err(ReattachRefused::NotReconnectable) })
    }

    fn terminate<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async { Ok(TerminateOutcome::NotRunning) })
    }
}

struct Rig {
    daemon: Arc<AkortDaemon>,
    store: Arc<Store>,
    sockets: Arc<AgentSockets>,
    starter: Arc<Starter>,
    adapter: Arc<WithAgentSockets>,
    _dir: TempDir,
}

impl Rig {
    async fn new(class: RuntimeClass) -> Self {
        let id = uuid::Uuid::now_v7().to_string();
        // Short root keeps agent-sockets/<agent>/*.sock under SUN_LEN.
        let dir = TempDir(PathBuf::from(format!("/tmp/akq-{}", &id[id.len() - 10..])));
        std::fs::create_dir_all(&dir.0).unwrap();
        let resources = Resources::with(Err(Unavailable {
            step: "platform",
            detail: "a test".to_owned(),
        }));
        let store = Store::new();
        resources.start(store.clone()).await.unwrap();
        let policy = ContainmentPolicy::new().with_placements(resources.placements());
        let config = DaemonConfig::new(dir.0.join("state"))
            .with_clock(ts::clock())
            .with_resources(resources);
        let daemon = AkortDaemon::open(config).unwrap();
        let gateway = McpGateway::new(
            daemon.clone(),
            McpTokenAuthority::new().unwrap(),
            ExternalMcpPool::new(),
        );
        let sockets = AgentSockets::new(daemon.state_dir().to_path_buf(), gateway, None);
        let starter = Arc::new(Starter {
            class,
            policy,
            hangs: AtomicBool::new(false),
            fails_with: Mutex::default(),
            seen: Mutex::default(),
        });
        let adapter = Arc::new(WithAgentSockets::new(starter.clone(), sockets.clone()));
        Self {
            daemon,
            store,
            sockets,
            starter,
            adapter,
            _dir: dir,
        }
    }

    fn unpermitted(&self, agent: &str) -> bool {
        self.starter.policy.launch_prefix(agent).is_err()
    }

    async fn finish(self) {
        let stopped = tokio::time::timeout(LIMIT, self.sockets.shutdown());
        stopped.await.expect("stopped in time");
        self.daemon.shutdown();
    }
}

fn key(agent: &str) -> SessionKey {
    ts::key(agent, "starter", "acct")
}

fn binding() -> SessionBinding {
    SessionBinding::fresh(Prepared::default())
}

#[tokio::test]
async fn every_step_has_a_permit_and_none_outlives_its_step() {
    let rig = Rig::new(RuntimeClass::Multiplexed).await;
    let (a, spec) = (key("a"), LaunchSpec::default());
    tokio::time::timeout(LIMIT, async {
        rig.adapter.prepare(&a, &spec).await.unwrap();
        assert!(rig.unpermitted("a"));
        let resumed = rig.adapter.resume(&a, &spec, "ext", &binding()).await;
        assert!(resumed.is_ok() && rig.unpermitted("a"));
        rig.adapter.spawn(&a, &spec, &binding()).await.unwrap();
        assert!(rig.unpermitted("a"));
    })
    .await
    .expect("the steps of one launch do not wait for each other");
    let seen = std::mem::take(&mut *rig.starter.seen.lock());
    assert_eq!(seen, [("prepare", true), ("resume", true), ("spawn", true)]);
    // One open row says it for all three.
    rig.store.settles_on(&["unplaced"]).await;
    rig.finish().await;
}

#[tokio::test]
async fn a_cancelled_step_gives_its_permit_back() {
    let rig = Rig::new(RuntimeClass::PerSessionSubprocess).await;
    let (a, spec) = (key("a"), LaunchSpec::default());
    rig.starter.hangs.store(true, Ordering::SeqCst);
    let (adapter, held) = (rig.adapter.clone(), a.clone());
    let step = tokio::spawn(async move {
        let _ = adapter
            .spawn(&held, &LaunchSpec::default(), &binding())
            .await;
    });
    let reached = tokio::time::timeout(LIMIT, async {
        while rig.starter.seen.lock().is_empty() {
            tokio::task::yield_now().await;
        }
    });
    reached.await.expect("the step runs");
    assert!(!rig.unpermitted("a"), "the permit is out while it hangs");
    step.abort();
    assert!(step.await.unwrap_err().is_cancelled());
    assert!(rig.unpermitted("a"));

    rig.starter.hangs.store(false, Ordering::SeqCst);
    let next = tokio::time::timeout(LIMIT, rig.adapter.prepare(&a, &spec)).await;
    next.expect("not blocked by the cancelled step").unwrap();
    rig.finish().await;
}

#[tokio::test]
async fn an_in_process_step_counts_only_if_it_may_run() {
    let rig = Rig::new(RuntimeClass::InProcess).await;
    let (a, spec) = (key("a"), LaunchSpec::default());
    *rig.starter.fails_with.lock() = Some(PoolError::Launch("no".into()));
    let failed = rig.adapter.spawn(&a, &spec, &binding()).await;
    assert_eq!(failed, Err(PoolError::Launch("no".into())));
    rig.store.settles_on(&[]).await;
    *rig.starter.fails_with.lock() = Some(PoolError::MayStillRun(None));
    let unclear = rig.adapter.spawn(&a, &spec, &binding()).await;
    assert_eq!(unclear, Err(PoolError::MayStillRun(None)));
    rig.store.settles_on(&["in_process"]).await;
    rig.finish().await;
}

#[tokio::test]
async fn a_refused_permit_refuses_the_step_in_its_own_words() {
    let rig = Rig::new(RuntimeClass::Multiplexed).await;
    let refused = rig
        .adapter
        .prepare(&key(HOMELESS), &LaunchSpec::default())
        .await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("project")),
        "{refused:?}"
    );
    assert!(rig.starter.seen.lock().is_empty(), "nothing was started");
    rig.finish().await;
}
