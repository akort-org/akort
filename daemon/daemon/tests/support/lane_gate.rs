//! Two daemons over the real mesh transport for the Track B gates (B10 `remote_lane_bundle`, B8
//! `remote_build_offload`): TLS + IK loopback listeners, mutual pins and LAN routes, both booted through
//! `dispatch::boot_mesh_lanes`, the real `host_keys::start` tick on a `FakeBootClock` per node.
//!
//! Frozen helpers for G2: `Gate::{dispatch_rpc, until_origin, until_peer, restart_origin, restart_peer,
//! tick, hold_origin_link, hold_peer_link}`. Gates wait on the origin dispatcher's and the peer lanes'
//! `progress()` and never call `dispatch::sweep` directly.
#![allow(dead_code)]

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use akort_daemon::daemon::Actor;
use akort_daemon::mesh::DaemonCore;
use akort_daemon::mesh::bundle::EditFence;
use akort_daemon::mesh::clock::FakeBootClock;
use akort_daemon::mesh::dispatch::{
    self, BundleChunkStream, Dispatcher, DispatcherConfig, MeshLanesConfig, MeshOriginLink,
    OriginLink,
};
use akort_daemon::mesh::lane_process::{self, CgroupRoot, RunLimits};
use akort_daemon::mesh::peer_lane::{
    AcceptPolicy, ContainedAgentRunner, LaneCommand, MeshPeerLink, PeerLanes, PeerLink,
    ReturnUpload,
};
use akort_daemon::mesh::{self, PeerPin, host_keys, transport};
use akort_daemon::{AkortDaemon, DaemonConfig, DaemonError, Io, v1};
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tonic::Status;

use crate::common::{self, TestDir};

pub const A: &str = "env-gate-a";
pub const B: &str = "env-gate-b";
pub const REPO_ID: &str = "repo1";
pub const TRUST_PROFILE: &str = "trusted";
/// The origin lease the gates configure; renewals are due `LEASE / 3` (floor 3 sweeps) before expiry.
pub const LEASE: Duration = Duration::from_secs(600);
/// A bound on every gate wait; a hit is a failure, never a retry.
pub const WAIT: Duration = Duration::from_secs(60);

pub struct Held;

impl EditFence for Held {
    fn still_held(&self) -> Result<(), DaemonError> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Origin,
    Peer,
}

/// A parked link call: `reached` resolves once a call is parked, `release` lets it proceed.
pub struct LinkHold {
    reached: watch::Sender<usize>,
    release: watch::Sender<bool>,
    released: AtomicUsize,
}

impl LinkHold {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reached: watch::channel(0).0,
            release: watch::channel(false).0,
            released: AtomicUsize::new(0),
        })
    }

    async fn park(&self) {
        self.reached.send_modify(|n| *n += 1);
        let _ = self.release.subscribe().wait_for(|go| *go).await;
        self.released.fetch_add(1, Ordering::SeqCst);
    }

    /// Resolves once a call is parked here.
    pub async fn reached(&self) {
        let _ = self.reached.subscribe().wait_for(|n| *n > 0).await;
    }

    pub fn parked(&self) -> usize {
        *self.reached.borrow()
    }

    pub fn release(&self) {
        self.release.send_replace(true);
    }

    /// Calls that were parked and then released.
    pub fn released(&self) -> usize {
        self.released.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OriginCall {
    Negotiate,
    StreamBundle,
    Start,
    Cancel,
    Renew,
}

/// Whether a hold parks before the wrapped call is made or after its reply came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum When {
    Before,
    Reply,
}

/// Wraps the production origin link: one-shot holds per call kind, call counters, scripted refusals.
pub struct OriginHooks {
    inner: MeshOriginLink,
    holds: Mutex<Vec<(OriginCall, When, Arc<LinkHold>)>>,
    refusals: Mutex<HashMap<OriginCall, Vec<Status>>>,
    calls: Mutex<HashMap<OriginCall, usize>>,
}

impl OriginHooks {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MeshOriginLink,
            holds: Mutex::default(),
            refusals: Mutex::default(),
            calls: Mutex::default(),
        })
    }

    pub fn hold(&self, call: OriginCall, when: When) -> Arc<LinkHold> {
        let hold = LinkHold::new();
        self.holds.lock().push((call, when, hold.clone()));
        hold
    }

    /// The next calls of `call` answer these statuses without reaching the peer, in order.
    pub fn refuse(&self, call: OriginCall, statuses: impl IntoIterator<Item = Status>) {
        self.refusals
            .lock()
            .entry(call)
            .or_default()
            .extend(statuses);
    }

    pub fn calls(&self, call: OriginCall) -> usize {
        self.calls.lock().get(&call).copied().unwrap_or(0)
    }

    fn take_hold(&self, call: OriginCall, when: When) -> Option<Arc<LinkHold>> {
        let mut holds = self.holds.lock();
        let at = holds.iter().position(|h| h.0 == call && h.1 == when)?;
        Some(holds.remove(at).2)
    }

    fn note(&self, call: OriginCall) -> Option<Status> {
        *self.calls.lock().entry(call).or_default() += 1;
        let mut refusals = self.refusals.lock();
        let queue = refusals.get_mut(&call)?;
        (!queue.is_empty()).then(|| queue.remove(0))
    }

    async fn around<T>(
        &self,
        call: OriginCall,
        reply: impl Future<Output = Result<T, Status>>,
    ) -> Result<T, Status> {
        if let Some(status) = self.note(call) {
            return Err(status);
        }
        if let Some(hold) = self.take_hold(call, When::Before) {
            hold.park().await;
        }
        let result = reply.await;
        if let Some(hold) = self.take_hold(call, When::Reply) {
            hold.park().await;
        }
        result
    }
}

impl OriginLink for OriginHooks {
    fn negotiate<'a>(
        &'a self,
        daemon: &'a Arc<DaemonCore>,
        peer: &'a str,
        request: v1::NegotiateBundleRefsRequest,
    ) -> Io<'a, Result<v1::NegotiateBundleRefsResponse, Status>> {
        Box::pin(self.around(
            OriginCall::Negotiate,
            self.inner.negotiate(daemon, peer, request),
        ))
    }

    fn stream_bundle<'a>(
        &'a self,
        daemon: &'a Arc<DaemonCore>,
        peer: &'a str,
        chunks: BundleChunkStream,
    ) -> Io<'a, Result<v1::BundleReceipt, Status>> {
        Box::pin(self.around(
            OriginCall::StreamBundle,
            self.inner.stream_bundle(daemon, peer, chunks),
        ))
    }

    fn start<'a>(
        &'a self,
        daemon: &'a Arc<DaemonCore>,
        peer: &'a str,
        request: v1::StartRemoteLaneRequest,
    ) -> Io<'a, Result<v1::Receipt, Status>> {
        Box::pin(self.around(OriginCall::Start, self.inner.start(daemon, peer, request)))
    }

    fn cancel<'a>(
        &'a self,
        daemon: &'a Arc<DaemonCore>,
        peer: &'a str,
        request: v1::CancelDispatchRequest,
    ) -> Io<'a, Result<(v1::Receipt, [u8; 32]), Status>> {
        Box::pin(self.around(OriginCall::Cancel, self.inner.cancel(daemon, peer, request)))
    }

    fn renew<'a>(
        &'a self,
        daemon: &'a Arc<DaemonCore>,
        peer: &'a str,
        request: v1::RenewDispatchLeaseRequest,
    ) -> Io<'a, Result<v1::Receipt, Status>> {
        Box::pin(self.around(OriginCall::Renew, self.inner.renew(daemon, peer, request)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerCall {
    /// A `return_lane` upload (Out or NoChange).
    ReturnLane,
    /// A `deliver` whose message id starts with this prefix, e.g. `"heartbeat:"`.
    Deliver(&'static str),
}

/// Wraps the production peer link: one-shot holds, heartbeats answered `UNAVAILABLE`, call counters.
pub struct PeerHooks {
    inner: MeshPeerLink,
    holds: Mutex<Vec<(PeerCall, When, Arc<LinkHold>)>>,
    heartbeats_unavailable: AtomicBool,
    blocked: watch::Sender<bool>,
    activity: watch::Sender<u64>,
    returns: AtomicUsize,
    delivered: Mutex<Vec<String>>,
}

impl PeerHooks {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: MeshPeerLink,
            holds: Mutex::default(),
            heartbeats_unavailable: AtomicBool::new(false),
            blocked: watch::channel(false).0,
            activity: watch::channel(0).0,
            returns: AtomicUsize::new(0),
            delivered: Mutex::default(),
        })
    }

    pub fn hold(&self, call: PeerCall, when: When) -> Arc<LinkHold> {
        let hold = LinkHold::new();
        self.holds.lock().push((call, when, hold.clone()));
        hold
    }

    /// Heartbeats (`heartbeat:` message ids) answer an immediate retryable `UNAVAILABLE`; never parked.
    pub fn heartbeats_unavailable(&self, on: bool) {
        self.heartbeats_unavailable.store(on, Ordering::SeqCst);
    }

    /// While on, every `return_lane` and every outbox `deliver` waits; turning it off lets them go.
    pub fn block_delivery(&self, on: bool) {
        self.blocked.send_replace(on);
    }

    async fn unblocked(&self) {
        let _ = self.blocked.subscribe().wait_for(|blocked| !*blocked).await;
    }

    /// Return uploads that reached the link (held, blocked or sent).
    pub fn return_calls(&self) -> usize {
        self.returns.load(Ordering::SeqCst)
    }

    pub fn delivered_ids(&self) -> Vec<String> {
        self.delivered.lock().clone()
    }

    fn take_hold(&self, call: PeerCall, when: When, id: &str) -> Option<Arc<LinkHold>> {
        let mut holds = self.holds.lock();
        let at = holds.iter().position(|h| {
            h.1 == when
                && match (h.0, call) {
                    (PeerCall::ReturnLane, PeerCall::ReturnLane) => true,
                    (PeerCall::Deliver(prefix), PeerCall::Deliver(_)) => id.starts_with(prefix),
                    _ => false,
                }
        })?;
        Some(holds.remove(at).2)
    }
}

impl PeerLink for PeerHooks {
    fn deliver<'a>(
        &'a self,
        daemon: &'a Arc<DaemonCore>,
        env_id: &'a str,
        message_id: &'a str,
        payload: v1::PeerPayload,
    ) -> Io<'a, Result<(), Status>> {
        Box::pin(async move {
            if message_id.starts_with("heartbeat:")
                && self.heartbeats_unavailable.load(Ordering::SeqCst)
            {
                return Err(Status::unavailable("gate: heartbeat held"));
            }
            self.unblocked().await;
            if let Some(hold) = self.take_hold(PeerCall::Deliver(""), When::Before, message_id) {
                hold.park().await;
            }
            let result = self
                .inner
                .deliver(daemon, env_id, message_id, payload)
                .await;
            if result.is_ok() {
                self.delivered.lock().push(message_id.to_owned());
            }
            if let Some(hold) = self.take_hold(PeerCall::Deliver(""), When::Reply, message_id) {
                hold.park().await;
            }
            result
        })
    }

    fn return_lane<'a>(
        &'a self,
        daemon: &'a Arc<DaemonCore>,
        env_id: &'a str,
        upload: ReturnUpload,
    ) -> Io<'a, Result<v1::BundleReceipt, Status>> {
        Box::pin(async move {
            self.returns.fetch_add(1, Ordering::SeqCst);
            self.activity.send_modify(|n| *n += 1);
            self.unblocked().await;
            if let Some(hold) = self.take_hold(PeerCall::ReturnLane, When::Before, "") {
                hold.park().await;
            }
            let result = self.inner.return_lane(daemon, env_id, upload).await;
            if let Some(hold) = self.take_hold(PeerCall::ReturnLane, When::Reply, "") {
                hold.park().await;
            }
            result
        })
    }
}

pub struct Node {
    pub env: String,
    pub dir: TestDir,
    pub daemon: Arc<AkortDaemon>,
    pub addr: SocketAddr,
    pub stop: Option<oneshot::Sender<()>>,
    pub boot: Arc<FakeBootClock>,
    tick: Option<tokio::task::JoinHandle<()>>,
}

fn config(env: &str, dir: &TestDir, boot: &Arc<FakeBootClock>) -> DaemonConfig {
    DaemonConfig::new(dir.path().join("state"))
        .with_environment(env, env)
        .with_mesh_work_root(dir.path().join("work"))
        .with_mesh_clock(boot.clone())
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("epoch")
        .as_millis() as i64
}

impl Node {
    pub async fn open(env: &str) -> Self {
        Self::open_with(env, None).await
    }

    /// `boot` is the node's fake BOOTTIME clock; `None` starts a fresh one at the system's wall time.
    pub async fn open_with(env: &str, boot: Option<Arc<FakeBootClock>>) -> Self {
        let boot = boot.unwrap_or_else(|| Arc::new(FakeBootClock::new(now_ms())));
        let dir = TestDir::new(&format!("b10-{env}"));
        let (daemon, addr, stop) = Node::open_at(env, &dir, &boot).await;
        Self {
            env: env.to_owned(),
            dir,
            daemon,
            addr,
            stop: Some(stop),
            boot,
            tick: None,
        }
    }

    /// Stops serving and ticking, drops the daemon and reopens the same state on a new listener (a
    /// crash/restart). The new daemon has no mesh lanes booted and no tick; [`Gate`] restarts do both.
    pub async fn restart(&mut self) {
        self.stop_serving();
        let reopened = Node::open_at(&self.env, &self.dir, &self.boot).await;
        self.daemon = reopened.0;
        self.addr = reopened.1;
        self.stop = Some(reopened.2);
    }

    fn stop_serving(&mut self) {
        if let Some(tick) = self.tick.take() {
            tick.abort();
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.daemon.shutdown();
    }

    pub async fn open_at(
        env: &str,
        dir: &TestDir,
        boot: &Arc<FakeBootClock>,
    ) -> (Arc<AkortDaemon>, SocketAddr, oneshot::Sender<()>) {
        let daemon = AkortDaemon::open(config(env, dir, boot)).expect("open akortd");
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(transport::serve_tls_listener_with_shutdown(
            daemon.clone(),
            listener,
            async move {
                let _ = stopped.await;
            },
        ));
        (daemon, addr, stop)
    }

    /// The real periodic driver (`host_keys::start`): outbox flush, origin sweep and GC wake at start
    /// and on every `SWEEP_INTERVAL` of this node's fake BOOTTIME clock.
    fn start_tick(&mut self) {
        self.tick = Some(host_keys::start(&self.daemon));
    }

    pub fn pin(&self) -> PeerPin {
        let keys = self.daemon.mesh().host_keys().expect("host keys");
        PeerPin {
            env_id: self.env.clone(),
            ed25519_pub: keys.ed25519.verifying_key().to_bytes(),
            noise_x25519_pub: keys.noise.public,
            sealing_x25519_pub: keys.sealing_pub(),
            revoked: false,
        }
    }

    pub fn spki(&self) -> [u8; 32] {
        self.daemon
            .mesh()
            .host_keys()
            .expect("host keys")
            .tls_leaf
            .spki_sha256
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.stop_serving();
    }
}

/// `from` pins `to` and prefers a LAN route to `to`'s listener, pinned to its TLS leaf.
pub async fn route(from: &Node, to: &Node) {
    let (pin, address, spki) = (to.pin(), to.addr.to_string(), to.spki());
    from.daemon
        .host(move |tx| {
            mesh::pin_peer(tx, &pin, 0)?;
            let id = format!("route-{}-lan", pin.env_id);
            tx.put(v1::ConnectionRoute {
                r#ref: Some(tx.make_ref("routes", &id, 1)),
                environment_id: pin.env_id.clone(),
                kind: Some(v1::ConnectionRouteKind::Lan as i32),
                address,
                preferred: true,
                tls_spki_sha256: Some(hex::encode(spki)),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("route");
}

pub fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
        .arg(repo)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

/// The owner's mission on `node`; dispatch requires the origin to own it.
pub async fn mission(node: &Node) -> String {
    let project = node
        .daemon
        .submit(
            &Actor::owner(),
            v1::CreateProjectRequest {
                meta: common::meta(common::target(&node.env), 0),
                workspace_ref: Some(v1::Ref {
                    kind: "workspaces".into(),
                    id: "atlas".into(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("project");
    common::assert_accepted(&project);
    let created = node
        .daemon
        .submit(
            &Actor::owner(),
            v1::CreateMissionRequest {
                meta: common::meta(
                    v1::Target {
                        project_id: Some(project.result.expect("project ref").id),
                        ..common::target(&node.env)
                    },
                    0,
                ),
                title: Some("b10 gate mission".into()),
                runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
                interaction_mode: Some(v1::InteractionMode::Default as i32),
                worktree_policy: Some(v1::WorktreePolicy::IsolatedPerLane as i32),
                ..Default::default()
            },
        )
        .await
        .expect("mission");
    common::assert_accepted(&created);
    created.result.expect("mission ref").id
}

pub const TERMINAL: [&str; 5] = [
    "completed",
    "no_change",
    "cancelled",
    "failed",
    "dispatch_orphaned_on_offline_peer",
];
pub const TERMINAL_SQL: &str =
    "('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer')";

/// A lane script that commits `file` in the lane (the lane's tree is a git worktree).
pub fn commit_script(file: &str) -> String {
    format!(
        "echo changed > {file} && git add -A && git -c user.name=t -c user.email=t@t commit -qm lane"
    )
}

/// What the DispatchBranch receipt names.
#[derive(Debug, Clone)]
pub struct Dispatched {
    pub dispatch_id: String,
    pub fence: u64,
}

pub struct Gate {
    pub a: Node,
    pub b: Node,
    /// B's peer lanes (replaced by [`Gate::restart_peer`]).
    pub lanes: Arc<PeerLanes>,
    /// A's peer lanes (the default host; A is the origin).
    pub origin_lanes: Arc<PeerLanes>,
    /// A's origin dispatcher (replaced by [`Gate::restart_origin`]).
    pub dispatcher: Arc<Dispatcher>,
    pub origin_link: Arc<OriginHooks>,
    pub peer_link: Arc<PeerHooks>,
    pub repo: PathBuf,
    pub mission: String,
    script: String,
}

fn limits() -> RunLimits {
    RunLimits {
        memory_bytes: 512 << 20,
        pids: 64,
        cpu_millicores: 1000,
        fsize_bytes: None,
        nofile: Some(1024),
    }
}

fn peer_lanes(b: &Node, script: &str, link: Arc<PeerHooks>) -> Arc<PeerLanes> {
    Arc::new(PeerLanes::new(
        AcceptPolicy {
            origins: Some([A.to_owned()].into()),
            trust_profiles: None,
            max_concurrent: 2,
        },
        Arc::new(ContainedAgentRunner {
            state_dir: b.daemon.state_dir().to_path_buf(),
        }),
        Some(LaneCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
        }),
        limits(),
        link,
    ))
}

async fn boot_lanes_bounded(
    node: &Node,
    peer: Option<Arc<PeerLanes>>,
    link: Arc<OriginHooks>,
    what: &str,
) -> Arc<Dispatcher> {
    tokio::time::timeout(WAIT, boot_lanes(node, peer, link))
        .await
        .unwrap_or_else(|_| panic!("boot_mesh_lanes hung after {what}"))
}

async fn boot_lanes(
    node: &Node,
    peer: Option<Arc<PeerLanes>>,
    link: Arc<OriginHooks>,
) -> Arc<Dispatcher> {
    dispatch::boot_mesh_lanes(
        &node.daemon,
        MeshLanesConfig {
            peer_lanes: peer,
            dispatcher: DispatcherConfig {
                edit_fence: Arc::new(Held),
                host: None,
                lease: LEASE,
                link,
            },
        },
    )
    .await
    .expect("boot_mesh_lanes")
    .dispatcher
}

impl Gate {
    pub async fn new(script: &str) -> Self {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
            )
            .with_test_writer()
            .try_init();
        CgroupRoot::ensure().expect("delegated cgroup v2 is required; this gate never falls back");
        lane_process::set_test_shim(vec![
            env!("CARGO_BIN_EXE_akortd").into(),
            "__lane-shim".into(),
        ]);
        let (mut a, mut b) = (Node::open(A).await, Node::open(B).await);
        route(&a, &b).await;
        route(&b, &a).await;
        let (origin_link, peer_link) = (OriginHooks::new(), PeerHooks::new());
        let lanes = peer_lanes(&b, script, peer_link.clone());
        boot_lanes(&b, Some(lanes.clone()), OriginHooks::new()).await;
        let dispatcher = boot_lanes(&a, None, origin_link.clone()).await;
        let origin_lanes = a.daemon.mesh().peer_lanes().expect("origin peer lanes");
        a.start_tick();
        b.start_tick();
        let repo = a.dir.path().join("user-repo");
        std::fs::create_dir_all(&repo).expect("repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("a.txt"), "base\n").expect("write");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        let mission = mission(&a).await;
        Self {
            a,
            b,
            lanes,
            origin_lanes,
            dispatcher,
            origin_link,
            peer_link,
            repo,
            mission,
            script: script.to_owned(),
        }
    }

    /// The peer's daemon with the origin's exact DispatchBranch wire, for a lane of the gate's mission.
    pub fn branch_request(&self, lane: &str, include_untracked: bool) -> v1::DispatchBranchRequest {
        v1::DispatchBranchRequest {
            meta: common::meta(
                v1::Target {
                    mission_id: Some(self.mission.clone()),
                    node_id: Some(lane.to_owned()),
                    ..common::target(A)
                },
                0,
            ),
            peer_env_id: B.to_owned(),
            repo_id: REPO_ID.into(),
            trust_profile: TRUST_PROFILE.into(),
            worktree_path: std::fs::canonicalize(&self.repo)
                .expect("realpath")
                .to_string_lossy()
                .into_owned(),
            include_untracked,
            ..Default::default()
        }
    }

    /// The raw DispatchBranch receipt (the ledger route the public gRPC handler submits).
    pub async fn submit_dispatch(
        &self,
        request: v1::DispatchBranchRequest,
    ) -> Result<v1::Receipt, Status> {
        self.a.daemon.submit(&Actor::owner(), request).await
    }

    /// DispatchBranch through the ledger route; the dispatcher drives the row from `staging`.
    pub async fn dispatch_rpc(&self, lane: &str) -> Dispatched {
        self.dispatch_rpc_with(lane, false).await
    }

    pub async fn dispatch_rpc_with(&self, lane: &str, include_untracked: bool) -> Dispatched {
        let receipt = self
            .submit_dispatch(self.branch_request(lane, include_untracked))
            .await
            .expect("DispatchBranch");
        common::assert_accepted(&receipt);
        let result = receipt.result.expect("dispatch ref");
        assert_eq!(result.kind, "remote_dispatches");
        Dispatched {
            dispatch_id: result.id,
            fence: result.revision,
        }
    }

    /// [`Gate::dispatch_rpc`], then waits until the peer acked the Start (the lane is admitted).
    pub async fn dispatch(&self, lane: &str) -> Dispatched {
        let dispatched = self.dispatch_rpc(lane).await;
        self.until_origin(&dispatched.dispatch_id, "start_acked_at_ms IS NOT NULL")
            .await;
        dispatched
    }

    /// A live credential lease the next Start registers as an outstanding dispatch credential.
    pub async fn issue_credential(&self, expires_at_ms: i64) {
        self.a
            .daemon
            .host(move |tx| {
                tx.sql()
                    .execute(
                        "INSERT INTO credential_issuances (account_key, peer_env_id, owner_epoch,
                           grant_generation, token_generation, token_revision, expires_at_ms)
                         VALUES ('claude:acct', ?1, 1, 1, 1, 0, ?2)",
                        rusqlite::params![B, expires_at_ms],
                    )
                    .map(drop)
                    .map_err(|_| akort_daemon::error::issue(v1::IssueCode::InvalidArgument))
            })
            .await
            .expect("host")
            .expect("issuance");
    }

    fn progress(&self) -> [watch::Receiver<u64>; 4] {
        [
            self.dispatcher.progress(),
            self.lanes.progress(),
            self.origin_lanes.progress(),
            self.peer_link.activity.subscribe(),
        ]
    }

    /// Waits until `check` holds, re-evaluating after every origin dispatcher / peer lane commit. The
    /// receivers are taken before each evaluation so no commit between check and wait is missed.
    pub async fn until<F, Fut>(&self, what: &str, mut check: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        let wait = async {
            loop {
                let mut receivers = self.progress();
                for receiver in &mut receivers {
                    receiver.mark_unchanged();
                }
                if check().await {
                    return;
                }
                let [origin, peer, origin_peer, link] = &mut receivers;
                tokio::select! {
                    r = origin.changed() => r.expect("dispatcher progress"),
                    r = peer.changed() => r.expect("peer progress"),
                    r = origin_peer.changed() => r.expect("origin peer progress"),
                    r = link.changed() => r.expect("peer link activity"),
                }
            }
        };
        if tokio::time::timeout(WAIT, wait).await.is_err() {
            panic!("gate wait timed out: {what}\n{}", self.dump().await);
        }
    }

    /// Both ledgers' dispatch rows and the peer outbox, for a failed wait's message.
    pub async fn dump(&self) -> String {
        let origin = self.a.daemon.query_ledger(|sql| {
            let mut stmt = sql.prepare(
                "SELECT dispatch_id, state, dispatch_fence, start_acked_at_ms, cancel_origin, promotion_state,
                        peer_exit_proven_at_ms, failure_reason, lease_expires_at FROM remote_dispatches",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(format!(
                    "origin {:?} {:?} fence={:?} acked={:?} cancel_origin={:?} promo={:?} e3={:?} fail={:?} lease={:?}",
                    r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?,
                    r.get::<_, Option<i64>>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, String>(5)?,
                    r.get::<_, Option<i64>>(6)?, r.get::<_, Option<String>>(7)?, r.get::<_, i64>(8)?,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        });
        let peer = self.b.daemon.query_ledger(|sql| {
            let mut stmt = sql.prepare(
                "SELECT dispatch_id, state, dispatch_fence, exit_code, failure_detail, lease_expires_at,
                        sandbox_proc_state FROM dispatch_worktrees",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(format!(
                    "peer {:?} {:?} fence={:?} exit={:?} detail={:?} lease={:?} proc={:?}",
                    r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?,
                    r.get::<_, Option<i64>>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, i64>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        });
        let outbox = self.b.daemon.query_ledger(|sql| {
            let mut stmt = sql.prepare("SELECT dest_env_id, message_id, state FROM peer_outbox")?;
            let rows = stmt.query_map([], |r| {
                Ok(format!(
                    "outbox {:?} {:?} {:?}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        });
        let now = self.b.daemon.mesh().clock().now_ms();
        let attempts = self.b.daemon.query_ledger(move |sql| {
            let mut stmt = sql.prepare(
                "SELECT dispatch_id, attempt_id, direction, state, origin_env_id, repo_id, owner_epoch,
                        dispatch_fence, ref_name, staged_at_ms, pinned_at_ms, gc_claimed_at_ms
                 FROM quarantine_attempts",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok(format!(
                    "attempt now={now} {:?} {:?} {:?} {:?} origin={:?} repo={:?} epoch={:?} fence={:?} ref={:?} staged={:?} pinned={:?} gc={:?}",
                    r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?, r.get::<_, i64>(7)?, r.get::<_, String>(8)?,
                    r.get::<_, Option<i64>>(9)?, r.get::<_, Option<i64>>(10)?, r.get::<_, Option<i64>>(11)?,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        });
        let inbox = self.a.daemon.query_ledger(|sql| {
            let mut stmt =
                sql.prepare("SELECT origin_env_id, message_id, dispatch_fence FROM peer_inbox")?;
            let rows = stmt.query_map([], |r| {
                Ok(format!(
                    "origin inbox {:?} {:?} fence={:?}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        });
        let (origin, peer, outbox, attempts, inbox) =
            tokio::join!(origin, peer, outbox, attempts, inbox);
        [origin, peer, outbox, attempts, inbox]
            .into_iter()
            .flat_map(|rows| rows.unwrap_or_else(|e| vec![format!("dump failed: {e}")]))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Waits until the origin's `remote_dispatches` row satisfies the SQL predicate `cond`.
    pub async fn until_origin(&self, dispatch_id: &str, cond: &str) {
        let (daemon, id, query) = (
            self.a.daemon.clone(),
            dispatch_id.to_owned(),
            format!("SELECT COUNT(*) FROM remote_dispatches WHERE dispatch_id = ?1 AND ({cond})"),
        );
        self.until(&format!("origin {dispatch_id}: {cond}"), || {
            let (daemon, id, query) = (daemon.clone(), id.clone(), query.clone());
            async move { count(&daemon, query, id).await > 0 }
        })
        .await;
    }

    /// Waits until the peer's `dispatch_worktrees` row satisfies the SQL predicate `cond`.
    pub async fn until_peer(&self, dispatch_id: &str, cond: &str) {
        let (daemon, id, query) = (
            self.b.daemon.clone(),
            dispatch_id.to_owned(),
            format!("SELECT COUNT(*) FROM dispatch_worktrees WHERE dispatch_id = ?1 AND ({cond})"),
        );
        self.until(&format!("peer {dispatch_id}: {cond}"), || {
            let (daemon, id, query) = (daemon.clone(), id.clone(), query.clone());
            async move { count(&daemon, query, id).await > 0 }
        })
        .await;
    }

    /// Advances `side`'s fake BOOTTIME+REALTIME clock; its real tick (`host_keys::start`) and every
    /// worker deadline fire exactly as production would.
    pub fn tick(&self, side: Side, by: Duration) {
        self.node(side).boot.advance(by);
    }

    pub fn tick_both(&self, by: Duration) {
        self.tick(Side::Origin, by);
        self.tick(Side::Peer, by);
    }

    pub fn node(&self, side: Side) -> &Node {
        match side {
            Side::Origin => &self.a,
            Side::Peer => &self.b,
        }
    }

    pub fn hold_origin_link(&self, call: OriginCall, when: When) -> Arc<LinkHold> {
        self.origin_link.hold(call, when)
    }

    pub fn hold_peer_link(&self, call: PeerCall, when: When) -> Arc<LinkHold> {
        self.peer_link.hold(call, when)
    }

    /// A crash and reopen of the origin: no graceful drain, then the whole boot order and the real tick.
    pub async fn restart_origin(&mut self) {
        self.origin_lanes.abandon_supervisors();
        self.a.stop_serving();
        let reopened = Node::open_at(A, &self.a.dir, &self.a.boot).await;
        self.a.daemon = reopened.0;
        self.a.addr = reopened.1;
        self.a.stop = Some(reopened.2);
        route(&self.b, &self.a).await;
        self.b.daemon.mesh().peer_router().invalidate(A);
        self.dispatcher =
            boot_lanes_bounded(&self.a, None, self.origin_link.clone(), "restart_origin").await;
        self.origin_lanes = self
            .a
            .daemon
            .mesh()
            .peer_lanes()
            .expect("origin peer lanes");
        self.a.start_tick();
    }

    /// A crash and reopen of the peer: supervisors die without proving exits, lane processes keep
    /// running until boot reconcile proves and reaps them, then the whole boot order and the real tick.
    pub async fn restart_peer(&mut self) {
        self.lanes.abandon_supervisors();
        self.b.stop_serving();
        let reopened = Node::open_at(B, &self.b.dir, &self.b.boot).await;
        self.b.daemon = reopened.0;
        self.b.addr = reopened.1;
        self.b.stop = Some(reopened.2);
        route(&self.a, &self.b).await;
        self.a.daemon.mesh().peer_router().invalidate(B);
        self.lanes = peer_lanes(&self.b, &self.script, self.peer_link.clone());
        boot_lanes_bounded(
            &self.b,
            Some(self.lanes.clone()),
            OriginHooks::new(),
            "restart_peer",
        )
        .await;
        self.b.start_tick();
    }

    /// The origin-local `CancelDispatch` (the cancel worker then reaches the peer).
    pub async fn cancel(&self, dispatched: &Dispatched) {
        dispatch::cancel_dispatch(
            &self.a.daemon,
            v1::CancelDispatchRequest {
                dispatch_id: dispatched.dispatch_id.clone(),
                dispatch_fence: dispatched.fence,
                ..Default::default()
            },
        )
        .await
        .expect("cancel");
    }

    /// Ends a gate: cancels a still-active dispatch (the peer's CancelAck then proves E3 at the origin)
    /// and waits until the origin row is terminal and the peer released the slot, so no lane cgroup
    /// outlives the test.
    pub async fn finish(&self, dispatched: &Dispatched) {
        let id = &dispatched.dispatch_id;
        if !TERMINAL.contains(&self.origin_state(id).await.as_str()) {
            self.cancel(dispatched).await;
        }
        self.until_origin(id, &format!("state IN {TERMINAL_SQL}"))
            .await;
        self.settled(id).await;
    }

    /// The S8 check `HandoffMission` runs once its checkpoint verifies; `Err` is the refusal code.
    pub async fn handoff_check(&self) -> Result<(), Option<v1::IssueCode>> {
        let mission = self.mission.clone();
        self.a
            .daemon
            .host(move |tx| Ok(mesh::interlock::ownership_settled(tx, &mission, None)))
            .await
            .expect("host")
            .expect("read")
            .map_err(|rejection| rejection.code())
    }

    /// Resolves once the peer finished with the dispatch's slot (supervisor and return worker).
    pub async fn settled(&self, dispatch_id: &str) {
        if tokio::time::timeout(WAIT, self.lanes.settled(dispatch_id))
            .await
            .is_err()
        {
            panic!("peer never settled {dispatch_id}\n{}", self.dump().await);
        }
    }

    pub async fn peer_state(&self, dispatch_id: &str) -> String {
        scalar(
            &self.b.daemon,
            "SELECT state FROM dispatch_worktrees WHERE dispatch_id = ?1",
            dispatch_id,
        )
        .await
    }

    pub async fn origin_state(&self, dispatch_id: &str) -> String {
        scalar(
            &self.a.daemon,
            "SELECT state FROM remote_dispatches WHERE dispatch_id = ?1",
            dispatch_id,
        )
        .await
    }

    /// One column of the origin's `remote_dispatches` row, e.g. `origin_col::<Option<i64>>(id, "peer_exit_proven_at_ms")`.
    pub async fn origin_col<T: rusqlite::types::FromSql + Send + 'static>(
        &self,
        dispatch_id: &str,
        column: &str,
    ) -> T {
        column_of(&self.a.daemon, "remote_dispatches", dispatch_id, column).await
    }

    /// One column of the peer's `dispatch_worktrees` row.
    pub async fn peer_col<T: rusqlite::types::FromSql + Send + 'static>(
        &self,
        dispatch_id: &str,
        column: &str,
    ) -> T {
        column_of(&self.b.daemon, "dispatch_worktrees", dispatch_id, column).await
    }

    /// The peer's per-origin mirror of the gate's repo.
    pub fn peer_mirror(&self) -> PathBuf {
        self.b
            .dir
            .path()
            .join(format!("work/mirrors/{A}/{REPO_ID}.git"))
    }
}

async fn count(daemon: &Arc<AkortDaemon>, query: String, id: String) -> i64 {
    daemon
        .query_ledger(move |sql| Ok(sql.query_row(&query, [id], |r| r.get(0))?))
        .await
        .expect("count")
}

async fn scalar(daemon: &Arc<AkortDaemon>, query: &'static str, id: &str) -> String {
    let id = id.to_owned();
    daemon
        .query_ledger(move |sql| Ok(sql.query_row(query, [id], |r| r.get(0))?))
        .await
        .expect("row")
}

async fn column_of<T: rusqlite::types::FromSql + Send + 'static>(
    daemon: &Arc<AkortDaemon>,
    table: &'static str,
    id: &str,
    column: &str,
) -> T {
    let (id, query) = (
        id.to_owned(),
        format!("SELECT {column} FROM {table} WHERE dispatch_id = ?1"),
    );
    daemon
        .query_ledger(move |sql| Ok(sql.query_row(&query, [id], |r| r.get(0))?))
        .await
        .expect("column")
}
