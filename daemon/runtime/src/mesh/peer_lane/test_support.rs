//! A peer whose lanes run real contained commands, for every crate that tests one.

use tokio::sync::Notify;

use super::*;
use crate::mesh::bundle::test_support::host_git;
use crate::mesh::clock::FakeBootClock;
use crate::mesh::test_host::{CoreConfig, TestHost};
use crate::mesh::{ChannelBinding, Locality, MeshPeer, PeerPin, Transport};

pub struct Fixture(pub PathBuf);

impl Fixture {
    pub fn new(prefix: &str) -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        Self(PathBuf::from(format!(
            "/tmp/{prefix}-{}",
            &id[id.len() - 8..]
        )))
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub const ORIGIN: &str = "env-o";

pub const OTHER: &str = "env-x";

#[derive(Default)]
pub struct RecordingLink {
    pub messages: Mutex<Vec<(String, String, v1::PeerPayload)>>,
    pub returns: Mutex<Vec<(ReturnUpload, u64)>>,
    /// Deliveries still to refuse with UNAVAILABLE (the origin is offline).
    pub fail_deliveries: std::sync::atomic::AtomicUsize,
    pub attempts: std::sync::atomic::AtomicUsize,
    pub delivered: Notify,
    /// Returns still to leave hanging forever (a crash mid-delivery); each one signals `return_started`.
    pub hold_returns: std::sync::atomic::AtomicUsize,
    pub return_started: Notify,
    /// Answers for the next return attempts, in order; once empty every return is accepted.
    pub return_script: Mutex<std::collections::VecDeque<Result<v1::BundleReceipt, Status>>>,
    /// Every upload the link was asked to send, answered or not.
    pub return_attempts: Mutex<Vec<ReturnUpload>>,
    /// Heartbeat sends hang forever (a slow origin); each one signals `heartbeat_parked`.
    pub park_heartbeats: std::sync::atomic::AtomicBool,
    pub heartbeat_parked: Notify,
}

impl RecordingLink {
    pub fn script_returns(
        &self,
        answers: impl IntoIterator<Item = Result<v1::BundleReceipt, Status>>,
    ) {
        self.return_script.lock().extend(answers);
    }
}

impl PeerLink for RecordingLink {
    fn deliver<'a>(
        &'a self,
        _daemon: &'a Arc<DaemonCore>,
        env_id: &'a str,
        message_id: &'a str,
        payload: v1::PeerPayload,
    ) -> Io<'a, Result<(), Status>> {
        use std::sync::atomic::Ordering;
        self.attempts.fetch_add(1, Ordering::SeqCst);
        let refuse = self
            .fail_deliveries
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if refuse {
            return Box::pin(async { Err(Status::unavailable("origin offline")) });
        }
        if message_id.starts_with("heartbeat:") && self.park_heartbeats.load(Ordering::SeqCst) {
            self.heartbeat_parked.notify_one();
            return Box::pin(std::future::pending());
        }
        self.messages
            .lock()
            .push((env_id.to_owned(), message_id.to_owned(), payload));
        self.delivered.notify_one();
        Box::pin(async { Ok(()) })
    }

    fn return_lane<'a>(
        &'a self,
        _daemon: &'a Arc<DaemonCore>,
        _env_id: &'a str,
        upload: ReturnUpload,
    ) -> Io<'a, Result<v1::BundleReceipt, Status>> {
        self.return_attempts.lock().push(upload.clone());
        let held = self
            .hold_returns
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |left| left.checked_sub(1),
            )
            .is_ok();
        if held {
            self.return_started.notify_one();
            return Box::pin(std::future::pending());
        }
        if let Some(answer) = self.return_script.lock().pop_front() {
            return Box::pin(async move { answer });
        }
        let bytes = upload
            .bundle
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map_or(0, |meta| meta.len());
        let dispatch_id = upload.dispatch_id.clone();
        self.returns.lock().push((upload, bytes));
        Box::pin(async move {
            Ok(v1::BundleReceipt {
                dispatch_id,
                accepted: true,
                ..Default::default()
            })
        })
    }
}

pub struct Lanes {
    pub fx: Fixture,
    pub clock: Arc<FakeBootClock>,
    pub daemon: Arc<DaemonCore>,
    pub lanes: Arc<PeerLanes>,
    pub link: Arc<RecordingLink>,
    pub tip: String,
    pub script: Option<String>,
    host: TestHost,
}

fn install_lanes(
    host: &TestHost,
    daemon: &Arc<DaemonCore>,
    script: Option<&str>,
    link: &Arc<RecordingLink>,
) -> Arc<PeerLanes> {
    let lanes = PeerLanes::new(
        AcceptPolicy {
            origins: Some([ORIGIN.to_owned()].into()),
            trust_profiles: None,
            max_concurrent: 2,
        },
        Arc::new(ContainedAgentRunner {
            state_dir: daemon.state_dir().to_path_buf(),
        }),
        script.map(|script| LaneCommand {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
        }),
        RunLimits {
            memory_bytes: 512 * 1024 * 1024,
            pids: 64,
            cpu_millicores: 1000,
            fsize_bytes: None,
            nofile: Some(256),
        },
        link.clone(),
    )
    .with_host({
        let host = host.clone();
        Arc::new(move |daemon| dispatch_host(&host, daemon))
    });
    let lanes = Arc::new(lanes);
    install(daemon, lanes.clone()).expect("install");
    lanes
}

/// `DispatchHost::for_daemon` with the libtest shim instead of the akortd binary.
fn dispatch_host(host: &TestHost, daemon: &Arc<DaemonCore>) -> Result<DispatchHost, DaemonError> {
    DispatchHost::new(
        daemon,
        lane_process::test_launcher(daemon.mesh(), host.shim_entry),
    )
}

pub fn code<T>(result: Result<T, Status>) -> Result<(), tonic::Code> {
    result.map(|_| ()).map_err(|status| status.code())
}

pub fn peer_ctx(env_id: &str) -> ConnCtx {
    ConnCtx {
        locality: Locality::Remote,
        transport: Transport::MeshNoise,
        binding: ChannelBinding::Noise([4; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: env_id.to_owned(),
            noise_static: [1; 32],
        }),
        device_static: None,
    }
}

impl Lanes {
    pub async fn new_on(host: &TestHost, script: Option<&str>) -> Self {
        let fx = Fixture::new("akl7");
        let (state, work) = (fx.0.join("state"), fx.0.join("work"));
        std::fs::create_dir_all(&state).expect("state");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("epoch")
            .as_millis();
        let clock = Arc::new(FakeBootClock::new(i64::try_from(now).expect("ms")));
        let daemon = host.open(
            CoreConfig::new(&state)
                .with_mesh_work_root(&work)
                .with_mesh_clock(clock.clone()),
        );
        let contained = dispatch_host(host, &daemon).expect("host");
        let mirror = contained.layout.mirror(ORIGIN, "repo1").expect("mirror");
        contained
            .owned_repo(&mirror, Vec::new())
            .expect("mirror init");
        let src = fx.0.join("src");
        std::fs::create_dir_all(&src).expect("src");
        host_git(&src, &["init", "-q", "-b", "main"]);
        std::fs::write(src.join("a.txt"), "a\n").expect("a");
        host_git(&src, &["add", "-A"]);
        host_git(&src, &["commit", "-q", "-m", "one"]);
        let tip = host_git(&src, &["rev-parse", "HEAD"]);
        host_git(
            &src,
            &[
                "push",
                "-q",
                mirror.to_str().expect("utf8"),
                "main:refs/akort/staging/d1/a1",
            ],
        );
        daemon
            .host(|tx| {
                for (env, key) in [(ORIGIN, 1u8), (OTHER, 2u8)] {
                    let pin = PeerPin {
                        env_id: env.into(),
                        ed25519_pub: [key; 32],
                        noise_x25519_pub: [key; 32],
                        sealing_x25519_pub: [key; 32],
                        revoked: false,
                    };
                    crate::mesh::pin_peer(tx, &pin, 1)?;
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("pins");
        let link = Arc::new(RecordingLink::default());
        let lanes = install_lanes(host, &daemon, script, &link);
        boot_reconcile(&daemon).await.expect("reconcile");
        Self {
            fx,
            clock,
            daemon,
            lanes,
            link,
            tip,
            script: script.map(str::to_owned),
            host: host.clone(),
        }
    }

    /// The crash half of a gate: shut the daemon down, reopen its state, install fresh lanes, no reconcile yet.
    pub fn reopen(self) -> Self {
        let Self {
            fx,
            clock,
            daemon,
            lanes,
            link,
            tip,
            script,
            host,
        } = self;
        lanes.abandon_supervisors();
        daemon.shutdown();
        drop((daemon, lanes));
        let config = CoreConfig::new(fx.0.join("state"))
            .with_mesh_work_root(fx.0.join("work"))
            .with_mesh_clock(clock.clone());
        let daemon = host.open(config);
        let lanes = install_lanes(&host, &daemon, script.as_deref(), &link);
        Self {
            fx,
            clock,
            daemon,
            lanes,
            link,
            tip,
            script,
            host,
        }
    }

    pub fn dispatch_host(&self) -> DispatchHost {
        dispatch_host(&self.host, &self.daemon).expect("host")
    }

    pub async fn stage(&self, dispatch_id: &str, fence: u64) {
        let now = self.daemon.mesh().clock().now_ms();
        stage_attempt(&self.daemon, dispatch_id, &self.tip, fence, now).await;
    }

    /// Stages `dispatch_id` at `fence` and starts it; the lane launches in its daemon-owned task.
    pub async fn launch(&self, dispatch_id: &str, fence: u64) {
        self.stage(dispatch_id, fence).await;
        start(
            &self.daemon,
            &peer_ctx(ORIGIN),
            self.request(dispatch_id, fence),
        )
        .await
        .expect("start");
    }

    pub async fn ack(&self, dispatch_id: &str, fence: u64) -> v1::CancelAck {
        outbox_ack(&self.daemon, dispatch_id, fence)
            .await
            .expect("a queued CancelAck")
    }

    /// `(state, sandbox_proc_state, sandbox_exited_at_ms, failure_detail, has return_upload)`.
    pub async fn settled_row(
        &self,
        dispatch_id: &str,
    ) -> (String, Option<String>, Option<i64>, Option<String>, bool) {
        let id = dispatch_id.to_owned();
        self.daemon
            .query_ledger(move |sql| {
                Ok(sql.query_row(
                    "SELECT state, sandbox_proc_state, sandbox_exited_at_ms, failure_detail,
                            return_upload IS NOT NULL
                     FROM dispatch_worktrees WHERE dispatch_id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?)
            })
            .await
            .expect("row")
    }

    pub fn request(&self, dispatch_id: &str, fence: u64) -> v1::StartRemoteLaneRequest {
        let lease = self.daemon.mesh().clock().now_ms() + 600_000;
        v1::StartRemoteLaneRequest {
            meta: None,
            dispatch_id: dispatch_id.into(),
            lane_id: "lane-1".into(),
            repo_id: "repo1".into(),
            attempt_id: "a1".into(),
            staging_ref: format!("refs/akort/staging/{dispatch_id}/a1"),
            tip_sha: self.tip.clone(),
            owner_epoch: 1,
            dispatch_fence: fence,
            trust_profile: "trusted".into(),
            lease_expires_at: canon::timestamp_from_ms(lease as u64).ok(),
        }
    }

    pub fn renewal(&self, dispatch_id: &str, fence: u64) -> v1::RenewDispatchLeaseRequest {
        let lease = self.daemon.mesh().clock().now_ms() + 900_000;
        v1::RenewDispatchLeaseRequest {
            meta: None,
            dispatch_id: dispatch_id.into(),
            dispatch_fence: fence,
            lease_expires_at: canon::timestamp_from_ms(lease as u64).ok(),
        }
    }

    pub async fn row(&self, dispatch_id: &str) -> (String, String, Option<String>) {
        let id = dispatch_id.to_owned();
        self.daemon
            .query_ledger(move |sql| {
                Ok(sql.query_row(
                    "SELECT state, slot_id, sandbox_cgroup_path FROM dispatch_worktrees WHERE dispatch_id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .await
            .expect("row")
    }

    pub fn owner_marker(&self, slot_id: &str) -> PathBuf {
        let index = slot_id.split_once(':').expect("slot id").0;
        let work = std::fs::canonicalize(self.fx.0.join("work")).expect("work");
        work.join(format!("pools/repo1/trusted/pool-{index}.owner"))
    }

    pub async fn slot_released_at(&self, dispatch_id: &str) -> Option<i64> {
        let id = dispatch_id.to_owned();
        self.daemon
            .query_ledger(move |sql| {
                Ok(sql.query_row(
                    "SELECT slot_released_at_ms FROM dispatch_worktrees WHERE dispatch_id = ?1",
                    params![id],
                    |r| r.get(0),
                )?)
            })
            .await
            .expect("row")
    }
}

/// A staged `peer_receive` attempt `a1` bound to `(ORIGIN, repo1, epoch 1, fence)`, staged at `staged_at_ms`
/// under ORIGIN's pin key `[1; 32]`.
pub async fn stage_attempt(
    daemon: &Arc<DaemonCore>,
    dispatch_id: &str,
    tip: &str,
    fence: u64,
    staged_at_ms: i64,
) {
    let (id, tip) = (dispatch_id.to_owned(), tip.to_owned());
    let in_ref = super::bundle::dispatch_in_ref(dispatch_id);
    write(daemon, move |sql, _| {
        sql.execute(
            "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha,
               origin_env_id, repo_id, owner_epoch, dispatch_fence, ref_name, staged_at_ms, gc_due_at_ms,
               pin_ed25519)
             VALUES (?1, 'a1', 'peer_receive', 'staged', ?2, ?3, 'repo1', 1, ?4, ?5, ?6, ?6, ?7)",
            params![id, tip, ORIGIN, fence as i64, in_ref, staged_at_ms, [1u8; 32].to_vec()],
        )
        .map_err(internal)
    })
    .await
    .expect("staged");
}

pub async fn outbox_ack(
    daemon: &Arc<DaemonCore>,
    dispatch_id: &str,
    fence: u64,
) -> Option<v1::CancelAck> {
    use prost::Message;
    let id = cancel_ack_id(dispatch_id, fence);
    let bytes: Option<Vec<u8>> = daemon
        .query_ledger(move |sql| {
            Ok(sql
                .query_row(
                    "SELECT payload FROM peer_outbox WHERE message_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?)
        })
        .await
        .expect("outbox");
    let payload = v1::PeerPayload::decode(bytes?.as_slice()).expect("payload");
    match payload.kind {
        Some(v1::peer_payload::Kind::CancelAck(ack)) => Some(ack),
        other => panic!("expected a CancelAck, got {other:?}"),
    }
}

pub async fn scalar<T: rusqlite::types::FromSql + Send + 'static>(
    daemon: &Arc<DaemonCore>,
    query: &'static str,
) -> T {
    daemon
        .query_ledger(move |sql| Ok(sql.query_row(query, [], |r| r.get(0))?))
        .await
        .expect(query)
}

/// Waits on `progress` (taken before each read) until `d`'s row state satisfies `done`; bounded so a lost wake fails.
pub async fn until_state(lanes: &Lanes, dispatch_id: &str, done: impl Fn(&str) -> bool) -> String {
    let wait = async {
        let mut progress = lanes.lanes.progress();
        loop {
            let state = lanes.row(dispatch_id).await.0;
            if done(&state) {
                return state;
            }
            progress.changed().await.expect("progress");
        }
    };
    tokio::time::timeout(Duration::from_secs(60), wait)
        .await
        .unwrap_or_else(|_| panic!("{dispatch_id} never reached the expected state"))
}

/// Gives `d1` a resource lease and an attached command whose cgroup is gone without a recorded exit; returns that path.
pub async fn seed_ghost_command(lanes: &Lanes) -> PathBuf {
    lanes
        .daemon
        .host(|tx| {
            tx.put(v1::Lease {
                r#ref: Some(tx.make_ref("leases", "lease-d1", 1)),
                environment_id: tx.env.to_owned(),
                resource_key: "build".into(),
                slots: 1,
                holder_id: "d1".into(),
                fence: 1,
                acquired_at: None,
                revoking: false,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("a resource lease the origin still holds");
    let ghost = CgroupRoot::ensure()
        .expect("delegated cgroup v2")
        .runs
        .join("run-cmd-ghost-b2");
    let (ghost_path, boot_id) = (
        ghost.to_string_lossy().into_owned(),
        lanes.daemon.mesh().clock().boot_id(),
    );
    write(&lanes.daemon, move |sql, _| {
        sql.execute(
            "INSERT INTO remote_commands (command_id, mission_id, lane_id, peer_env_id, owner_epoch,
               dispatch_fence, lease_id, lease_fence, state, updated_cursor, dispatch_id, slot_claim,
               sandbox_cgroup_path, sandbox_shim_pid, sandbox_start_identity, sandbox_boot_id, sandbox_proc_state)
             VALUES ('c-ghost', '', 'lane-1', ?1, 1, 1, 'lease-d1', 1, 'running', 0, 'd1', '',
               ?2, 1, 'gone', ?3, 'running')",
            params![ORIGIN, ghost_path, boot_id],
        )
        .map_err(internal)
    })
    .await
    .expect("an attached command whose cgroup vanished without a recorded exit");
    ghost
}
