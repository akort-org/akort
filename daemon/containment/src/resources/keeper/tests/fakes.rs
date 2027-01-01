//! A user manager and a store in memory, with a switch for each way they can fail.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use rusqlite::Connection;
use tokio::sync::Semaphore;

use crate::resources::probe::tests::fake_tools;
use crate::resources::scopes::{ScopeRow, rows};
use crate::resources::slices::{Names, SliceFs, SliceUsage};
use crate::resources::{
    HostFuture, HostRead, HostWrite, Launch, Permit, PermitError, ProjectLimit, ProjectState,
    ResourceHost, Resources, Support, Unavailable,
};

pub(in crate::resources) const GIB: u64 = 1 << 30;
pub(in crate::resources) const POOL: u64 = 54 * GIB;

pub(in crate::resources) fn limit(max: u64) -> ProjectLimit {
    ProjectLimit {
        max_bytes: Some(max * GIB),
        high_bytes: None,
    }
}

#[derive(Default)]
pub(in crate::resources) struct Kernel {
    pub slices: BTreeMap<String, SliceUsage>,
    /// Scope name to its slice.
    pub scopes: BTreeMap<String, String>,
    /// Scopes `cgroup.kill` does not end.
    pub stuck: BTreeSet<String>,
    pub ended: Vec<String>,
    /// Every change that was made: slice, max, high.
    pub sets: Vec<(String, Option<u64>, Option<u64>)>,
    /// How many more changes work; `None`: all.
    pub sets_left: Option<usize>,
    pub reads_fail: bool,
    pub unread_slices: BTreeSet<String>,
    /// Each change also ends one process in its slice.
    pub kills: bool,
}

#[derive(Default)]
pub(in crate::resources) struct FakeSlices(pub Mutex<Kernel>);

fn broken(what: &str) -> io::Error {
    io::Error::other(what.to_owned())
}

impl SliceFs for FakeSlices {
    fn read(&self, slice: &str) -> io::Result<Option<SliceUsage>> {
        let kernel = self.0.lock();
        if kernel.reads_fail || kernel.unread_slices.contains(slice) {
            return Err(broken("the slice cannot be read"));
        }
        Ok(kernel.slices.get(slice).copied())
    }

    fn set(&self, slice: &str, max: Option<u64>, high: Option<u64>) -> io::Result<()> {
        let mut kernel = self.0.lock();
        match &mut kernel.sets_left {
            Some(0) => return Err(broken("systemctl does not answer")),
            Some(left) => *left -= 1,
            None => {}
        }
        kernel.sets.push((slice.to_owned(), max, high));
        let kills = u64::from(kernel.kills);
        let usage = kernel.slices.entry(slice.to_owned()).or_default();
        usage.max = max;
        usage.high = high;
        usage.oom_kill += kills;
        Ok(())
    }

    fn populated(&self, slice: &str) -> io::Result<bool> {
        let kernel = self.0.lock();
        if kernel.reads_fail || kernel.unread_slices.contains(slice) {
            return Err(broken("the slice cannot be read"));
        }
        Ok(kernel.scopes.values().any(|home| home == slice))
    }

    fn scopes_with_prefix(&self, prefix: &str) -> io::Result<Vec<PathBuf>> {
        let kernel = self.0.lock();
        let found = kernel.scopes.iter();
        Ok(found
            .filter(|(unit, _)| unit.starts_with(prefix))
            .map(|(unit, slice)| PathBuf::from(slice).join(unit))
            .collect())
    }

    fn end_scope(&self, unit: &str, _limit: Duration) -> io::Result<bool> {
        let mut kernel = self.0.lock();
        if kernel.stuck.contains(unit) {
            return Ok(false);
        }
        kernel.scopes.remove(unit);
        kernel.ended.push(unit.to_owned());
        Ok(true)
    }
}

pub(in crate::resources) struct FakeHost {
    pub sql: Mutex<Connection>,
    pub wishes: Mutex<BTreeMap<String, ProjectLimit>>,
    /// Agent to project; an agent named `p-1` belongs to `p` anyway.
    pub without_project: Mutex<BTreeSet<String>>,
    /// Writes wait for a permit here while a test holds them back.
    pub gate: Semaphore,
    pub reads_fail: Mutex<bool>,
    pub writes_fail: Mutex<bool>,
    /// The next question about an agent's project panics, inside the keeper's own task.
    pub projects_panic: Mutex<bool>,
}

const OPEN: usize = 1 << 20;

impl FakeHost {
    pub fn new() -> Arc<Self> {
        let mut sql = Connection::open_in_memory().unwrap();
        crate::storage::migrate_schema(&mut sql).unwrap();
        Arc::new(Self {
            sql: Mutex::new(sql),
            wishes: Mutex::default(),
            without_project: Mutex::default(),
            gate: Semaphore::new(OPEN),
            reads_fail: Mutex::new(false),
            writes_fail: Mutex::new(false),
            projects_panic: Mutex::new(false),
        })
    }

    pub fn hold_writes(&self) {
        self.gate.forget_permits(OPEN);
    }

    pub fn release_writes(&self) {
        self.gate.add_permits(OPEN);
    }

    pub fn rows(&self) -> Vec<ScopeRow> {
        let sql = self.sql.lock();
        let mut ids = sql
            .prepare("SELECT DISTINCT agent_id FROM resource_scopes WHERE agent_id IS NOT NULL")
            .unwrap();
        let agents: Vec<String> = ids
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let ancient = chrono::DateTime::UNIX_EPOCH;
        agents
            .iter()
            .flat_map(|agent| rows::of_agent(&sql, agent, ancient).unwrap())
            .collect()
    }
}

impl ResourceHost for FakeHost {
    fn agent_project(&self, agent_id: &str) -> Option<String> {
        assert!(!*self.projects_panic.lock(), "the project lookup broke");
        if self.without_project.lock().contains(agent_id) {
            return None;
        }
        agent_id.split('-').next().map(str::to_owned)
    }

    fn wishes(&self) -> BTreeMap<String, ProjectLimit> {
        self.wishes.lock().clone()
    }

    fn write<'a>(&'a self, write: HostWrite) -> HostFuture<'a, ()> {
        Box::pin(async move {
            let _turn = self.gate.acquire().await.unwrap();
            if *self.writes_fail.lock() {
                return Err("the disk is full".to_owned());
            }
            let mut sql = self.sql.lock();
            let tx = sql.transaction().unwrap();
            write(&tx).map_err(|error| error.to_string())?;
            tx.commit().map_err(|error| error.to_string())
        })
    }

    fn scopes<'a>(&'a self, read: HostRead) -> HostFuture<'a, Vec<ScopeRow>> {
        Box::pin(async move {
            if *self.reads_fail.lock() {
                return Err("the store cannot be read".to_owned());
            }
            read(&self.sql.lock()).map_err(|error| error.to_string())
        })
    }
}

pub(in crate::resources) struct Rig {
    pub resources: Arc<Resources>,
    pub slices: Arc<FakeSlices>,
    pub host: Arc<FakeHost>,
    pub names: Names,
}

impl Rig {
    /// Not started yet.
    pub fn over(slices: Arc<FakeSlices>, host: Arc<FakeHost>) -> Self {
        let names = Names::new(&std::env::temp_dir());
        let resources = Resources::with(Ok(Support {
            tools: fake_tools(),
            names: names.clone(),
            slices: slices.clone(),
            pool_bytes: POOL,
        }));
        Self {
            resources,
            slices,
            host,
            names,
        }
    }

    pub async fn started(wishes: &[(&str, u64)]) -> Self {
        let rig = Self::over(Arc::default(), FakeHost::new());
        rig.store(wishes);
        rig.start().await.unwrap();
        rig
    }

    /// Without memory groups; not started yet.
    pub fn unsupported_over(host: Arc<FakeHost>) -> Self {
        let mut rig = Self::over(Arc::default(), host);
        rig.resources = Resources::with(Err(Unavailable {
            step: "systemd",
            detail: "systemd 252 is too old".to_owned(),
        }));
        rig
    }

    pub async fn unsupported(wishes: &[(&str, u64)]) -> Self {
        let rig = Self::unsupported_over(FakeHost::new());
        rig.store(wishes);
        rig.start().await.unwrap();
        rig
    }

    pub async fn start(&self) -> Result<(), String> {
        self.resources.start(self.host.clone()).await
    }

    fn store(&self, wishes: &[(&str, u64)]) {
        *self.host.wishes.lock() = wishes
            .iter()
            .map(|(project, max)| ((*project).to_owned(), limit(*max)))
            .collect();
    }

    /// Commits new settings and tells the keeper.
    pub fn wish(&self, wishes: &[(&str, u64)]) {
        self.store(wishes);
        self.resources.wishes_changed();
    }

    /// Lets everything that needs no waiting happen: the paused clock moves only when all tasks are idle.
    pub async fn quiet(&self) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    pub async fn permit(&self, agent: &str) -> Result<Permit, PermitError> {
        let agent_id = agent.to_owned();
        self.resources.permit(Launch::Session { agent_id }).await
    }

    /// What the containment policy does with a permit: one more scope. Returns its unit.
    pub fn spawn(&self, agent: &str) -> Option<String> {
        let prefix = self.resources.placements().take(agent).unwrap()?;
        let value = |name: &str| {
            prefix
                .argv
                .iter()
                .find_map(|arg| arg.to_str()?.strip_prefix(name))
                .unwrap()
                .to_owned()
        };
        let (unit, slice) = (value("--unit="), value("--slice="));
        let mut kernel = self.slices.0.lock();
        kernel.slices.entry(slice.clone()).or_default();
        kernel.scopes.insert(unit.clone(), slice);
        Some(unit)
    }

    /// A whole launch of a session; its unit.
    pub async fn launch(&self, agent: &str) -> String {
        let permit = self.permit(agent).await.unwrap();
        let unit = self.spawn(agent).unwrap();
        permit.started();
        unit
    }

    /// The process tree is over, and the harness says so.
    pub fn exit(&self, unit: &str) {
        self.slices.0.lock().scopes.remove(unit);
        self.resources.ended();
    }

    pub fn usage(&self, slice: &str) -> SliceUsage {
        let kernel = self.slices.0.lock();
        kernel.slices.get(slice).copied().unwrap_or_default()
    }

    pub fn using(&self, slice: &str, bytes: u64) {
        let mut kernel = self.slices.0.lock();
        kernel.slices.entry(slice.to_owned()).or_default().current = bytes;
    }

    pub fn home_of(&self, unit: &str) -> String {
        self.slices.0.lock().scopes[unit].clone()
    }

    pub fn state(&self, project: &str) -> ProjectState {
        self.resources.project_states()[project].clone()
    }
}
