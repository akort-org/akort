use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::storage::LATEST_SCHEMA_VERSION;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::at;
use akort_daemon_updater::updater::manifest::{
    KNOWN_TARGETS, ReleaseManifest, TargetArtifact, canonical_unsigned_bytes,
};
use akort_proto::v1;
use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use ed25519_dalek::{Signer, SigningKey};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::Notify;

pub(super) const CURRENT_SCHEMA_VERSION: u32 = {
    assert!(LATEST_SCHEMA_VERSION >= 1);
    assert!(LATEST_SCHEMA_VERSION <= u32::MAX as i64);
    LATEST_SCHEMA_VERSION as u32
};

pub(super) struct TempDir(PathBuf);

impl TempDir {
    pub(super) fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "akort-updater-stage-{label}-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(super) fn open_daemon(dir: &TempDir) -> Arc<AkortDaemon> {
    AkortDaemon::open(DaemonConfig::new(&dir.0).with_clock(Arc::new(ManualClock::new(at(12, 0)))))
        .expect("open daemon")
}

pub(super) fn open_seeded_daemon(dir: &TempDir) -> Arc<AkortDaemon> {
    AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_atlas_seed()
            .with_clock(Arc::new(ManualClock::new(at(12, 0)))),
    )
    .expect("open seeded daemon")
}

pub(super) fn cmd_meta(actor: &Actor, env_id: &str) -> Option<v1::CommandMeta> {
    cmd_meta_rev(actor, env_id, 0)
}

pub(super) fn cmd_meta_rev(
    actor: &Actor,
    env_id: &str,
    expected_revision: u64,
) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(v1::Target {
            environment_id: env_id.to_owned(),
            ..Default::default()
        }),
        expected_revision,
        device_id: actor.device.clone(),
    })
}

pub(super) fn test_keypair(seed_byte: u8) -> (SigningKey, String) {
    let signing = SigningKey::from_bytes(&[seed_byte; 32]);
    let pub_b64 = URL_SAFE_NO_PAD.encode(signing.verifying_key().as_bytes());
    (signing, pub_b64)
}

pub(super) fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub(super) fn build_signed_manifest(
    signing_key: &SigningKey,
    version: &str,
    min_schema_version: u32,
    artifact_url: &str,
    artifact_sha256: &str,
    artifact_size: u64,
) -> Vec<u8> {
    let mut targets = BTreeMap::new();
    for target in KNOWN_TARGETS {
        targets.insert(
            (*target).to_owned(),
            TargetArtifact {
                url: artifact_url.to_owned(),
                sha256: artifact_sha256.to_owned(),
                size_bytes: artifact_size,
            },
        );
    }
    let mut manifest = ReleaseManifest {
        version: version.to_owned(),
        source_sha: "c".repeat(40),
        min_schema_version,
        targets,
        changelog: format!("Release {version} — verified ✓"),
        ed25519_sig: None,
    };
    let canonical = canonical_unsigned_bytes(&manifest).expect("canonical unsigned bytes");
    let sig = signing_key.sign(&canonical);
    manifest.ed25519_sig = Some(URL_SAFE_NO_PAD.encode(sig.to_bytes()));
    serde_json::to_vec(&manifest).expect("serialize signed manifest")
}

#[derive(Clone)]
pub(super) enum ArtifactBehavior {
    Full(Vec<u8>),
    /// First request sends `first_chunk_len` bytes then drops the connection;
    /// subsequent requests honor `Range: bytes=start-`.
    TruncateOnceThenResume {
        full: Vec<u8>,
        first_chunk_len: usize,
    },
    /// Streams chunked bytes without Content-Length that exceed the declared size.
    StreamOversized {
        payload: Vec<u8>,
    },
    /// Declares an oversized Content-Length header; body tracks whether it was ever polled.
    OversizedContentLength {
        advertised_len: usize,
        body_polled: Arc<AtomicUsize>,
    },
    /// Sends first half, signals `started`, waits on `release`, then sends remainder.
    GatedStream {
        full: Vec<u8>,
        started: Arc<Notify>,
        release: Arc<Notify>,
    },
    /// Redirects to an arbitrary target URL.
    Redirect(String),
}

pub(super) struct MockUpdateServerState {
    pub(super) manifest_bytes: Mutex<Vec<u8>>,
    pub(super) artifact_behavior: Mutex<ArtifactBehavior>,
    pub(super) manifest_hits: AtomicUsize,
    pub(super) artifact_hits: AtomicUsize,
    pub(super) range_headers: Mutex<Vec<String>>,
}

pub(super) struct MockUpdateServer {
    pub(super) base_url: String,
    pub(super) state: Arc<MockUpdateServerState>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockUpdateServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub(super) async fn start_mock_server(
    manifest_bytes: Vec<u8>,
    artifact_behavior: ArtifactBehavior,
) -> MockUpdateServer {
    let state = Arc::new(MockUpdateServerState {
        manifest_bytes: Mutex::new(manifest_bytes),
        artifact_behavior: Mutex::new(artifact_behavior),
        manifest_hits: AtomicUsize::new(0),
        artifact_hits: AtomicUsize::new(0),
        range_headers: Mutex::new(Vec::new()),
    });

    async fn serve_manifest(State(state): State<Arc<MockUpdateServerState>>) -> Response {
        state.manifest_hits.fetch_add(1, Ordering::SeqCst);
        let bytes = state.manifest_bytes.lock().clone();
        Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(bytes))
            .expect("manifest response")
    }

    async fn serve_artifact(
        State(state): State<Arc<MockUpdateServerState>>,
        headers: HeaderMap,
    ) -> Response {
        let hit = state.artifact_hits.fetch_add(1, Ordering::SeqCst);
        if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
            state.range_headers.lock().push(range.to_owned());
        }
        let behavior = state.artifact_behavior.lock().clone();
        match behavior {
            ArtifactBehavior::Full(bytes) => Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_LENGTH, bytes.len())
                .body(Body::from(bytes))
                .expect("full response"),
            ArtifactBehavior::TruncateOnceThenResume {
                full,
                first_chunk_len,
            } => {
                if hit == 0 {
                    let prefix = Bytes::copy_from_slice(&full[..first_chunk_len]);
                    let stream = tokio_stream::iter(vec![Ok::<Bytes, std::io::Error>(prefix)]);
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(Body::from_stream(stream))
                        .expect("truncated response")
                } else {
                    let start = headers
                        .get(header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.strip_prefix("bytes="))
                        .and_then(|s| s.strip_suffix('-'))
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0);
                    let slice = full[start..].to_vec();
                    let end = full.len() - 1;
                    Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(
                            header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{}", full.len()),
                        )
                        .header(header::CONTENT_LENGTH, slice.len())
                        .body(Body::from(slice))
                        .expect("partial response")
                }
            }
            ArtifactBehavior::StreamOversized { payload } => {
                let chunks: Vec<Result<Bytes, std::io::Error>> = payload
                    .chunks(1024)
                    .map(|c| Ok(Bytes::copy_from_slice(c)))
                    .collect();
                Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::from_stream(tokio_stream::iter(chunks)))
                    .expect("oversized stream response")
            }
            ArtifactBehavior::OversizedContentLength {
                advertised_len,
                body_polled,
            } => {
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
                tokio::spawn(async move {
                    // Only fires if client actually reads the body despite oversized Content-Length.
                    if tx.send(Ok(Bytes::from(vec![0u8; 64]))).await.is_ok() {
                        body_polled.fetch_add(1, Ordering::SeqCst);
                    }
                });
                let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_LENGTH, advertised_len)
                    .body(Body::from_stream(stream))
                    .expect("oversized content-length response")
            }
            ArtifactBehavior::GatedStream {
                full,
                started,
                release,
            } => {
                let split = full.len() / 2;
                let first = Bytes::copy_from_slice(&full[..split]);
                let second = Bytes::copy_from_slice(&full[split..]);
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(2);
                tokio::spawn(async move {
                    if tx.send(Ok(first)).await.is_err() {
                        return;
                    }
                    started.notify_waiters();
                    release.notified().await;
                    let _ = tx.send(Ok(second)).await;
                });
                let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_LENGTH, full.len())
                    .body(Body::from_stream(stream))
                    .expect("gated stream response")
            }
            ArtifactBehavior::Redirect(location) => Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, location)
                .body(Body::empty())
                .expect("redirect response"),
        }
    }

    let app = Router::new()
        .route("/release-manifest.json", get(serve_manifest))
        .route("/akort-release.tar.gz", get(serve_artifact))
        .with_state(state.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock update server");
    let addr = listener.local_addr().expect("mock addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    MockUpdateServer {
        base_url: format!("http://127.0.0.1:{}", addr.port()),
        state,
        handle,
    }
}

impl MockUpdateServer {
    pub(super) fn manifest_url(&self) -> String {
        format!("{}/release-manifest.json", self.base_url)
    }
}

/// A server that offers `version`, signed with `signing_key`.
pub(super) async fn start_release(signing_key: &SigningKey, version: &str) -> MockUpdateServer {
    let payload = format!("release {version}").into_bytes();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        signing_key,
        version,
        CURRENT_SCHEMA_VERSION,
        &format!("{}/akort-release.tar.gz", server.base_url),
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    server
}

/// Checks `release` and downloads `version` by hand.
pub(super) async fn check_and_stage(
    daemon: &AkortDaemon,
    owner: &Actor,
    release: &MockUpdateServer,
    version: &str,
) {
    disable_auto_stage(daemon, owner).await;
    let check = v1::CheckForUpdateRequest {
        meta: cmd_meta(owner, daemon.environment_id()),
        manifest_url: Some(release.manifest_url()),
    };
    let checked = daemon.submit(owner, check).await.expect("check");
    assert_eq!(checked.phase, Some(v1::ReceiptPhase::Completed as i32));
    let download = v1::StageUpdateRequest {
        meta: cmd_meta(owner, daemon.environment_id()),
        version: version.into(),
    };
    let staged = daemon.submit(owner, download).await.expect("download");
    assert_eq!(staged.phase, Some(v1::ReceiptPhase::Completed as i32));
}

pub(super) fn assert_refused(receipt: v1::Receipt, reason: &str) {
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let issue = receipt.issue.expect("an issue");
    assert_eq!(issue.code, Some(v1::IssueCode::GateBlocked as i32));
    assert_eq!(issue.provider.expect("a reason").reason_code, reason);
}

pub(super) async fn disable_auto_stage(daemon: &AkortDaemon, owner: &Actor) -> u64 {
    let receipt = daemon
        .submit(
            owner,
            v1::SetUpdatePolicyRequest {
                meta: cmd_meta(owner, daemon.environment_id()),
                policy: Some(v1::UpdatePolicy {
                    auto_check: true,
                    auto_stage: false,
                    channel: Some(v1::UpdateChannel::Stable as i32),
                    drain_grace_secs: 60,
                    manifest_url: None,
                }),
            },
        )
        .await
        .expect("disable auto_stage");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    receipt.revision
}
