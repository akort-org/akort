// SPDX-License-Identifier: AGPL-3.0-only
//! Integration tests for signed release manifest verification, resumable artifact staging,
//! post-commit intent dispatch, signed desktop handoff claims, and Owner-only `UpdateService` controls.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use akort_daemon::clock::ManualClock;
use akort_daemon::daemon::{Actor, AkortDaemon, DaemonConfig};
use akort_daemon::error::DaemonError;
use akort_daemon::fixture::{at, ids};
use akort_daemon::storage::LATEST_SCHEMA_VERSION;
use akort_daemon::updater;
use akort_daemon::updater::control::{
    DESKTOP_HANDOFF_CLAIM_PREFIX, DESKTOP_HANDOFF_CONSUMED_FILE, DESKTOP_HANDOFF_FAILED_FILE,
    DESKTOP_HANDOFF_FILE, DESKTOP_HANDOFF_LOCK_FILE, DesktopHandoffRecord,
    DesktopHandoffVerifyOptions, UpdaterOverrideGuard, UpdaterRuntimeOverrides,
    claim_desktop_handoff, claim_desktop_handoff_with, complete_desktop_handoff_if_installed,
    dispatch_pending_activation, install_runtime_overrides, read_desktop_handoff,
    settle_desktop_handoff, settle_desktop_handoff_failed, wait_for_active_stage,
    wait_for_post_commit,
};
use akort_daemon::updater::manifest::{
    KNOWN_TARGETS, MAX_ARTIFACT_SIZE_BYTES, ManifestVerifyOptions, ReleaseManifest, TargetArtifact,
    canonical_unsigned_bytes, current_target, verify_manifest_with,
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

const CURRENT_SCHEMA_VERSION: u32 = {
    assert!(LATEST_SCHEMA_VERSION >= 2);
    assert!(LATEST_SCHEMA_VERSION <= u32::MAX as i64);
    LATEST_SCHEMA_VERSION as u32
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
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

fn open_daemon(dir: &TempDir) -> Arc<AkortDaemon> {
    AkortDaemon::open(DaemonConfig::new(&dir.0).with_clock(Arc::new(ManualClock::new(at(12, 0)))))
        .expect("open daemon")
}

fn open_seeded_daemon(dir: &TempDir) -> Arc<AkortDaemon> {
    AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_atlas_seed()
            .with_clock(Arc::new(ManualClock::new(at(12, 0)))),
    )
    .expect("open seeded daemon")
}

fn cmd_meta(actor: &Actor, env_id: &str) -> Option<v1::CommandMeta> {
    cmd_meta_rev(actor, env_id, 0)
}

fn cmd_meta_rev(actor: &Actor, env_id: &str, expected_revision: u64) -> Option<v1::CommandMeta> {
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

fn test_keypair(seed_byte: u8) -> (SigningKey, String) {
    let signing = SigningKey::from_bytes(&[seed_byte; 32]);
    let pub_b64 = URL_SAFE_NO_PAD.encode(signing.verifying_key().as_bytes());
    (signing, pub_b64)
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn build_signed_manifest(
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
enum ArtifactBehavior {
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

struct MockUpdateServerState {
    manifest_bytes: Mutex<Vec<u8>>,
    artifact_behavior: Mutex<ArtifactBehavior>,
    manifest_hits: AtomicUsize,
    artifact_hits: AtomicUsize,
    range_headers: Mutex<Vec<String>>,
}

struct MockUpdateServer {
    base_url: String,
    state: Arc<MockUpdateServerState>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockUpdateServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_mock_server(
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

async fn disable_auto_stage(daemon: &AkortDaemon, owner: &Actor) -> u64 {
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

#[tokio::test]
async fn updater_rpcs_are_no_longer_pending_and_owner_status_succeeds() {
    assert!(
        updater::PENDING_RPCS.is_empty(),
        "updater::PENDING_RPCS must be empty once w4c-updater-download lands, got {:?}",
        updater::PENDING_RPCS
    );
    let dir = TempDir::new("status");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let status = daemon
        .read_update_status(
            &owner,
            v1::GetUpdateStatusRequest {
                target: Some(v1::Target {
                    environment_id: daemon.environment_id().to_owned(),
                    ..Default::default()
                }),
            },
        )
        .await
        .expect("owner GetUpdateStatus must succeed");
    assert_eq!(status.current_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    daemon.shutdown();
}

#[test]
fn empty_release_key_fails_closed_not_unsupported() {
    let opts = ManifestVerifyOptions {
        public_key_b64url: "",
        current_version: "1.0.0",
        current_schema_version: 1,
        target: current_target().expect("host target"),
        allow_http_loopback: false,
        allow_same_version: false,
        max_artifact_bytes: MAX_ARTIFACT_SIZE_BYTES,
    };
    let err = verify_manifest_with(b"{}", &opts).expect_err("empty verifying key must fail closed");
    assert!(
        matches!(err, DaemonError::QuarantineRejected(_)),
        "expected fail-closed quarantine error, got {err:?}"
    );
}

#[tokio::test]
async fn set_update_policy_round_trips_through_status() {
    let dir = TempDir::new("policy");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let receipt = daemon
        .submit(
            &owner,
            v1::SetUpdatePolicyRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                policy: Some(v1::UpdatePolicy {
                    auto_check: true,
                    auto_stage: false,
                    channel: Some(v1::UpdateChannel::Beta as i32),
                    drain_grace_secs: 45,
                    manifest_url: Some(
                        "https://releases.akort.dev/beta/release-manifest.json".into(),
                    ),
                }),
            },
        )
        .await
        .expect("SetUpdatePolicy submit");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("GetUpdateStatus after policy update");
    let policy = status.policy.expect("policy present");
    assert!(policy.auto_check);
    assert!(!policy.auto_stage);
    assert_eq!(policy.channel, Some(v1::UpdateChannel::Beta as i32));
    assert_eq!(policy.drain_grace_secs, 45);
    assert_eq!(
        policy.manifest_url.as_deref(),
        Some("https://releases.akort.dev/beta/release-manifest.json")
    );
    daemon.shutdown();
}

#[tokio::test]
async fn tampered_signature_and_wrong_key_are_rejected_end_to_end() {
    let dir = TempDir::new("tampered-sig");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(11);
    let (other_key, _) = test_keypair(22);

    let payload = b"genuine akort release archive bytes".to_vec();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64.clone()),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );

    // 1) Tamper a signed field after signing.
    let valid_raw = build_signed_manifest(
        &signing_key,
        "1.1.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let mut tampered: serde_json::Value = serde_json::from_slice(&valid_raw).expect("json");
    tampered["version"] = serde_json::Value::String("1.1.1".into());
    *server.state.manifest_bytes.lock() = serde_json::to_vec(&tampered).expect("encode");

    let receipt = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("tampered manifest receipt");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        receipt.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert!(status.available.is_none());
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("signature")),
        "expected signature error, got {:?}",
        status.last_error
    );

    // 2) Signed by an untrusted key.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &other_key,
        "1.1.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let wrong_key_receipt = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("wrong key receipt");
    assert_eq!(
        wrong_key_receipt.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    assert_eq!(server.state.artifact_hits.load(Ordering::SeqCst), 0);

    // 3) Non-HTTPS artifact URL is rejected under production URL policy.
    let prod_opts = ManifestVerifyOptions {
        public_key_b64url: &pub_b64,
        current_version: "1.0.0",
        current_schema_version: CURRENT_SCHEMA_VERSION,
        target: current_target().expect("host target"),
        allow_http_loopback: false,
        allow_same_version: false,
        max_artifact_bytes: MAX_ARTIFACT_SIZE_BYTES,
    };
    let err = verify_manifest_with(&valid_raw, &prod_opts)
        .expect_err("http URL must be rejected without explicit test override");
    assert!(matches!(err, DaemonError::QuarantineRejected(_)));

    daemon.shutdown();
}

#[tokio::test]
async fn downgrade_and_schema_below_current_are_rejected() {
    let dir = TempDir::new("downgrade-schema");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(33);

    let payload = b"archive".to_vec();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.5.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );

    // 1) Downgrade: 1.4.9 < 1.5.0.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.4.9",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let downgrade = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("downgrade receipt");
    assert_eq!(downgrade.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        downgrade.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("downgrade")),
        "expected downgrade error, got {:?}",
        status.last_error
    );

    // 2) Pre-release downgrade: 1.5.0-rc.2 < 1.5.0.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.0-rc.2",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let pre_downgrade = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("prerelease downgrade receipt");
    assert_eq!(pre_downgrade.phase, Some(v1::ReceiptPhase::Rejected as i32));

    // 3) Schema below current live SQLite migration version.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.6.0",
        CURRENT_SCHEMA_VERSION - 1,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let bad_schema = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("schema mismatch receipt");
    assert_eq!(bad_schema.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("min_schema_version")),
        "expected schema error, got {:?}",
        status.last_error
    );

    daemon.shutdown();
}

#[tokio::test]
async fn wrong_digest_is_rejected_and_leaves_no_staged_or_partial_artifact() {
    let dir = TempDir::new("wrong-digest");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(44);

    let expected_payload = b"expected release bytes 1234567890".to_vec();
    let mut corrupted_payload = expected_payload.clone();
    corrupted_payload[0] ^= 0xff;

    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(corrupted_payload)).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.2.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&expected_payload),
        expected_payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;

    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.2.0".into(),
            },
        )
        .await
        .expect("stage receipt");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stage.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );

    let version_dir = daemon.state_dir().join("updates").join("1.2.0");
    assert!(!version_dir.join("artifact.bin").exists());
    assert!(!version_dir.join("staged.json").exists());
    assert!(
        !version_dir.join("artifact.part").exists(),
        "corrupted partial file must be removed on digest mismatch"
    );

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert!(status.staged.is_none());
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("sha256 mismatch")),
        "expected sha256 mismatch error, got {:?}",
        status.last_error
    );
    daemon.shutdown();
}

#[tokio::test]
async fn truncated_download_is_rejected_and_resumes_cleanly_on_retry() {
    let dir = TempDir::new("truncate-resume");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(55);

    let full_payload: Vec<u8> = (0u8..=255).cycle().take(16_384).collect();
    let first_chunk_len = 6_000;
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::TruncateOnceThenResume {
            full: full_payload.clone(),
            first_chunk_len,
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.3.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&full_payload),
        full_payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;

    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

    // Attempt 1: truncated download must be rejected, leaving valid prefix in artifact.part only.
    let first_stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.3.0".into(),
            },
        )
        .await
        .expect("first stage");
    assert_eq!(first_stage.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let version_dir = daemon.state_dir().join("updates").join("1.3.0");
    assert!(!version_dir.join("artifact.bin").exists());
    assert!(!version_dir.join("staged.json").exists());
    assert_eq!(
        std::fs::metadata(version_dir.join("artifact.part"))
            .expect("partial preserved for resume")
            .len(),
        first_chunk_len as u64
    );

    // Attempt 2: resumes via HTTP Range from exact offset and commits atomically.
    let second_stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.3.0".into(),
            },
        )
        .await
        .expect("second stage");
    assert_eq!(second_stage.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(
        server.state.range_headers.lock().as_slice(),
        &[format!("bytes={first_chunk_len}-")]
    );
    assert!(version_dir.join("artifact.bin").exists());
    assert!(version_dir.join("staged.json").exists());
    assert!(!version_dir.join("artifact.part").exists());
    assert_eq!(
        std::fs::read(version_dir.join("artifact.bin")).expect("read staged"),
        full_payload
    );

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Staged as i32));
    assert_eq!(
        status.staged.as_ref().map(|c| c.version.as_str()),
        Some("1.3.0")
    );
    daemon.shutdown();
}

#[tokio::test]
async fn oversized_download_content_length_and_insecure_redirect_are_rejected() {
    let dir = TempDir::new("oversized");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(66);

    let declared_payload = vec![0x42u8; 4096];
    let oversized_stream = vec![0x42u8; 8192];
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::StreamOversized {
            payload: oversized_stream,
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            max_stage_bytes: Some(5000),
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;

    // 1) Manifest declaring size above max_stage_bytes is rejected at check time.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.4.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&declared_payload),
        9999,
    );
    let over_declared = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("over cap check");
    assert_eq!(over_declared.phase, Some(v1::ReceiptPhase::Rejected as i32));

    // 2) Manifest declares 4096 bytes, server streams 8192 chunked bytes -> aborted mid-stream.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.4.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&declared_payload),
        declared_payload.len() as u64,
    );
    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("valid check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.4.0".into(),
            },
        )
        .await
        .expect("oversized stream stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let version_dir = daemon.state_dir().join("updates").join("1.4.0");
    assert!(!version_dir.join("artifact.bin").exists());
    assert!(!version_dir.join("artifact.part").exists());

    // 3) Server advertises oversized Content-Length -> rejected before streaming body.
    let body_polled = Arc::new(AtomicUsize::new(0));
    *server.state.artifact_behavior.lock() = ArtifactBehavior::OversizedContentLength {
        advertised_len: 9_000,
        body_polled: body_polled.clone(),
    };
    let over_cl = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.4.0".into(),
            },
        )
        .await
        .expect("oversized content-length stage");
    assert_eq!(over_cl.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after oversized Content-Length");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("Content-Length")),
        "expected Content-Length rejection, got {:?}",
        status.last_error
    );

    // 4) Redirect to non-loopback plain HTTP is rejected by URL policy (not a downstream network error).
    *server.state.artifact_behavior.lock() =
        ArtifactBehavior::Redirect("http://evil.example.com/payload.tar.gz".into());
    let bad_redir = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.4.0".into(),
            },
        )
        .await
        .expect("bad redirect stage");
    assert_eq!(bad_redir.phase, Some(v1::ReceiptPhase::Rejected as i32));
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after insecure redirect");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("update URL must use https")),
        "expected explicit HTTPS redirect policy rejection, got {:?}",
        status.last_error
    );

    // 5) Redirect carrying userinfo is also rejected by URL policy without dialing the target.
    *server.state.artifact_behavior.lock() =
        ArtifactBehavior::Redirect("http://user:pass@127.0.0.1:1/payload.tar.gz".into());
    let userinfo_redir = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.4.0".into(),
            },
        )
        .await
        .expect("userinfo redirect stage");
    assert_eq!(
        userinfo_redir.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after userinfo redirect");
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("userinfo")),
        "expected explicit userinfo redirect rejection, got {:?}",
        status.last_error
    );

    daemon.shutdown();
}

#[tokio::test]
async fn background_auto_stage_supports_opt_out_and_stages_when_enabled() {
    let dir = TempDir::new("auto-stage-optout");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(77);

    let payload = b"background staged payload".to_vec();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );

    // 1) Opt out via SetUpdatePolicy(auto_stage = false).
    disable_auto_stage(&daemon, &owner).await;
    let check_opt_out = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("check opt-out");
    assert_eq!(
        check_opt_out.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );
    wait_for_active_stage(daemon.state_dir()).await;

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after opt-out check");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Available as i32));
    assert!(status.staged.is_none());
    assert_eq!(
        server.state.artifact_hits.load(Ordering::SeqCst),
        0,
        "opt-out must not download artifact"
    );
    assert!(!daemon.state_dir().join("updates").join("1.5.0").exists());

    // 2) Re-enable auto_stage and check again -> background download stages automatically.
    let enable = daemon
        .submit(
            &owner,
            v1::SetUpdatePolicyRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                policy: Some(v1::UpdatePolicy {
                    auto_check: true,
                    auto_stage: true,
                    channel: Some(v1::UpdateChannel::Stable as i32),
                    drain_grace_secs: 60,
                    manifest_url: None,
                }),
            },
        )
        .await
        .expect("enable auto_stage");
    assert_eq!(enable.phase, Some(v1::ReceiptPhase::Completed as i32));

    let check_bg = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check with auto_stage");
    assert_eq!(check_bg.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_active_stage(daemon.state_dir()).await;

    let staged_status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after background stage");
    assert_eq!(staged_status.phase, Some(v1::UpdatePhase::Staged as i32));
    assert_eq!(
        staged_status.staged.as_ref().map(|c| c.version.as_str()),
        Some("1.5.0")
    );
    assert_eq!(server.state.artifact_hits.load(Ordering::SeqCst), 1);
    daemon.shutdown();
}

#[tokio::test]
async fn repeated_check_while_auto_staging_does_not_strand_verified_download() {
    let dir = TempDir::new("repeat-check-inflight");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(79);

    let payload = b"in-flight-background-stage-payload-bytes".to_vec();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::GatedStream {
            full: payload.clone(),
            started: started.clone(),
            release: release.clone(),
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.1",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );

    // Check #1 triggers background auto-stage; wait until the first chunk is streaming.
    let started_wait = started.notified();
    let check1 = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("check 1");
    assert_eq!(check1.phase, Some(v1::ReceiptPhase::Completed as i32));
    started_wait.await;

    // Check #2 arrives while auto-stage is active for the exact same candidate.
    let check2 = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check 2 while staging");
    assert_eq!(check2.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(
        server.state.artifact_hits.load(Ordering::SeqCst),
        1,
        "repeated check must reuse active stage instead of duplicating downloads"
    );

    // Release the second half of the stream and await background stage completion.
    release.notify_waiters();
    wait_for_active_stage(daemon.state_dir()).await;

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after repeated check + background completion");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Staged as i32));
    assert_eq!(
        status.staged.as_ref().map(|c| c.version.as_str()),
        Some("1.5.1")
    );

    // ApplyUpdate must succeed without stranding the verified download.
    let apply = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.5.1".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("apply after repeated check");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let handoff = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read handoff")
        .expect("handoff published");
    assert_eq!(handoff.version, "1.5.1");
    daemon.shutdown();
}

#[tokio::test]
async fn stage_update_waiting_on_background_download_cannot_undo_cancel() {
    let dir = TempDir::new("stage-cancel-race");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(83);

    let payload = b"raced-stage-vs-cancel-payload-bytes".to_vec();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let stage_join_probe = Arc::new(Notify::new());
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::GatedStream {
            full: payload.clone(),
            started: started.clone(),
            release: release.clone(),
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.3",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            stage_join_probe: Some(stage_join_probe.clone()),
            ..Default::default()
        },
    );

    let started_wait = started.notified();
    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));
    started_wait.await;

    // Launch StageUpdate (expected_revision = 0) which joins the active background stage and waits.
    let daemon_for_stage = daemon.clone();
    let owner_for_stage = owner.clone();
    let stage_task = tokio::spawn(async move {
        daemon_for_stage
            .submit(
                &owner_for_stage,
                v1::StageUpdateRequest {
                    meta: cmd_meta(&owner_for_stage, daemon_for_stage.environment_id()),
                    version: "1.5.3".into(),
                },
            )
            .await
    });
    // Wait deterministically until StageUpdate has entered `admit_stage_update` and joined the active stage's `done_rx`.
    tokio::time::timeout(Duration::from_secs(5), stage_join_probe.notified())
        .await
        .expect("second StageUpdate must join active stage before cancel");

    // CancelUpdate cancels the background download and increments `cancel_epoch`.
    let cancel = daemon
        .submit(
            &owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: Some("1.5.3".into()),
            },
        )
        .await
        .expect("cancel");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage_receipt = stage_task
        .await
        .expect("stage join")
        .expect("stage receipt");
    assert_eq!(
        stage_receipt.phase,
        Some(v1::ReceiptPhase::Rejected as i32),
        "StageUpdate waking after Cancel must reject rather than undo Cancel"
    );
    assert_eq!(
        stage_receipt.issue.and_then(|i| i.code),
        Some(v1::IssueCode::NotFound as i32)
    );
    assert_eq!(
        server.state.artifact_hits.load(Ordering::SeqCst),
        1,
        "StageUpdate must not restart download after Cancel"
    );
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(!daemon.state_dir().join("updates").join("1.5.3").exists());
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(status.staged.is_none());
    daemon.shutdown();
}

#[tokio::test]
async fn active_download_cancellation_stops_staging_and_cleans_artifacts() {
    let dir = TempDir::new("active-cancel");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(81);

    let payload = b"cancellable-in-flight-artifact-bytes".to_vec();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let server = start_mock_server(
        Vec::new(),
        ArtifactBehavior::GatedStream {
            full: payload.clone(),
            started: started.clone(),
            release: release.clone(),
        },
    )
    .await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.5.2",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );

    let started_wait = started.notified();
    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));
    started_wait.await;

    // Cancel while the artifact download is blocked mid-stream (release is never notified).
    let cancel_req = v1::CancelUpdateRequest {
        meta: cmd_meta(&owner, daemon.environment_id()),
        version: Some("1.5.2".into()),
    };
    let cancel = daemon
        .submit(&owner, cancel_req.clone())
        .await
        .expect("cancel active download");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(daemon.state_dir()).await;

    assert!(
        !daemon.state_dir().join("updates").join("1.5.2").exists(),
        "cancelled active download directory must be removed"
    );
    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after active cancel");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(status.available.is_none());
    assert!(status.staged.is_none());

    // Direct replay of CancelUpdate returns the original receipt cleanly.
    let cancel_replay = daemon
        .submit(&owner, cancel_req)
        .await
        .expect("cancel replay");
    assert_eq!(cancel_replay.phase, cancel.phase);
    assert_eq!(cancel_replay.result, cancel.result);

    daemon.shutdown();
}

#[tokio::test]
async fn non_owner_callers_are_rejected_on_all_update_rpcs() {
    let dir = TempDir::new("non-owner");
    let daemon = open_seeded_daemon(&dir);
    let device = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let agent = Actor::agent(
        "tok-non-owner-update",
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
        1,
        1,
    );
    let (signing_key, pub_b64) = test_keypair(88);
    let payload = b"owner-only-payload".to_vec();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.9.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );

    let agent_row_env = daemon.environment_id().to_owned();
    for caller in [&device, &agent] {
        let meta = || cmd_meta(caller, &agent_row_env);
        let err = daemon
            .read_update_status(
                caller,
                v1::GetUpdateStatusRequest {
                    target: Some(v1::Target {
                        environment_id: agent_row_env.clone(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect_err("non-owner GetUpdateStatus");
        assert!(
            matches!(
                err.code(),
                tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
            ),
            "unexpected code {err:?}"
        );

        for res in [
            daemon
                .submit(
                    caller,
                    v1::CheckForUpdateRequest {
                        meta: meta(),
                        manifest_url: Some(manifest_url.clone()),
                    },
                )
                .await,
            daemon
                .submit(
                    caller,
                    v1::StageUpdateRequest {
                        meta: meta(),
                        version: "1.9.0".into(),
                    },
                )
                .await,
            daemon
                .submit(
                    caller,
                    v1::ApplyUpdateRequest {
                        meta: meta(),
                        version: "1.9.0".into(),
                        apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                        drain_mode: None,
                        grace_secs: None,
                    },
                )
                .await,
            daemon
                .submit(
                    caller,
                    v1::CancelUpdateRequest {
                        meta: meta(),
                        version: Some("1.9.0".into()),
                    },
                )
                .await,
            daemon
                .submit(
                    caller,
                    v1::SetUpdatePolicyRequest {
                        meta: meta(),
                        policy: Some(v1::UpdatePolicy::default()),
                    },
                )
                .await,
        ] {
            let err = res.expect_err("non-owner command must fail");
            assert!(matches!(
                err.code(),
                tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
            ));
        }
    }
    assert_eq!(
        server.state.manifest_hits.load(Ordering::SeqCst),
        0,
        "non-owner calls must be rejected before any network I/O"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn stale_revision_and_replayed_commands_never_leak_side_effects() {
    let dir = TempDir::new("stale-rev-no-leak");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(91);
    let activation_calls = Arc::new(AtomicUsize::new(0));
    let activation_calls_hook = activation_calls.clone();

    let payload = b"revision-guarded-artifact-v1.6.5".to_vec();
    let expected_sha = sha256_hex(&payload);
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.6.5",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &expected_sha,
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            activation_hook: Some(Arc::new(move |_| {
                activation_calls_hook.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })),
            ..Default::default()
        },
    );

    let policy_rev = disable_auto_stage(&daemon, &owner).await;

    // Stale expected_revision on CheckForUpdate must not mutate state or download.
    let stale_check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), policy_rev + 99),
                manifest_url: Some(manifest_url.clone()),
            },
        )
        .await
        .expect("stale check");
    assert_eq!(stale_check.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stale_check.issue.and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );

    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), policy_rev),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), check.revision),
                version: "1.6.5".into(),
            },
        )
        .await
        .expect("stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));
    let staged_rev = stage.revision;

    // 1) Stale CancelUpdate must NOT delete the staged artifact on disk.
    let stale_cancel = daemon
        .submit(
            &owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), staged_rev - 1),
                version: Some("1.6.5".into()),
            },
        )
        .await
        .expect("stale cancel");
    assert_eq!(stale_cancel.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stale_cancel.issue.and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(
        daemon
            .state_dir()
            .join("updates")
            .join("1.6.5")
            .join("artifact.bin")
            .exists(),
        "rejected stale CancelUpdate must never delete staged artifact"
    );

    // 2) Stale ApplyUpdate(DesktopOnly) must NOT publish desktop-handoff.json.
    let stale_desktop = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), staged_rev - 1),
                version: "1.6.5".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("stale desktop apply");
    assert_eq!(stale_desktop.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stale_desktop.issue.and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(
        !daemon
            .state_dir()
            .join("updates")
            .join("desktop-handoff.json")
            .exists(),
        "rejected stale ApplyUpdate must never publish desktop handoff"
    );

    // 3) Stale ApplyUpdate(Daemon) must NOT commit activation intent or fire activation hook.
    let stale_daemon = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta_rev(&owner, daemon.environment_id(), staged_rev - 1),
                version: "1.6.5".into(),
                apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("stale daemon apply");
    assert_eq!(stale_daemon.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        stale_daemon.issue.and_then(|i| i.code),
        Some(v1::IssueCode::RevisionConflict as i32)
    );
    assert!(
        dispatch_pending_activation(&daemon)
            .await
            .expect("no pending activation")
            .is_none()
    );
    assert_eq!(activation_calls.load(Ordering::SeqCst), 0);

    // 4) Valid ApplyUpdate(DesktopOnly) publishes exact update_id; exact & conflicting replays preserve it.
    let apply_meta = cmd_meta_rev(&owner, daemon.environment_id(), staged_rev);
    let apply_req = v1::ApplyUpdateRequest {
        meta: apply_meta.clone(),
        version: "1.6.5".into(),
        apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
        drain_mode: None,
        grace_secs: None,
    };
    let apply = daemon
        .submit(&owner, apply_req.clone())
        .await
        .expect("valid desktop apply");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let winning_update_id = apply
        .result
        .as_ref()
        .expect("winning update ref")
        .id
        .clone();

    let handoff_before = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read winning handoff")
        .expect("winning handoff present");
    assert_eq!(handoff_before.update_id, winning_update_id);

    // Exact replay: identical receipt AND published handoff still has the exact winning update_id.
    let replay = daemon
        .submit(&owner, apply_req)
        .await
        .expect("exact replay");
    assert_eq!(replay.result, apply.result);
    let handoff_after_replay = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read handoff after replay")
        .expect("handoff still present");
    assert_eq!(handoff_after_replay.update_id, winning_update_id);

    // Conflicting replay (same client_request_id, different version): IdempotencyConflict, handoff untouched.
    let conflict = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: apply_meta,
                version: "9.9.9".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("conflicting replay");
    assert_eq!(conflict.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert_eq!(
        conflict.issue.and_then(|i| i.code),
        Some(v1::IssueCode::IdempotencyConflict as i32)
    );
    let handoff_after_conflict = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read handoff after conflict")
        .expect("handoff untouched");
    assert_eq!(handoff_after_conflict.update_id, winning_update_id);

    daemon.shutdown();
}

#[tokio::test]
async fn get_update_status_is_non_blocking_while_handoff_lock_and_post_commit_job_are_held() {
    let dir = TempDir::new("status-nonblocking-handoff-lock");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(97);

    let payload = b"nonblocking-status-desktop-handoff-payload".to_vec();
    let expected_sha = sha256_hex(&payload);
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.6.9",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &expected_sha,
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;

    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.6.9".into(),
            },
        )
        .await
        .expect("stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));

    // Hold `.desktop-handoff.lock` across Apply so the post-commit publish job stays pending.
    let lock_path = daemon
        .state_dir()
        .join("updates")
        .join(".desktop-handoff.lock");
    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open handoff lock");
    lock_file.lock().expect("hold handoff lock");

    let apply = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.6.9".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("desktop apply");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let update_id = apply.result.expect("update ref").id;

    // The post-commit publish is genuinely still pending behind the held lock.
    assert!(
        tokio::time::timeout(
            Duration::from_millis(50),
            wait_for_post_commit(daemon.state_dir())
        )
        .await
        .is_err(),
        "post-commit publish must remain pending while the handoff lock is held"
    );

    let started = Instant::now();
    let status = tokio::time::timeout(
        Duration::from_millis(250),
        daemon.read_update_status(&owner, v1::GetUpdateStatusRequest::default()),
    )
    .await
    .expect("GetUpdateStatus must not block on the held handoff lock or pending post-commit job")
    .expect("status");
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "GetUpdateStatus took {:?} while handoff lock was held",
        started.elapsed()
    );
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert_eq!(
        status.pending_target,
        Some(v1::UpdateApplyTarget::DesktopOnly as i32)
    );
    assert_eq!(status.active_update_id.as_deref(), Some(update_id.as_str()));

    lock_file.unlock().expect("release handoff lock");
    wait_for_post_commit(daemon.state_dir()).await;

    let handoff = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read handoff unlocked")
        .expect("handoff published after lock release");
    assert_eq!(handoff.update_id, update_id);
    assert_eq!(handoff.sha256, expected_sha);

    // Verification still enforces archive integrity once the lock is no longer held.
    let artifact_path = daemon
        .state_dir()
        .join("updates")
        .join("1.6.9")
        .join("artifact.bin");
    let original_bytes = std::fs::read(&artifact_path).expect("read artifact");
    let mut tampered_bytes = original_bytes.clone();
    tampered_bytes[0] ^= 0x80;
    std::fs::write(&artifact_path, &tampered_bytes).expect("tamper artifact");
    let tamper_err = read_desktop_handoff(daemon.state_dir())
        .await
        .expect_err("tampered artifact must fail handoff verification");
    assert!(matches!(tamper_err, DaemonError::QuarantineRejected(_)));
    std::fs::write(&artifact_path, &original_bytes).expect("restore artifact");

    let consumed = claim_desktop_handoff(daemon.state_dir())
        .await
        .expect("claim handoff unlocked")
        .expect("handoff claimed")
        .complete()
        .await
        .expect("complete claim");
    assert_eq!(consumed.update_id, update_id);
    assert!(
        claim_desktop_handoff(daemon.state_dir())
            .await
            .expect("second claim")
            .is_none(),
        "consumed handoff must not be returned twice"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn desktop_only_apply_signed_anchor_exclusive_claim_and_settle() {
    let dir = TempDir::new("desktop-apply");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(99);
    let activation_calls = Arc::new(AtomicUsize::new(0));
    let activation_calls_hook = activation_calls.clone();

    let payload = b"desktop-binary-bundle-v1.7.0".to_vec();
    let expected_sha = sha256_hex(&payload);
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.7.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &expected_sha,
        payload.len() as u64,
    );

    let _guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64.clone()),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            activation_hook: Some(Arc::new(move |_| {
                activation_calls_hook.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })),
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;

    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(manifest_url),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.7.0".into(),
            },
        )
        .await
        .expect("stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));

    // Apply desktop-only: writes verified signed handoff record with 0 daemon disruption.
    let apply = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.7.0".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("desktop apply");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    assert_eq!(
        activation_calls.load(Ordering::SeqCst),
        0,
        "desktop-only apply must never invoke daemon activation"
    );
    let expected_update_id = apply.result.as_ref().expect("update ref").id.clone();

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status while desktop applies");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert_eq!(
        status.pending_target,
        Some(v1::UpdateApplyTarget::DesktopOnly as i32)
    );
    assert_eq!(
        status.active_update_id.as_deref(),
        Some(expected_update_id.as_str())
    );

    // Desktop version floor enforcement: an installed desktop already on 1.7.0 rejects downgrade/re-install.
    let floor_opts = DesktopHandoffVerifyOptions {
        public_key_b64url: &pub_b64,
        current_desktop_version: "1.7.0",
        current_schema_version: CURRENT_SCHEMA_VERSION,
        target: current_target().expect("host target"),
        allow_http_loopback: true,
    };
    let floor_err =
        akort_daemon::updater::control::read_desktop_handoff_with(daemon.state_dir(), &floor_opts)
            .await
            .expect_err("desktop version floor must reject non-upgrade");
    assert!(matches!(floor_err, DaemonError::QuarantineRejected(_)));

    // Two concurrent consumers race to claim the handoff: strictly ONE wins, the other gets None.
    let dir_a = daemon.state_dir().to_path_buf();
    let dir_b = daemon.state_dir().to_path_buf();
    let (res_a, res_b) =
        tokio::join!(claim_desktop_handoff(&dir_a), claim_desktop_handoff(&dir_b),);
    let mut winners: Vec<_> = [res_a.expect("claim a"), res_b.expect("claim b")]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(
        winners.len(),
        1,
        "atomic exclusive claim must return the handoff to strictly one consumer"
    );
    let claimed = [winners
        .pop()
        .expect("winner")
        .complete()
        .await
        .expect("complete winning claim")];
    assert_eq!(claimed[0].update_id, expected_update_id);
    assert!(!claimed[0].daemon_disruption);
    assert_eq!(claimed[0].sha256, expected_sha);

    // Recovery must never resurrect an already-consumed handoff even before `settle_desktop_handoff`.
    assert!(
        read_desktop_handoff(daemon.state_dir())
            .await
            .expect("read after consume before settle")
            .is_none(),
        "consumed handoff update_id must not be resurrected by SQLite recovery"
    );

    // Settle Applying -> Idle after the desktop swap completes.
    assert!(
        settle_desktop_handoff(&daemon, &expected_update_id)
            .await
            .expect("settle desktop handoff")
    );
    let settled_status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after settle");
    assert_eq!(settled_status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(settled_status.active_update_id.is_none());

    // Re-apply and forge desktop-handoff.json + staged.json + artifact.bin consistently with an unsigned payload:
    // consumption MUST reject because signed_manifest_json does not authenticate the forged digest!
    let apply2 = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.7.0".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("second apply");
    assert_eq!(apply2.phase, Some(v1::ReceiptPhase::Accepted as i32));
    wait_for_post_commit(daemon.state_dir()).await;

    // Simulate interrupted publication / crashed claim: delete desktop-handoff.json and leave an orphan claim.
    let updates_dir = daemon.state_dir().join("updates");
    let handoff_path = updates_dir.join("desktop-handoff.json");
    let orphan_claim = updates_dir.join(".desktop-handoff.claim.crashed");
    std::fs::rename(&handoff_path, &orphan_claim).expect("simulate crashed claim");
    assert!(!handoff_path.exists());
    let recovered = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("recover desktop handoff from SQLite")
        .expect("recovered handoff present");
    assert_eq!(
        recovered.update_id,
        apply2.result.as_ref().expect("apply2 ref").id
    );
    assert!(
        !orphan_claim.exists(),
        "recovery must clean up orphaned claim files"
    );
    assert!(
        handoff_path.exists(),
        "recovery must re-materialize desktop-handoff.json"
    );

    // Superseded handoff reconciliation (F620): if Apply A's stale file remains on disk after
    // Apply B commits (interrupted publication), recovery replaces it with Apply B's committed record.
    let stale_a_record = claimed[0].clone();
    assert_ne!(
        stale_a_record.update_id, recovered.update_id,
        "Apply A and Apply B must have distinct update_ids"
    );
    std::fs::write(
        &handoff_path,
        serde_json::to_vec_pretty(&stale_a_record).unwrap(),
    )
    .expect("plant superseded Apply A file");
    let reconciled_b = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("reconcile superseded file")
        .expect("Apply B handoff returned");
    assert_eq!(
        reconciled_b.update_id, recovered.update_id,
        "recovery must replace superseded Apply A file with committed Apply B"
    );

    // Now forge desktop-handoff.json + staged.json + artifact.bin consistently with an unsigned payload:
    // consumption MUST reject because signed_manifest_json does not authenticate the forged digest!
    let forged_bytes = b"attacker-substituted-desktop-binary".to_vec();
    let forged_sha = sha256_hex(&forged_bytes);
    let version_dir = daemon.state_dir().join("updates").join("1.7.0");
    std::fs::write(version_dir.join("artifact.bin"), &forged_bytes).expect("forge bin");
    let mut staged_meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(version_dir.join("staged.json")).unwrap()).unwrap();
    staged_meta["sha256"] = serde_json::Value::String(forged_sha.clone());
    staged_meta["size_bytes"] = serde_json::Value::from(forged_bytes.len() as u64);
    std::fs::write(
        version_dir.join("staged.json"),
        serde_json::to_vec(&staged_meta).unwrap(),
    )
    .expect("forge staged.json");
    let mut handoff_json: DesktopHandoffRecord =
        serde_json::from_slice(&std::fs::read(&handoff_path).unwrap()).unwrap();
    handoff_json.sha256 = forged_sha;
    handoff_json.size_bytes = forged_bytes.len() as u64;
    std::fs::write(&handoff_path, serde_json::to_vec(&handoff_json).unwrap())
        .expect("forge handoff.json");

    let forged_err = claim_desktop_handoff_with(
        daemon.state_dir(),
        &DesktopHandoffVerifyOptions {
            public_key_b64url: &pub_b64,
            current_desktop_version: "1.0.0",
            current_schema_version: CURRENT_SCHEMA_VERSION,
            target: current_target().expect("host target"),
            allow_http_loopback: true,
        },
    )
    .await
    .expect_err(
        "forged handoff + staged.json + artifact.bin must fail signed manifest verification",
    );
    assert!(matches!(forged_err, DaemonError::QuarantineRejected(_)));

    // Post-stage tamper before ApplyUpdate must also fail closed and write no handoff record.
    let tampered_apply = daemon
        .submit(
            &owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: "1.7.0".into(),
                apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
                drain_mode: None,
                grace_secs: None,
            },
        )
        .await
        .expect("tampered apply receipt");
    assert_eq!(
        tampered_apply.phase,
        Some(v1::ReceiptPhase::Rejected as i32)
    );
    assert_eq!(
        tampered_apply.issue.and_then(|i| i.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(!handoff_path.exists());

    // Cancel cleans up staged version directory and resets phase to Idle.
    let cancel = daemon
        .submit(
            &owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: Some("1.7.0".into()),
            },
        )
        .await
        .expect("cancel");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(daemon.state_dir()).await;
    assert!(!version_dir.exists());

    // If a stale desktop-handoff.json remains on disk when SQLite has no pending desktop handoff
    // (e.g. cleanup interrupted after Cancel/Settle), recovery removes it and returns None.
    std::fs::write(
        &handoff_path,
        serde_json::to_vec_pretty(&stale_a_record).unwrap(),
    )
    .expect("plant stale file after cancel");
    assert!(
        read_desktop_handoff(daemon.state_dir())
            .await
            .expect("stale file removed when no pending handoff")
            .is_none(),
        "stale desktop handoff must be removed when committed pending_desktop_handoff is None"
    );
    assert!(
        !handoff_path.exists(),
        "stale desktop-handoff.json must be deleted on reconciliation"
    );

    let final_status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("final status");
    assert_eq!(final_status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(final_status.staged.is_none());
    daemon.shutdown();
}

async fn submit_daemon_apply(daemon: &AkortDaemon, owner: &Actor) -> String {
    let apply = daemon
        .submit(
            owner,
            v1::ApplyUpdateRequest {
                meta: cmd_meta(owner, daemon.environment_id()),
                version: "1.8.0".into(),
                apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
                drain_mode: Some(v1::UpdateDrainMode::HibernateNow as i32),
                grace_secs: Some(15),
            },
        )
        .await
        .expect("daemon apply intent");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    apply.result.expect("update ref").id
}

async fn assert_activation_failed(daemon: &AkortDaemon, owner: &Actor, update_id: &str) {
    let status = daemon
        .read_update_status(owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after a failed dispatch");
    assert_eq!(
        status.phase,
        Some(v1::UpdatePhase::Failed as i32),
        "update {update_id} must not stay Draining"
    );
    assert!(status.active_update_id.is_none());
    assert!(status.pending_target.is_none());
    assert!(status.last_error.is_some_and(|error| !error.is_empty()));
}

#[tokio::test]
async fn daemon_apply_commits_verified_intent_and_dispatches_to_updater_activate() {
    let dir = TempDir::new("daemon-apply");
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(101);

    let payload = b"akortd-daemon-release-v1.8.0".to_vec();
    let expected_sha = sha256_hex(&payload);
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    let artifact_url = format!("{}/akort-release.tar.gz", server.base_url);
    let manifest_url = format!("{}/release-manifest.json", server.base_url);
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.8.0",
        CURRENT_SCHEMA_VERSION,
        &artifact_url,
        &expected_sha,
        payload.len() as u64,
    );

    // Phase 1: Unstaged rejected with NotFound; staged commits Accepted intent; real dispatch hits activate stub.
    let committed_update_id = {
        let _guard = install_runtime_overrides(
            daemon.state_dir(),
            UpdaterRuntimeOverrides {
                public_key_b64url: Some(pub_b64.clone()),
                current_version: Some("1.0.0".into()),
                allow_http_loopback: true,
                ..Default::default()
            },
        );
        disable_auto_stage(&daemon, &owner).await;

        let check = daemon
            .submit(
                &owner,
                v1::CheckForUpdateRequest {
                    meta: cmd_meta(&owner, daemon.environment_id()),
                    manifest_url: Some(manifest_url),
                },
            )
            .await
            .expect("check");
        assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));

        let unstaged = daemon
            .submit(
                &owner,
                v1::ApplyUpdateRequest {
                    meta: cmd_meta(&owner, daemon.environment_id()),
                    version: "1.8.0".into(),
                    apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
                    drain_mode: Some(v1::UpdateDrainMode::WaitActiveTurns as i32),
                    grace_secs: Some(30),
                },
            )
            .await
            .expect("unstaged apply");
        assert_eq!(unstaged.phase, Some(v1::ReceiptPhase::Rejected as i32));
        assert_eq!(
            unstaged.issue.and_then(|i| i.code),
            Some(v1::IssueCode::NotFound as i32)
        );

        let stage = daemon
            .submit(
                &owner,
                v1::StageUpdateRequest {
                    meta: cmd_meta(&owner, daemon.environment_id()),
                    version: "1.8.0".into(),
                },
            )
            .await
            .expect("stage");
        assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));

        let first = submit_daemon_apply(&daemon, &owner).await;

        // With no activation runtime installed, `begin_daemon_activation` fails and the intent is durably Failed.
        let stub_err = dispatch_pending_activation(&daemon)
            .await
            .expect_err("no activation runtime returns Unsupported");
        assert!(matches!(stub_err, DaemonError::Unsupported(_)));
        assert_activation_failed(&daemon, &owner, &first).await;
        assert!(
            dispatch_pending_activation(&daemon)
                .await
                .expect("a failed intent is not dispatched again")
                .is_none()
        );

        submit_daemon_apply(&daemon, &owner).await
    };

    // Phase 2: Tampering artifact.bin before dispatch fails closed without invoking activation.
    let handed_plans = Arc::new(Mutex::new(Vec::new()));
    let handed_plans_hook = handed_plans.clone();
    let artifact_path = daemon
        .state_dir()
        .join("updates")
        .join("1.8.0")
        .join("artifact.bin");
    let original_bytes = std::fs::read(&artifact_path).expect("read artifact");
    let mut tampered_bytes = original_bytes.clone();
    tampered_bytes[0] ^= 0x80;
    std::fs::write(&artifact_path, &tampered_bytes).expect("tamper artifact");

    let committed_update_id = {
        let _guard = install_runtime_overrides(
            daemon.state_dir(),
            UpdaterRuntimeOverrides {
                public_key_b64url: Some(pub_b64),
                current_version: Some("1.0.0".into()),
                allow_http_loopback: true,
                activation_hook: Some(Arc::new(move |plan| {
                    handed_plans_hook.lock().push(plan);
                    Ok(())
                })),
                ..Default::default()
            },
        );

        let tamper_err = dispatch_pending_activation(&daemon)
            .await
            .expect_err("tampered artifact must fail before activation");
        assert!(matches!(tamper_err, DaemonError::QuarantineRejected(_)));
        assert!(handed_plans.lock().is_empty());
        assert_activation_failed(&daemon, &owner, &committed_update_id).await;

        // Restore genuine bytes and apply afresh -> post-commit dispatch fires ONCE and a repeat is a no-op.
        std::fs::write(&artifact_path, &original_bytes).expect("restore artifact");
        let committed_update_id = submit_daemon_apply(&daemon, &owner).await;
        let dispatched = dispatch_pending_activation(&daemon)
            .await
            .expect("dispatch activation");
        assert_eq!(dispatched.as_deref(), Some(committed_update_id.as_str()));

        let duplicate = dispatch_pending_activation(&daemon)
            .await
            .expect("idempotent second dispatch");
        assert!(
            duplicate.is_none(),
            "post-commit activation dispatch must be idempotent per update_id"
        );
        committed_update_id
    };

    {
        let plans = handed_plans.lock();
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].version, "1.8.0");
    }

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status after daemon apply");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Draining as i32));
    assert_eq!(
        status.pending_target,
        Some(v1::UpdateApplyTarget::Daemon as i32)
    );
    assert_eq!(
        status.active_update_id.as_deref(),
        Some(committed_update_id.as_str())
    );
    assert!(
        !daemon
            .state_dir()
            .join("updates")
            .join("desktop-handoff.json")
            .exists(),
        "daemon apply must not write a desktop-only handoff record"
    );

    daemon.shutdown();
}

const DESKTOP_VERSION: &str = "1.7.5";

struct DesktopFixture {
    daemon: Arc<AkortDaemon>,
    owner: Actor,
    _guard: UpdaterOverrideGuard,
    _server: MockUpdateServer,
    _dir: TempDir,
}

/// A daemon with `DESKTOP_VERSION` checked and staged, ready for `ApplyUpdate`.
async fn staged_desktop_fixture(label: &str, seed: u8) -> DesktopFixture {
    let dir = TempDir::new(label);
    let daemon = open_daemon(&dir);
    let owner = Actor::owner();
    let (signing_key, pub_b64) = test_keypair(seed);
    let payload = format!("desktop-bundle-{label}").into_bytes();
    let server = start_mock_server(Vec::new(), ArtifactBehavior::Full(payload.clone())).await;
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        DESKTOP_VERSION,
        CURRENT_SCHEMA_VERSION,
        &format!("{}/akort-release.tar.gz", server.base_url),
        &sha256_hex(&payload),
        payload.len() as u64,
    );
    let guard = install_runtime_overrides(
        daemon.state_dir(),
        UpdaterRuntimeOverrides {
            public_key_b64url: Some(pub_b64),
            current_version: Some("1.0.0".into()),
            allow_http_loopback: true,
            activation_hook: Some(Arc::new(|_| Ok(()))),
            ..Default::default()
        },
    );
    disable_auto_stage(&daemon, &owner).await;
    let check = daemon
        .submit(
            &owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                manifest_url: Some(format!("{}/release-manifest.json", server.base_url)),
            },
        )
        .await
        .expect("check");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));
    let stage = daemon
        .submit(
            &owner,
            v1::StageUpdateRequest {
                meta: cmd_meta(&owner, daemon.environment_id()),
                version: DESKTOP_VERSION.into(),
            },
        )
        .await
        .expect("stage");
    assert_eq!(stage.phase, Some(v1::ReceiptPhase::Completed as i32));
    DesktopFixture {
        daemon,
        owner,
        _guard: guard,
        _server: server,
        _dir: dir,
    }
}

impl DesktopFixture {
    fn state_dir(&self) -> &std::path::Path {
        self.daemon.state_dir()
    }

    fn updates(&self) -> PathBuf {
        self.state_dir().join("updates")
    }

    /// Submits `ApplyUpdate` and returns its `(client_request_id, update_id)`.
    async fn apply(&self, target: v1::UpdateApplyTarget) -> (String, String) {
        let meta = cmd_meta(&self.owner, self.daemon.environment_id());
        let cid = meta.as_ref().expect("meta").client_request_id.clone();
        let apply = self
            .daemon
            .submit(
                &self.owner,
                v1::ApplyUpdateRequest {
                    meta,
                    version: DESKTOP_VERSION.into(),
                    apply_target: Some(target as i32),
                    drain_mode: None,
                    grace_secs: None,
                },
            )
            .await
            .expect("apply");
        assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
        wait_for_post_commit(self.state_dir()).await;
        (cid, apply.result.expect("update ref").id)
    }

    async fn receipt(&self, client_request_id: &str) -> v1::Receipt {
        let lookup = self
            .daemon
            .get_receipt(
                &self.owner,
                v1::ReceiptQuery {
                    environment_id: self.daemon.environment_id().to_owned(),
                    device_id: self.owner.device.clone(),
                    client_request_id: client_request_id.to_owned(),
                },
            )
            .await
            .expect("receipt lookup");
        match lookup.lookup {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => receipt,
            other => panic!("no receipt for {client_request_id}: {other:?}"),
        }
    }

    async fn receipt_phase(&self, client_request_id: &str) -> Option<i32> {
        self.receipt(client_request_id).await.phase
    }

    async fn status(&self) -> v1::UpdateStatus {
        self.daemon
            .read_update_status(&self.owner, v1::GetUpdateStatusRequest::default())
            .await
            .expect("status")
    }

    fn consumed_ids(&self) -> Vec<String> {
        match std::fs::read(self.updates().join(DESKTOP_HANDOFF_CONSUMED_FILE)) {
            Ok(raw) => serde_json::from_slice(&raw).expect("consumed ids"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => panic!("read consumed: {err}"),
        }
    }

    fn claim_files(&self) -> usize {
        std::fs::read_dir(self.updates())
            .expect("updates")
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(DESKTOP_HANDOFF_CLAIM_PREFIX))
            })
            .count()
    }

    fn hold_handoff_lock(&self) -> std::fs::File {
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.updates().join(DESKTOP_HANDOFF_LOCK_FILE))
            .expect("open handoff lock");
        lock.lock().expect("hold handoff lock");
        lock
    }
}

#[tokio::test]
async fn desktop_claim_is_consumed_only_after_complete_and_reoffered_after_abort_or_crash() {
    let fx = staged_desktop_fixture("claim-lifecycle", 71).await;
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;

    // F655: a verified claim records nothing consumed until the swap completes.
    let claim = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim")
        .expect("pending handoff");
    assert_eq!(claim.record().update_id, update_id);
    assert!(fx.consumed_ids().is_empty());
    assert_eq!(fx.claim_files(), 1);
    assert!(
        claim_desktop_handoff(fx.state_dir())
            .await
            .expect("concurrent claim")
            .is_none(),
        "a live claim is never offered twice"
    );

    // Abort releases without consuming, so the same update is re-offered at once.
    claim.abort().await.expect("abort");
    assert!(fx.consumed_ids().is_empty());
    assert_eq!(fx.claim_files(), 0);
    let claim = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim after abort")
        .expect("re-offered after abort");
    assert_eq!(claim.record().update_id, update_id);

    // F622: a supervisor that dies mid-swap leaves a dead claim; recovery re-offers the same update.
    drop(claim);
    assert_eq!(fx.claim_files(), 1);
    assert!(fx.consumed_ids().is_empty());
    let reoffered = read_desktop_handoff(fx.state_dir())
        .await
        .expect("read after crash")
        .expect("re-offered after crash");
    assert_eq!(reoffered.update_id, update_id);
    assert_eq!(fx.claim_files(), 0, "the dead claim is swept");
    assert!(fx.updates().join(DESKTOP_HANDOFF_FILE).exists());

    let completed = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim after crash")
        .expect("handoff")
        .complete()
        .await
        .expect("complete");
    assert_eq!(completed.update_id, update_id);
    assert_eq!(fx.consumed_ids(), std::slice::from_ref(&update_id));
    assert_eq!(fx.claim_files(), 0);
    assert!(
        read_desktop_handoff(fx.state_dir())
            .await
            .expect("read after complete")
            .is_none()
    );

    // F654: the out-of-process completion settles via status alone.
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Accepted as i32)
    );
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(status.active_update_id.is_none());
    let receipt = fx.receipt(&cid).await;
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(receipt.result.expect("update ref").id, update_id);
    fx.daemon.shutdown();
}

#[tokio::test]
async fn a_desktop_that_swapped_before_crashing_recovers_by_installed_version() {
    let fx = staged_desktop_fixture("installed-recovery", 72).await;
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;

    // The supervisor swapped the binary on disk, then crashed before `complete`.
    drop(
        claim_desktop_handoff(fx.state_dir())
            .await
            .expect("claim")
            .expect("handoff"),
    );
    assert!(
        complete_desktop_handoff_if_installed(fx.state_dir(), "1.0.0")
            .await
            .expect("old version")
            .is_none(),
        "a desktop still on the old version must retry the swap"
    );
    assert!(fx.consumed_ids().is_empty());
    assert_eq!(
        complete_desktop_handoff_if_installed(fx.state_dir(), DESKTOP_VERSION)
            .await
            .expect("installed version"),
        Some(update_id.clone())
    );
    assert_eq!(fx.consumed_ids(), std::slice::from_ref(&update_id));
    assert!(!fx.updates().join(DESKTOP_HANDOFF_FILE).exists());
    assert_eq!(fx.claim_files(), 0);
    assert!(
        claim_desktop_handoff(fx.state_dir())
            .await
            .expect("claim after recovery")
            .is_none()
    );
    assert!(
        complete_desktop_handoff_if_installed(fx.state_dir(), DESKTOP_VERSION)
            .await
            .expect("idempotent")
            .is_none()
    );

    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Completed as i32)
    );
    fx.daemon.shutdown();
}

#[tokio::test]
async fn desktop_apply_receipts_settle_on_completion_failure_and_supersede() {
    let fx = staged_desktop_fixture("receipt-settle", 73).await;

    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Accepted as i32)
    );
    assert!(
        settle_desktop_handoff(&fx.daemon, &update_id)
            .await
            .expect("settle")
    );
    let receipt = fx.receipt(&cid).await;
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(receipt.result.expect("update ref").id, update_id);

    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    assert!(
        settle_desktop_handoff_failed(&fx.daemon, &update_id, "swap refused")
            .await
            .expect("settle failed")
    );
    let receipt = fx.receipt(&cid).await;
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Failed as i32));
    assert_eq!(
        receipt.issue.and_then(|issue| issue.code),
        Some(v1::IssueCode::GateBlocked as i32)
    );
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Failed as i32));
    assert_eq!(status.last_error.as_deref(), Some("swap refused"));
    assert!(status.active_update_id.is_none());

    // An out-of-process supervisor failure settles through status alone.
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim")
        .expect("handoff")
        .fail("bundle rename failed")
        .await
        .expect("fail claim");
    let failed_marker = fx.updates().join(DESKTOP_HANDOFF_FAILED_FILE);
    assert!(failed_marker.exists());
    assert!(fx.consumed_ids().is_empty());
    assert!(
        claim_desktop_handoff(fx.state_dir())
            .await
            .expect("claim after failure")
            .is_none(),
        "a failed handoff is never re-offered"
    );
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Failed as i32));
    assert_eq!(status.last_error.as_deref(), Some("bundle rename failed"));
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Failed as i32)
    );
    assert!(
        !settle_desktop_handoff(&fx.daemon, &update_id)
            .await
            .expect("late settle"),
        "a failed apply never settles as completed"
    );
    fx.status().await;
    assert!(!failed_marker.exists(), "the settled marker is swept");

    // A newer desktop apply supersedes the earlier one's receipt.
    let (superseded_cid, _) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    let (desktop_cid, _) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    assert_eq!(
        fx.receipt_phase(&superseded_cid).await,
        Some(v1::ReceiptPhase::Failed as i32)
    );
    assert_eq!(
        fx.receipt_phase(&desktop_cid).await,
        Some(v1::ReceiptPhase::Accepted as i32)
    );

    // A daemon apply drops the pending desktop handoff and fails its receipt.
    fx.apply(v1::UpdateApplyTarget::Daemon).await;
    assert_eq!(
        fx.receipt_phase(&desktop_cid).await,
        Some(v1::ReceiptPhase::Failed as i32)
    );
    fx.daemon.shutdown();
}

#[tokio::test]
async fn cancelling_a_desktop_apply_fails_its_receipt() {
    let fx = staged_desktop_fixture("receipt-cancel", 74).await;
    let (cid, _) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    let cancel = fx
        .daemon
        .submit(
            &fx.owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&fx.owner, fx.daemon.environment_id()),
                version: None,
            },
        )
        .await
        .expect("cancel");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(fx.state_dir()).await;
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Failed as i32)
    );
    assert!(!fx.updates().join(DESKTOP_HANDOFF_FILE).exists());
    fx.daemon.shutdown();
}

#[tokio::test]
async fn a_publish_failure_clears_once_recovery_materializes_the_handoff() {
    let fx = staged_desktop_fixture("publish-error", 75).await;
    // A directory squatting on the handoff path makes the post-commit publish fail.
    let handoff_path = fx.updates().join(DESKTOP_HANDOFF_FILE);
    std::fs::create_dir(&handoff_path).expect("squat handoff path");
    let (_, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;

    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert!(
        status
            .last_error
            .as_deref()
            .is_some_and(|err| err.contains("desktop handoff publish failed")),
        "publish failure is surfaced: {:?}",
        status.last_error
    );

    std::fs::remove_dir(&handoff_path).expect("clear squatter");
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert_eq!(status.active_update_id.as_deref(), Some(update_id.as_str()));
    assert_eq!(
        status.last_error, None,
        "recovery made the publish failure obsolete"
    );
    assert!(handoff_path.is_file(), "recovery materialized the handoff");
    fx.daemon.shutdown();
}

#[tokio::test]
async fn update_status_alone_reconciles_stale_handoff_state() {
    let fx = staged_desktop_fixture("status-reconcile", 76).await;
    let handoff_path = fx.updates().join(DESKTOP_HANDOFF_FILE);
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    let record = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim")
        .expect("handoff")
        .complete()
        .await
        .expect("complete");
    assert_eq!(record.update_id, update_id);

    // (c) A stale copy reappearing after completion is removed while status settles the apply.
    std::fs::write(&handoff_path, serde_json::to_vec(&record).expect("json")).expect("plant");
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(!handoff_path.exists());
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Completed as i32)
    );

    // (a) A stale handoff with nothing pending.
    std::fs::write(&handoff_path, serde_json::to_vec(&record).expect("json")).expect("plant");
    fx.status().await;
    assert!(!handoff_path.exists());

    // (b) A dead claim left by a crashed supervisor.
    let orphan = fx
        .updates()
        .join(format!("{DESKTOP_HANDOFF_CLAIM_PREFIX}orphan"));
    std::fs::write(&orphan, serde_json::to_vec(&record).expect("json")).expect("plant claim");
    fx.status().await;
    assert!(!orphan.exists());

    // (d) Nothing is touched while another process holds the handoff lock.
    std::fs::write(&handoff_path, serde_json::to_vec(&record).expect("json")).expect("plant");
    let lock = fx.hold_handoff_lock();
    let status = tokio::time::timeout(Duration::from_millis(250), fx.status())
        .await
        .expect("status never waits on the handoff lock");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(handoff_path.exists());
    lock.unlock().expect("release handoff lock");
    drop(lock);
    fx.status().await;
    assert!(!handoff_path.exists());
    fx.daemon.shutdown();
}

#[tokio::test]
async fn cancelling_another_version_keeps_the_pending_desktop_handoff() {
    let fx = staged_desktop_fixture("cancel-other-version", 77).await;
    let (signing_key, _) = test_keypair(77);
    let newer = b"desktop-bundle-newer".to_vec();
    *fx._server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.8.0",
        CURRENT_SCHEMA_VERSION,
        &format!("{}/akort-release.tar.gz", fx._server.base_url),
        &sha256_hex(&newer),
        newer.len() as u64,
    );
    let check = fx
        .daemon
        .submit(
            &fx.owner,
            v1::CheckForUpdateRequest {
                meta: cmd_meta(&fx.owner, fx.daemon.environment_id()),
                manifest_url: Some(format!("{}/release-manifest.json", fx._server.base_url)),
            },
        )
        .await
        .expect("check newer");
    assert_eq!(check.phase, Some(v1::ReceiptPhase::Completed as i32));
    let (cid, update_id) = fx.apply(v1::UpdateApplyTarget::DesktopOnly).await;
    let status = fx.status().await;
    assert_eq!(
        status.available.as_ref().map(|c| c.version.as_str()),
        Some("1.8.0")
    );
    assert_eq!(
        status.staged.as_ref().map(|c| c.version.as_str()),
        Some(DESKTOP_VERSION)
    );

    let cancel = fx
        .daemon
        .submit(
            &fx.owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&fx.owner, fx.daemon.environment_id()),
                version: Some("1.8.0".into()),
            },
        )
        .await
        .expect("cancel other version");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(fx.state_dir()).await;

    let status = fx.status().await;
    assert!(
        status.available.is_none(),
        "the cancelled version is cleared"
    );
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert_eq!(status.active_update_id.as_deref(), Some(update_id.as_str()));
    assert_eq!(
        status.pending_target,
        Some(v1::UpdateApplyTarget::DesktopOnly as i32)
    );
    assert_eq!(
        fx.receipt_phase(&cid).await,
        Some(v1::ReceiptPhase::Accepted as i32)
    );

    let completed = claim_desktop_handoff(fx.state_dir())
        .await
        .expect("claim")
        .expect("the surviving handoff stays claimable")
        .complete()
        .await
        .expect("complete");
    assert_eq!(completed.update_id, update_id);
    assert_eq!(completed.version, DESKTOP_VERSION);
    let status = fx.status().await;
    assert_eq!(status.phase, Some(v1::UpdatePhase::Idle as i32));
    let receipt = fx.receipt(&cid).await;
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(receipt.result.expect("update ref").id, update_id);
    fx.daemon.shutdown();
}

#[tokio::test]
async fn cancelling_everything_removes_a_corrupt_desktop_handoff() {
    let fx = staged_desktop_fixture("cancel-corrupt", 78).await;
    let handoff_path = fx.updates().join(DESKTOP_HANDOFF_FILE);
    std::fs::write(&handoff_path, b"{not json").expect("plant corrupt handoff");
    let cancel = fx
        .daemon
        .submit(
            &fx.owner,
            v1::CancelUpdateRequest {
                meta: cmd_meta(&fx.owner, fx.daemon.environment_id()),
                version: None,
            },
        )
        .await
        .expect("cancel");
    assert_eq!(cancel.phase, Some(v1::ReceiptPhase::Completed as i32));
    wait_for_post_commit(fx.state_dir()).await;
    assert!(
        !handoff_path.exists(),
        "a corrupt handoff never survives a cancel"
    );
    fx.daemon.shutdown();
}
