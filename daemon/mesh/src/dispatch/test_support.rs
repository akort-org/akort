//! An origin with one mission, one pinned peer and a real worktree, for every crate that tests a dispatch.

use super::*;
use crate::bundle::test_support::host_git;
use crate::lane_process;
use crate::state::MissionMeta;
use crate::test_host::{CoreConfig, TestHost};

pub const MISSION: &str = "m1";

pub const LANE: &str = "lane-a";

pub const PEER: &str = "env-peer";

pub const PEER_NOISE: [u8; 32] = [2; 32];

pub struct TempRoot(pub PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Fixture {
    pub root: TempRoot,
    pub daemon: Arc<DaemonCore>,
    pub peer_key: ed25519_dalek::SigningKey,
    /// A real git worktree outside both roots, with one commit.
    pub repo: PathBuf,
    host: TestHost,
}

fn open_daemon_at(
    host: &TestHost,
    root: &Path,
    work: &str,
    clock: Option<Arc<dyn crate::BootClock>>,
) -> Arc<DaemonCore> {
    std::fs::create_dir_all(root.join(work)).expect("work root");
    let mut config = CoreConfig::new(root.join("state")).with_mesh_work_root(root.join(work));
    if let Some(clock) = clock {
        config = config.with_mesh_clock(clock);
    }
    host.open(config)
}

impl Fixture {
    pub async fn new_on(host: &TestHost, clock: Option<Arc<dyn crate::BootClock>>) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akd-{}", &id[id.len() - 8..]));
        for dir in ["state", "data/repo", "data/ro", "data/work"] {
            std::fs::create_dir_all(root.join(dir)).expect("dir");
        }
        let repo = root.join("data/repo");
        host_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a"), "1").expect("a");
        host_git(&repo, &["add", "-A"]);
        host_git(&repo, &["commit", "-q", "-m", "base"]);
        let daemon = open_daemon_at(host, &root, "data/work", clock);
        let peer_key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let pin = crate::PeerPin {
            env_id: PEER.into(),
            ed25519_pub: peer_key.verifying_key().to_bytes(),
            noise_x25519_pub: PEER_NOISE,
            sealing_x25519_pub: [3; 32],
            revoked: false,
        };
        daemon
            .host(move |tx| {
                let env = tx.env.to_owned();
                tx.internal().missions.insert(
                    MISSION.into(),
                    MissionMeta {
                        owner_epoch: 1,
                        owner_environment_id: env,
                        checkpoint: None,
                        ..Default::default()
                    },
                );
                crate::pin_peer(tx, &pin, 0)
            })
            .await
            .expect("host")
            .expect("seed");
        Self {
            root: TempRoot(root),
            daemon,
            peer_key,
            repo: std::fs::canonicalize(repo).expect("repo"),
            host: host.clone(),
        }
    }

    pub fn reopen(self) -> Self {
        self.reopen_at("data/work")
    }

    pub fn reopen_at(self, work: &str) -> Self {
        let Self {
            root,
            daemon,
            peer_key,
            repo,
            host,
        } = self;
        daemon.shutdown();
        drop(daemon);
        let daemon = open_daemon_at(&host, &root.0, work, None);
        Self {
            root,
            daemon,
            peer_key,
            repo,
            host,
        }
    }

    /// Contained git needs the exclusive delegated cgroup: only `#[ignore]`d tests call this.
    pub fn host(&self) -> DispatchHost {
        let launcher = lane_process::test_launcher(self.daemon.mesh(), self.host.shim_entry);
        DispatchHost::new(&self.daemon, launcher).expect("dispatch host")
    }

    pub fn begin_with(&self, lane: &str, worktree: &Path) -> Begin {
        Begin {
            mission_id: MISSION.into(),
            lane_id: lane.into(),
            agent_id: "agent-1".into(),
            peer_env_id: PEER.into(),
            repo_id: "repo".into(),
            trust_profile: "default".into(),
            worktree_path: worktree.to_string_lossy().into_owned(),
            include_untracked: false,
            lease_expires_at_ms: 1_000_000,
        }
    }

    pub async fn tx<R: Send + 'static>(
        &self,
        decide: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> Result<R, Rejection> {
        self.daemon.host(decide).await.expect("writer")
    }

    pub async fn begin(&self, lane: &str) -> Result<Begun, Rejection> {
        let begin = self.begin_with(lane, &self.repo);
        self.tx(move |tx| begin_dispatch(tx, &begin)).await
    }

    pub async fn sql(&self, statement: &'static str, id: String) {
        self.tx(move |tx| {
            tx.sql()
                .execute(statement, params![id])
                .map(drop)
                .map_err(sql_err)
        })
        .await
        .expect("sql");
    }

    pub async fn row(&self, id: &str) -> DispatchRow {
        load_row(&self.daemon, id).await.expect("row")
    }

    /// A credential lease the next Start registers as an outstanding dispatch credential.
    pub async fn issuance(&self, expires_at_ms: i64) {
        self.tx(move |tx| {
            tx.sql()
                .execute(
                    "INSERT INTO credential_issuances (account_key, peer_env_id, owner_epoch,
                       grant_generation, token_generation, token_revision, expires_at_ms)
                     VALUES ('claude:acct', ?1, 1, 1, 1, 0, ?2)",
                    params![PEER, expires_at_ms],
                )
                .map(drop)
                .map_err(sql_err)
        })
        .await
        .expect("issuance");
    }

    /// A dispatch that reached the peer: snapshot recorded and the start committed.
    pub async fn started(&self, lane: &str) -> Begun {
        let begun = self.begin(lane).await.expect("begin");
        let (id, fence) = (begun.dispatch_id.clone(), begun.fence);
        self.tx(move |tx| {
            record_snapshot(tx, &id, fence, &"b".repeat(40), &"d".repeat(40))?;
            commit_start(tx, &id, fence, "a1", "refs/akort/staging/x/a1", 10).map(drop)
        })
        .await
        .expect("start");
        begun
    }
}

pub fn uncertain(result: Result<impl std::fmt::Debug, Rejection>) {
    assert_eq!(
        result.expect_err("guarded").code(),
        Some(IssueCode::OwnershipUncertain)
    );
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Calls {
    pub negotiate: usize,
    pub start: usize,
    pub cancel: usize,
    pub renew: usize,
}

/// An `OriginLink` that answers locally; Start and Renew replies park until the test releases them.
pub struct StubLink {
    pub calls: tokio::sync::watch::Sender<Calls>,
    pub hold_start: bool,
    pub hold_renew: bool,
    pub refuse_renew: AtomicBool,
    pub start_gate: Semaphore,
    pub renew_gate: Semaphore,
    pub cancel_reply: parking_lot::Mutex<v1::Receipt>,
}

impl StubLink {
    pub fn new(hold_start: bool, hold_renew: bool) -> Arc<Self> {
        Arc::new(Self {
            calls: tokio::sync::watch::channel(Calls::default()).0,
            hold_start,
            hold_renew,
            refuse_renew: AtomicBool::new(false),
            start_gate: Semaphore::new(0),
            renew_gate: Semaphore::new(0),
            cancel_reply: parking_lot::Mutex::new(v1::Receipt::default()),
        })
    }

    pub async fn seen(&self, done: impl Fn(&Calls) -> bool) {
        let mut calls = self.calls.subscribe();
        tokio::time::timeout(Duration::from_secs(60), calls.wait_for(|c| done(c)))
            .await
            .expect("link call in time")
            .expect("link alive");
    }
}

impl OriginLink for StubLink {
    fn negotiate<'a>(
        &'a self,
        _: &'a Arc<DaemonCore>,
        _: &'a str,
        _: v1::NegotiateBundleRefsRequest,
    ) -> Io<'a, Result<v1::NegotiateBundleRefsResponse, Status>> {
        self.calls.send_modify(|c| c.negotiate += 1);
        Box::pin(async { Err(Status::unavailable("stub peer offline")) })
    }

    fn stream_bundle<'a>(
        &'a self,
        _: &'a Arc<DaemonCore>,
        _: &'a str,
        _: BundleChunkStream,
    ) -> Io<'a, Result<v1::BundleReceipt, Status>> {
        Box::pin(async { Err(Status::unavailable("stub peer offline")) })
    }

    fn start<'a>(
        &'a self,
        _: &'a Arc<DaemonCore>,
        _: &'a str,
        _: v1::StartRemoteLaneRequest,
    ) -> Io<'a, Result<v1::Receipt, Status>> {
        self.calls.send_modify(|c| c.start += 1);
        Box::pin(async move {
            if self.hold_start {
                self.start_gate.acquire().await.expect("gate").forget();
            }
            Ok(v1::Receipt::default())
        })
    }

    fn cancel<'a>(
        &'a self,
        _: &'a Arc<DaemonCore>,
        _: &'a str,
        _: v1::CancelDispatchRequest,
    ) -> Io<'a, Result<(v1::Receipt, [u8; 32]), Status>> {
        let reply = self.cancel_reply.lock().clone();
        self.calls.send_modify(|c| c.cancel += 1);
        Box::pin(async move { Ok((reply, PEER_NOISE)) })
    }

    fn renew<'a>(
        &'a self,
        _: &'a Arc<DaemonCore>,
        _: &'a str,
        _: v1::RenewDispatchLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, Status>> {
        self.calls.send_modify(|c| c.renew += 1);
        Box::pin(async move {
            if self.refuse_renew.load(Ordering::Acquire) {
                return Err(Status::failed_precondition("return upload committed"));
            }
            if self.hold_renew {
                self.renew_gate.acquire().await.expect("gate").forget();
            }
            Ok(v1::Receipt::default())
        })
    }
}

pub fn branch_request(worktree: &Path, include_untracked: bool) -> v1::DispatchBranchRequest {
    v1::DispatchBranchRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                mission_id: Some(MISSION.into()),
                node_id: Some(LANE.into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        peer_env_id: PEER.into(),
        repo_id: "repo".into(),
        trust_profile: "default".into(),
        worktree_path: worktree.to_string_lossy().into_owned(),
        include_untracked,
        ..Default::default()
    }
}

pub fn code(result: Result<Begun, Rejection>) -> Option<IssueCode> {
    result.expect_err("refused").code()
}

pub fn refusal(result: Result<(), MeshBootError>) -> CutoverRefusal {
    match result {
        Err(MeshBootError::Cutover(refusal)) => refusal,
        other => panic!("expected a cutover refusal, got {other:?}"),
    }
}

pub fn legacy_claim(work_root: &Path) -> PathBuf {
    let pool = work_root.join("pools/repo/default");
    std::fs::create_dir_all(&pool).expect("pool");
    let claim = pool.join("pool-0.owner");
    std::fs::write(&claim, "legacy").expect("claim");
    claim
}

pub fn repo_common_dir(worktree: &Path) -> Result<PathBuf, DaemonError> {
    super::repo_common_dir(worktree)
}
