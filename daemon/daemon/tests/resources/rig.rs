//! A keeper over real slices in a state folder of its own, so no name can meet those of a real akortd.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use akort_daemon_containment::resources::scopes::ScopeRow;
use akort_daemon_containment::resources::slices::SliceUsage;
use akort_daemon_containment::resources::{
    HostFuture, HostRead, HostWrite, Launch, LaunchPrefix, LimitState, Permit, Placement,
    ProjectLimit, ProjectState, ResourceHost, Resources, Support, Unavailable,
};
use parking_lot::Mutex;

use super::slices::Watched;
use super::worker::Worker;

/// Only ever elapses when a test is about to fail.
pub const LIMIT: Duration = Duration::from_secs(45);
const LOOK_AGAIN: Duration = Duration::from_millis(20);
const MIB: u64 = 1 << 20;
/// 4 GiB of it must stay for `shared`. Only our own slices ever get these limits.
pub const POOL_MIB: u64 = 8 << 10;

pub fn mib(value: u64) -> u64 {
    value * MIB
}

pub fn required() -> bool {
    std::env::var_os("AKORT_REQUIRE_CGROUPS").is_some_and(|value| value == "1")
}

pub fn skip(why: &dyn std::fmt::Display) {
    assert!(!required(), "AKORT_REQUIRE_CGROUPS=1: {why}");
    eprintln!("SKIPPED: {why}");
}

/// With swap the kernel can move a worker's memory out of the way of a limit, so "in use" means nothing.
pub fn has_swap() -> bool {
    let swaps = std::fs::read_to_string("/proc/swaps").unwrap_or_default();
    swaps.lines().count() > 1
}

/// Dead, or dead and not collected by its parent yet.
pub fn gone(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with(['Z', 'X'])),
        Err(_) => true,
    }
}

/// Polls until `probe` yields a value; panics with `what` after [`LIMIT`].
pub async fn until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(value) = probe() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(LOOK_AGAIN).await;
    }
}

/// The group of a process, relative to the cgroup mount.
pub fn group_of(pid: u32) -> PathBuf {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).expect("a live process");
    let own = text.lines().find_map(|line| line.strip_prefix("0::"));
    PathBuf::from(own.expect("cgroup v2"))
}

/// The slice and the scope of a process that must be in the `main` group of an otherwise empty scope.
pub fn placed_in(pid: u32) -> (String, String) {
    let group = group_of(pid);
    assert!(group.ends_with("main"), "{pid} is in {}", group.display());
    let scope = group.parent().expect("a scope");
    let mounted = Path::new("/sys/fs/cgroup").join(scope.strip_prefix("/").expect("absolute"));
    let root = std::fs::read_to_string(mounted.join("cgroup.procs")).expect("scope root");
    assert_eq!(root.trim(), "", "the scope root holds processes");
    let name = |path: &Path| {
        let name = path.file_name().expect("a name");
        name.to_string_lossy().into_owned()
    };
    (name(scope.parent().expect("a slice")), name(scope))
}

/// A folder with short paths, since sockets below it are limited to about 100 bytes.
pub struct Folder(PathBuf);

impl Folder {
    pub fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let path = PathBuf::from(format!("/tmp/akrs-{}", &id[id.len() - 10..]));
        std::fs::create_dir_all(path.join("work")).expect("create a test folder");
        // akortd refuses one that others may write to, whatever the umask.
        akort_daemon_kernel::ipc::ensure_private_dir(&path.join("state")).expect("state folder");
        Self(std::fs::canonicalize(&path).expect("canonical test folder"))
    }

    pub fn state(&self) -> PathBuf {
        self.0.join("state")
    }

    pub fn work(&self) -> PathBuf {
        self.0.join("work")
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Removes every scope, slice and slice setting of one state folder, also after a failed test.
pub struct Groups(pub Support);

impl Groups {
    /// The real tools, names and slices of `state_dir`; `None` after a skip line.
    pub fn of(state_dir: &Path) -> Option<Self> {
        match Resources::probe(state_dir, false).support() {
            Ok(support) => Some(Self(support.clone())),
            Err(unavailable) => {
                skip(unavailable);
                None
            }
        }
    }

    pub fn scopes(&self) -> Vec<PathBuf> {
        let prefix = self.0.names.prefix();
        let scopes = self.0.slices.scopes_with_prefix(&prefix);
        scopes.expect("list scopes")
    }

    fn systemctl(&self, args: &[&str]) -> Result<(), String> {
        let mut child = Command::new(&self.0.tools.systemctl)
            .env_clear()
            .env("XDG_RUNTIME_DIR", &self.0.tools.runtime_dir)
            .args(["--user", "--no-pager", "--no-ask-password", "--quiet"])
            .args(args)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|error| error.to_string())?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait().map_err(|error| error.to_string())? {
                Some(status) if status.success() => return Ok(()),
                Some(status) => return Err(format!("systemctl {args:?}: {status}")),
                None if Instant::now() < deadline => std::thread::sleep(LOOK_AGAIN),
                None => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("systemctl {args:?} did not end"));
                }
            }
        }
    }

    /// The slices `set-property --runtime` left settings for.
    fn configured(&self) -> Vec<String> {
        let root = self.0.names.root();
        let base = root.trim_end_matches(".slice");
        let settings = self.0.tools.runtime_dir.join("systemd/user.control");
        std::fs::read_dir(settings)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.starts_with(base))
            .filter_map(|name| name.strip_suffix(".d").map(str::to_owned))
            .collect()
    }

    fn remove(&self) -> Result<(), String> {
        let stopped = self.systemctl(&["stop", &self.0.names.root()]);
        let configured = self.configured();
        if !configured.is_empty() {
            let mut revert = vec!["revert"];
            revert.extend(configured.iter().map(String::as_str));
            self.systemctl(&revert)?;
        }
        stopped
    }
}

impl Drop for Groups {
    fn drop(&mut self) {
        let removed = self.remove();
        if !std::thread::panicking() {
            removed.expect("remove the test's slices");
        } else if let Err(error) = removed {
            eprintln!("slices of {} may be left: {error}", self.0.names.root());
        }
    }
}

/// The rows of launches in memory, and the settings; an agent `p-1` belongs to the project `p`.
pub struct Store {
    sql: Mutex<rusqlite::Connection>,
    wishes: Mutex<BTreeMap<String, ProjectLimit>>,
}

impl Store {
    pub fn new() -> Arc<Self> {
        let mut sql = rusqlite::Connection::open_in_memory().expect("database");
        akort_daemon_kernel::storage::migrate_schema(&mut sql).expect("schema");
        Arc::new(Self {
            sql: Mutex::new(sql),
            wishes: Mutex::default(),
        })
    }

    /// Limits in MiB.
    pub fn wish(&self, wishes: &[(&str, u64, Option<u64>)]) {
        let limit = |max: u64, high: Option<u64>| ProjectLimit {
            max_bytes: Some(mib(max)),
            high_bytes: high.map(mib),
        };
        *self.wishes.lock() = wishes
            .iter()
            .map(|(project, max, high)| ((*project).to_owned(), limit(*max, *high)))
            .collect();
    }

    pub fn open_units(&self) -> BTreeSet<String> {
        let sql = self.sql.lock();
        let mut units = sql
            .prepare("SELECT unit FROM resource_scopes WHERE ended_at IS NULL AND unit IS NOT NULL")
            .expect("query");
        let units = units.query_map([], |row| row.get(0)).expect("rows");
        units.collect::<Result<_, _>>().expect("units")
    }
}

impl ResourceHost for Store {
    fn agent_project(&self, agent_id: &str) -> Option<String> {
        agent_id.split('-').next().map(str::to_owned)
    }

    fn wishes(&self) -> BTreeMap<String, ProjectLimit> {
        self.wishes.lock().clone()
    }

    fn write<'a>(&'a self, write: HostWrite) -> HostFuture<'a, ()> {
        Box::pin(async move { write(&self.sql.lock()).map_err(|error| error.to_string()) })
    }

    fn scopes<'a>(&'a self, read: HostRead) -> HostFuture<'a, Vec<ScopeRow>> {
        Box::pin(async move { read(&self.sql.lock()).map_err(|error| error.to_string()) })
    }
}

/// Fields drop in this order: the keeper, then the groups, then the folder.
pub struct Rig {
    pub resources: Arc<Resources>,
    pub slices: Arc<Watched>,
    pub store: Arc<Store>,
    pub groups: Groups,
    pub folder: Folder,
}

impl Rig {
    /// A started keeper with these limits in MiB; `None` after a skip line.
    pub async fn start(wishes: &[(&str, u64, Option<u64>)]) -> Option<Self> {
        let folder = Folder::new();
        let groups = Groups::of(&folder.state())?;
        let store = Store::new();
        store.wish(wishes);
        let (resources, slices) = Self::keeper(&groups);
        let rig = Self {
            resources,
            slices,
            store,
            groups,
            folder,
        };
        rig.boot().await;
        Some(rig)
    }

    fn keeper(groups: &Groups) -> (Arc<Resources>, Arc<Watched>) {
        let slices = Watched::over(groups.0.slices.clone());
        let resources = Resources::with(Ok(Support {
            slices: slices.clone(),
            pool_bytes: mib(POOL_MIB),
            ..groups.0.clone()
        }));
        (resources, slices)
    }

    async fn boot(&self) {
        let started = tokio::time::timeout(LIMIT, self.resources.start(self.store.clone()));
        started.await.expect("in time").expect("a first pass");
    }

    /// akortd dies and starts again: rows, settings, slices and processes are what it left.
    pub async fn restart(&mut self) {
        self.slices.cut();
        (self.resources, self.slices) = Self::keeper(&self.groups);
        self.boot().await;
    }

    pub fn unsupported() -> Arc<Resources> {
        Resources::with(Err(Unavailable {
            step: "scope",
            detail: "a probe that failed".to_owned(),
        }))
    }

    /// Commits new settings and tells the keeper.
    pub fn wish(&self, wishes: &[(&str, u64, Option<u64>)]) {
        self.store.wish(wishes);
        self.resources.wishes_changed();
    }

    pub fn own(&self, project: &str) -> String {
        self.groups.0.names.own(project)
    }

    pub fn child(&self, project: &str) -> String {
        self.groups.0.names.shared_child(project)
    }

    pub fn shared(&self) -> String {
        self.groups.0.names.shared()
    }

    /// What the kernel says; a slice that does not exist has no limit and no use.
    pub fn read(&self, slice: &str) -> SliceUsage {
        let read = self.groups.0.slices.read(slice).expect("read a slice");
        read.unwrap_or_default()
    }

    pub async fn permit(&self, who: Launch) -> Permit {
        let permit = tokio::time::timeout(LIMIT, self.resources.permit(who)).await;
        permit.expect("in time").expect("a permit")
    }

    async fn launch(&self, who: Launch) -> Worker {
        let permit = self.permit(who).await;
        let prefix = permit.prefix().expect("a memory group").clone();
        let worker = Worker::behind(&prefix).await;
        permit.started();
        worker
    }

    /// A session of `agent` as one process.
    pub async fn session(&self, agent: &str) -> Worker {
        let agent_id = agent.to_owned();
        self.launch(Launch::Session { agent_id }).await
    }

    pub async fn verify(&self, project: &str, attempt: uuid::Uuid, generation: u64) -> Worker {
        self.launch(Launch::Verify {
            project_id: project.to_owned(),
            attempt_id: attempt.to_string(),
            generation,
            index: 0,
        })
        .await
    }

    /// A process in a scope no row knows.
    pub async fn planted(&self, slice: String, unit: String) -> Worker {
        let prefix = LaunchPrefix::new(&self.groups.0.tools, &Placement { slice, unit });
        Worker::behind(&prefix).await
    }

    pub async fn end(&self, workers: Vec<Worker>) {
        for worker in workers {
            worker.end().await;
        }
        self.resources.ended();
    }

    pub fn state(&self, project: &str) -> Option<ProjectState> {
        self.resources.project_states().remove(project)
    }

    /// Waits for a state with these values in MiB, then checks that the kernel has the same in `slice`.
    pub async fn settles(
        &self,
        (project, slice): (&str, &str),
        limit: LimitState,
        max: Option<u64>,
        high: Option<u64>,
    ) -> ProjectState {
        let wanted = (limit, max.map(mib), high.map(mib));
        let what = format!("{project} to be {wanted:?}");
        let mut last = None;
        let deadline = Instant::now() + LIMIT;
        let state = loop {
            let state = self.state(project);
            if let Some(state) = &state
                && (state.limit, state.max_bytes, state.high_bytes) == wanted
            {
                break state.clone();
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for {what}: {last:?}");
            }
            last = state;
            tokio::time::sleep(LOOK_AGAIN).await;
        };
        let seen = self.read(slice);
        assert_eq!((seen.max, seen.high), (wanted.1, wanted.2), "{slice}");
        state
    }

    /// M1: every scope of `project` is directly in `slice`.
    pub fn assert_home(&self, project: &str, slice: &str) {
        let homes = [self.own(project), self.child(project)];
        let scopes = self.groups.scopes();
        let of_project: Vec<_> = scopes
            .iter()
            .filter_map(|scope| scope.parent()?.file_name()?.to_str())
            .filter(|home| homes.iter().any(|known| known == home))
            .collect();
        assert!(!of_project.is_empty(), "{project} runs nothing");
        assert!(of_project.iter().all(|home| *home == slice), "{scopes:?}");
    }
}
