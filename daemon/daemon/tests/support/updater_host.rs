//! A daemon with its own release server, whose downloads a test can hold, fail and count.
#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::event_scope::{EventScope, UPDATE_STATUS_KIND};
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::storage::{CommitBatch, DATABASE_FILE, LATEST_SCHEMA_VERSION};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::at;
use akort_daemon_runtime::internal;
use akort_daemon_updater::updater::control::{
    PersistedUpdateState, StageAttempt, UpdaterOverrideGuard, UpdaterRuntimeOverrides,
    install_runtime_overrides, read_persisted_state, read_stage_attempt, wait_for_active_stage,
    wait_for_post_commit, write_persisted_state,
};
use akort_daemon_updater::updater::manifest::{
    KNOWN_TARGETS, ReleaseManifest, TargetArtifact, canonical_unsigned_bytes,
};
use akort_daemon_updater::updater::stage::verify_staged_update;
use akort_proto::v1;
use akort_proto::v1::event::Change;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer, SigningKey};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, watch};

/// The limit of every wait in these tests.
pub const LIMIT: Duration = Duration::from_secs(20);

pub async fn within<T>(what: &str, wait: impl Future<Output = T>) -> T {
    match tokio::time::timeout(LIMIT, wait).await {
        Ok(value) => value,
        Err(_) => panic!("{what}: not within {LIMIT:?}"),
    }
}

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        let name = format!("akort-updater-{label}-{}", uuid::Uuid::now_v7());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One published candidate; `name` tells candidates of the same version apart.
#[derive(Clone)]
pub struct Release {
    pub name: &'static str,
    pub version: &'static str,
    pub source_sha: String,
    pub payload: Vec<u8>,
}

impl Release {
    pub fn new(name: &'static str, version: &'static str) -> Self {
        Self {
            name,
            version,
            source_sha: "c".repeat(40),
            payload: format!("payload of release {name:>8}").into_bytes(),
        }
    }

    pub fn sha256(&self) -> String {
        hex::encode(Sha256::digest(&self.payload))
    }
}

/// How the server answers a download.
#[derive(Clone)]
pub enum Serve {
    Full,
    Refuse,
    /// Sends one half, and the other once the switch is on.
    HalfUntil(watch::Receiver<bool>),
    /// Sends one half, and hangs up once the switch is on.
    HalfThenHangUp(watch::Receiver<bool>),
}

#[derive(Default)]
struct Published {
    manifests: HashMap<String, Vec<u8>>,
    artifacts: HashMap<String, (Vec<u8>, Serve)>,
    downloads: HashMap<String, watch::Sender<usize>>,
    /// Where the last download of each path began.
    offsets: HashMap<String, usize>,
}

pub struct ReleaseServer {
    base: String,
    signing: SigningKey,
    published: Arc<Mutex<Published>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ReleaseServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ReleaseServer {
    pub async fn start() -> Self {
        let published = Arc::new(Mutex::new(Published::default()));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the release server");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let served = Arc::clone(&published);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                // Longer than any wait of a test; a test that gave up leaves no connection behind.
                tokio::spawn(tokio::time::timeout(
                    3 * LIMIT,
                    answer(stream, Arc::clone(&served)),
                ));
            }
        });
        Self {
            base,
            signing: SigningKey::from_bytes(&[42; 32]),
            published,
            task,
        }
    }

    pub fn public_key(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.signing.verifying_key().as_bytes())
    }

    pub fn publish(&self, release: &Release, serve: Serve) {
        let artifact = TargetArtifact {
            url: format!("{}/{}/artifact", self.base, release.name),
            sha256: release.sha256(),
            size_bytes: release.payload.len() as u64,
        };
        let targets: BTreeMap<_, _> = KNOWN_TARGETS
            .iter()
            .map(|target| ((*target).to_owned(), artifact.clone()))
            .collect();
        let mut manifest = ReleaseManifest {
            version: release.version.to_owned(),
            source_sha: release.source_sha.clone(),
            min_schema_version: LATEST_SCHEMA_VERSION as u32,
            targets,
            changelog: String::new(),
            ed25519_sig: None,
        };
        let unsigned = canonical_unsigned_bytes(&manifest).expect("canonical manifest");
        let signature = self.signing.sign(&unsigned).to_bytes();
        manifest.ed25519_sig = Some(URL_SAFE_NO_PAD.encode(signature));
        let mut published = self.published.lock();
        published.manifests.insert(
            format!("/{}/manifest", release.name),
            serde_json::to_vec(&manifest).expect("manifest json"),
        );
        published.artifacts.insert(
            format!("/{}/artifact", release.name),
            (release.payload.clone(), serve),
        );
    }

    fn hits(&self, name: &str) -> watch::Receiver<usize> {
        let mut published = self.published.lock();
        let path = format!("/{name}/artifact");
        published.downloads.entry(path).or_default().subscribe()
    }

    /// How many downloads of `name` the server was asked for.
    pub fn downloads(&self, name: &str) -> usize {
        *self.hits(name).borrow()
    }

    /// The first byte the last download of `name` asked for; more than 0 when it resumed a half.
    pub fn last_offset(&self, name: &str) -> usize {
        self.published.lock().offsets[&format!("/{name}/artifact")]
    }

    pub async fn downloads_reach(&self, name: &str, count: usize) {
        let mut hits = self.hits(name);
        within("a download request", hits.wait_for(|hits| *hits >= count))
            .await
            .expect("the server runs");
    }

    pub fn manifest_url(&self, name: &str) -> String {
        format!("{}/{name}/manifest", self.base)
    }
}

/// Answers the one request of a connection; a client that hangs up ends it.
async fn answer(mut stream: TcpStream, published: Arc<Mutex<Published>>) -> std::io::Result<()> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await?);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
    let range = head
        .lines()
        .find_map(|line| line.strip_prefix("range: bytes="));
    let offset: usize = range.map_or(0, |range| {
        range.trim_end_matches('-').parse().expect("an open range")
    });
    let (status, bytes, serve) = {
        let mut published = published.lock();
        let manifest = published.manifests.get(&path).cloned();
        match (manifest, published.artifacts.get(&path).cloned()) {
            (Some(manifest), _) => ("200 OK", manifest, Serve::Full),
            (None, Some((bytes, serve))) => {
                published.offsets.insert(path.clone(), offset);
                let hits = published.downloads.entry(path).or_default();
                hits.send_modify(|hits| *hits += 1);
                match serve {
                    Serve::Refuse => ("500 Internal Server Error", Vec::new(), Serve::Full),
                    serve if offset > 0 => ("206 Partial Content", bytes, serve),
                    serve => ("200 OK", bytes, serve),
                }
            }
            (None, None) => ("404 Not Found", Vec::new(), Serve::Full),
        }
    };
    let total = bytes.len();
    let bytes = if status.starts_with("206") {
        &bytes[offset..]
    } else {
        &bytes[..]
    };
    let size = bytes.len();
    let last = total.saturating_sub(1);
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {size}\r\ncontent-range: bytes {offset}-{last}/{total}\r\nconnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).await?;
    let (first, second) = bytes.split_at(size / 2);
    stream.write_all(first).await?;
    stream.flush().await?;
    if let Serve::HalfUntil(mut open) | Serve::HalfThenHangUp(mut open) = serve.clone() {
        let opened = open.wait_for(|open| *open).await.is_ok();
        if !opened || matches!(serve, Serve::HalfThenHangUp(_)) {
            return Ok(());
        }
    }
    stream.write_all(second).await?;
    stream.shutdown().await
}

pub fn open_daemon(state_dir: &Path) -> Arc<AkortDaemon> {
    let clock = Arc::new(ManualClock::new(at(12, 0)));
    AkortDaemon::open(DaemonConfig::new(state_dir).with_clock(clock)).expect("open daemon")
}

/// Journal rows as `(kind, version)`, oldest first.
pub fn rows_of(daemon: &AkortDaemon) -> Vec<(v1::ActivityKind, String)> {
    daemon.read(|state| {
        let rows = state.tables.activity.values();
        rows.map(|row| {
            let kind = v1::ActivityKind::try_from(row.kind.expect("kind")).expect("known kind");
            assert_eq!(row.audience, Some(v1::ActivityAudience::Owner as i32));
            assert_eq!(row.count, 1, "{row:?}");
            (kind, row.subject_title.clone())
        })
        .collect()
    })
}

pub fn failed(version: &str) -> (v1::ActivityKind, String) {
    (v1::ActivityKind::UpdateFailed, version.to_owned())
}

pub async fn seed(daemon: &AkortDaemon, state: PersistedUpdateState) {
    let seeded = daemon.host(move |tx| write_persisted_state(tx.sql, &state));
    seeded.await.expect("host").expect("seed");
}

pub struct Host {
    pub daemon: Arc<AkortDaemon>,
    pub server: ReleaseServer,
    overrides: Option<UpdaterOverrideGuard>,
    pub dir: TempDir,
}

impl Host {
    pub async fn open(label: &str) -> Self {
        Self::open_with(label, UpdaterRuntimeOverrides::default()).await
    }

    pub async fn open_with(label: &str, overrides: UpdaterRuntimeOverrides) -> Self {
        let dir = TempDir::new(label);
        let mut host = Self {
            daemon: open_daemon(&dir.0),
            server: ReleaseServer::start().await,
            overrides: None,
            dir,
        };
        host.set_overrides(overrides);
        host
    }

    /// Replaces the overrides; the key, version and loopback access are always those of this host.
    pub fn set_overrides(&mut self, overrides: UpdaterRuntimeOverrides) {
        self.overrides = None;
        let overrides = UpdaterRuntimeOverrides {
            public_key_b64url: Some(self.server.public_key()),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..overrides
        };
        self.overrides = Some(install_runtime_overrides(&self.dir.0, overrides));
    }

    pub fn restart(&mut self) {
        self.daemon.shutdown();
        self.daemon = open_daemon(&self.dir.0);
    }

    pub fn db(&self) -> PathBuf {
        self.dir.0.join(DATABASE_FILE)
    }

    pub fn meta(&self) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: self.daemon.environment_id().to_owned(),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: Actor::owner().device,
        })
    }

    pub fn check_request(&self, name: &str) -> v1::CheckForUpdateRequest {
        v1::CheckForUpdateRequest {
            meta: self.meta(),
            manifest_url: Some(self.server.manifest_url(name)),
        }
    }

    pub async fn check(&self, name: &str) {
        let request = self.check_request(name);
        accepted(self.daemon.submit(&Actor::owner(), request)).await;
    }

    pub async fn set_auto_stage(&self, auto_stage: bool) {
        let request = v1::SetUpdatePolicyRequest {
            meta: self.meta(),
            policy: Some(v1::UpdatePolicy {
                auto_check: true,
                auto_stage,
                channel: Some(v1::UpdateChannel::Stable as i32),
                drain_grace_secs: 60,
                manifest_url: None,
            }),
        };
        accepted(self.daemon.submit(&Actor::owner(), request)).await;
    }

    pub fn stage_request(&self, version: &str) -> v1::StageUpdateRequest {
        v1::StageUpdateRequest {
            meta: self.meta(),
            version: version.into(),
        }
    }

    pub async fn stage(&self, version: &str) {
        let request = self.stage_request(version);
        accepted(self.daemon.submit(&Actor::owner(), request)).await;
    }

    pub fn apply_request(
        &self,
        version: &str,
        target: v1::UpdateApplyTarget,
    ) -> v1::ApplyUpdateRequest {
        v1::ApplyUpdateRequest {
            meta: self.meta(),
            version: version.into(),
            apply_target: Some(target as i32),
            drain_mode: None,
            grace_secs: None,
        }
    }

    /// Installs `version` on the desktop and returns the update id.
    pub async fn apply(&self, version: &str) -> String {
        let request = self.apply_request(version, v1::UpdateApplyTarget::DesktopOnly);
        let receipt = accepted(self.daemon.submit(&Actor::owner(), request)).await;
        receipt.result.expect("update ref").id
    }

    pub async fn cancel(&self, version: Option<&str>) {
        let request = v1::CancelUpdateRequest {
            meta: self.meta(),
            version: version.map(str::to_owned),
        };
        accepted(self.daemon.submit(&Actor::owner(), request)).await;
    }

    pub async fn state(&self) -> PersistedUpdateState {
        let read = internal::read_sql(&self.daemon, read_persisted_state);
        within("the saved state", read).await.expect("state")
    }

    pub async fn status(&self) -> v1::UpdateStatus {
        let owner = Actor::owner();
        let read = self
            .daemon
            .read_update_status(&owner, v1::GetUpdateStatusRequest::default());
        within("the update status", read).await.expect("status")
    }

    /// The saved attempt, if a background download is under way.
    pub async fn attempt(&self) -> Option<StageAttempt> {
        let read = internal::read_sql(&self.daemon, read_stage_attempt);
        within("the saved attempt", read).await.expect("attempt")
    }

    /// Waits until no download is left, neither running nor waiting.
    pub async fn settled(&self) {
        within("every download to end", wait_for_active_stage(&self.dir.0)).await;
    }

    /// Waits until every cleanup and publication after a commit is done; downloads may go on.
    pub async fn cleaned_up(&self) {
        within("post-commit work", wait_for_post_commit(&self.dir.0)).await;
    }

    /// Waits until a commit leaves the saved state in `phase`.
    pub async fn until_phase(&self, phase: v1::UpdatePhase) {
        let mut commits = internal::commits(&self.daemon);
        let reached = async {
            while self.phase().await != phase {
                commits.recv().await.expect("the daemon runs");
            }
        };
        within(phase.as_str_name(), reached).await;
    }

    pub fn spawn_check(&self, name: &str) -> Submitted {
        let (daemon, request) = (Arc::clone(&self.daemon), self.check_request(name));
        tokio::spawn(async move { daemon.submit(&Actor::owner(), request).await })
    }

    pub fn spawn_stage(&self, version: &str) -> Submitted {
        let (daemon, request) = (Arc::clone(&self.daemon), self.stage_request(version));
        tokio::spawn(async move { daemon.submit(&Actor::owner(), request).await })
    }

    /// Like [`Self::spawn_stage`], for a state the caller has seen.
    pub fn spawn_stage_at(&self, version: &str, revision: u64) -> Submitted {
        let mut request = self.stage_request(version);
        request.meta.as_mut().expect("meta").expected_revision = revision;
        let daemon = Arc::clone(&self.daemon);
        tokio::spawn(async move { daemon.submit(&Actor::owner(), request).await })
    }

    /// Runs `batch` in a transaction of its own.
    pub async fn sql(&self, batch: &'static str) {
        let run = self.daemon.host(move |tx| {
            tx.sql.execute_batch(batch).expect("sql");
            Ok(())
        });
        within("sql", run).await.expect("host").expect("accepted");
    }

    pub fn spawn_apply(&self, version: &str) -> Submitted {
        let target = v1::UpdateApplyTarget::DesktopOnly;
        let (daemon, request) = (
            Arc::clone(&self.daemon),
            self.apply_request(version, target),
        );
        tokio::spawn(async move { daemon.submit(&Actor::owner(), request).await })
    }

    pub fn version_dir(&self, version: &str) -> PathBuf {
        self.dir.0.join("updates").join(version)
    }

    /// Asserts that the files in place are exactly those of `release`.
    pub async fn assert_files_of(&self, release: &Release) {
        let size = release.payload.len() as u64;
        let sha256 = release.sha256();
        let verified = verify_staged_update(&self.dir.0, release.version, &sha256, size);
        let staged = within("a verification", verified).await.expect("verified");
        assert_eq!(staged.source_sha, release.source_sha);
        let artifact = std::fs::read(staged.artifact_path).expect("artifact");
        assert_eq!(artifact, release.payload);
    }

    pub async fn phase(&self) -> v1::UpdatePhase {
        phase_of(&self.state().await)
    }

    pub fn rows(&self) -> Vec<(v1::ActivityKind, String)> {
        rows_of(&self.daemon)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

pub fn phase_of(state: &PersistedUpdateState) -> v1::UpdatePhase {
    v1::UpdatePhase::try_from(state.phase).expect("known phase")
}

pub type Submitted = tokio::task::JoinHandle<Result<v1::Receipt, tonic::Status>>;

/// The receipt of a spawned command that must be accepted.
pub async fn joined(submitted: Submitted) -> v1::Receipt {
    accepted(async { submitted.await.expect("no panic") }).await
}

/// The issue of a spawned command that must be refused.
pub async fn refused(submitted: Submitted) -> v1::Issue {
    let receipt = within("a command", submitted)
        .await
        .expect("no panic")
        .expect("receipt");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Rejected as i32));
    receipt.issue.expect("an issue")
}

/// The receipt of a command that must be accepted within [`LIMIT`].
pub async fn accepted(
    submit: impl Future<Output = Result<v1::Receipt, tonic::Status>>,
) -> v1::Receipt {
    let receipt = within("a command", submit).await.expect("receipt");
    let phase = receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok());
    assert!(
        matches!(
            phase,
            Some(v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed)
        ),
        "refused: {receipt:?}"
    );
    receipt
}

/// The scopes of the update status signals committed since the last call.
pub fn signals(commits: &mut broadcast::Receiver<Arc<CommitBatch>>) -> Vec<EventScope> {
    let mut scopes = Vec::new();
    while let Ok(batch) = commits.try_recv() {
        for (_, event, scope) in &batch.events {
            if let Some(Change::Invalidated(changed)) = &event.change
                && changed.kind == UPDATE_STATUS_KIND
            {
                scopes.push(scope.clone());
            }
        }
    }
    scopes
}
