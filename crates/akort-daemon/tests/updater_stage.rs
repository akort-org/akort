// SPDX-License-Identifier: AGPL-3.0-only
//! Integration tests for signed release manifest verification, resumable artifact staging,
//! and Owner-only `UpdateService` controls.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon::clock::ManualClock;
use akort_daemon::daemon::{Actor, AkortDaemon, DaemonConfig};
use akort_daemon::error::DaemonError;
use akort_daemon::fixture::{at, ids};
use akort_daemon::updater;
use akort_daemon::updater::control::{
    UpdaterRuntimeOverrides, consume_desktop_handoff, install_runtime_overrides,
    read_desktop_handoff, wait_for_active_stage,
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
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(v1::Target {
            environment_id: env_id.to_owned(),
            ..Default::default()
        }),
        expected_revision: 0,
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
                    // Chunked stream that sends only `first_chunk_len` bytes and terminates early.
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
                // Chunked stream without Content-Length that sends more bytes than declared.
                let chunks: Vec<Result<Bytes, std::io::Error>> = payload
                    .chunks(1024)
                    .map(|c| Ok(Bytes::copy_from_slice(c)))
                    .collect();
                Response::builder()
                    .status(StatusCode::OK)
                    .body(Body::from_stream(tokio_stream::iter(chunks)))
                    .expect("oversized stream response")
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

async fn disable_auto_stage(daemon: &AkortDaemon, owner: &Actor) {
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
fn unprovisioned_release_key_fails_closed_not_unsupported() {
    let err = updater::manifest::verify_manifest_json(b"{}")
        .expect_err("unprovisioned embedded release key must fail closed");
    assert!(
        !matches!(err, DaemonError::Unsupported(_)),
        "expected fail-closed quarantine/validation error, got {err:?}"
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
        14,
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
        14,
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
        current_schema_version: 14,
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
        14,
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
        14,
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

    // 3) Schema below current live SQLite migration version (currently 14).
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.6.0",
        13,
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
        14,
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
        14,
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
async fn oversized_download_and_insecure_redirect_are_rejected() {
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
        14,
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

    // 2) Manifest declares 4096 bytes, but server streams 8192 chunked bytes -> aborted mid-stream.
    *server.state.manifest_bytes.lock() = build_signed_manifest(
        &signing_key,
        "1.4.0",
        14,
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

    // 3) Redirect to non-loopback plain HTTP is rejected.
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
        14,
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
        14,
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

    // Mint the agent token so authz reaches OwnerOnly rather than Unauthenticated.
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

        let err = daemon
            .submit(
                caller,
                v1::CheckForUpdateRequest {
                    meta: meta(),
                    manifest_url: Some(manifest_url.clone()),
                },
            )
            .await
            .expect_err("non-owner CheckForUpdate");
        assert!(matches!(
            err.code(),
            tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
        ));

        let err = daemon
            .submit(
                caller,
                v1::StageUpdateRequest {
                    meta: meta(),
                    version: "1.9.0".into(),
                },
            )
            .await
            .expect_err("non-owner StageUpdate");
        assert!(matches!(
            err.code(),
            tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
        ));

        let err = daemon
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
            .await
            .expect_err("non-owner ApplyUpdate");
        assert!(matches!(
            err.code(),
            tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
        ));

        let err = daemon
            .submit(
                caller,
                v1::CancelUpdateRequest {
                    meta: meta(),
                    version: Some("1.9.0".into()),
                },
            )
            .await
            .expect_err("non-owner CancelUpdate");
        assert!(matches!(
            err.code(),
            tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
        ));

        let err = daemon
            .submit(
                caller,
                v1::SetUpdatePolicyRequest {
                    meta: meta(),
                    policy: Some(v1::UpdatePolicy::default()),
                },
            )
            .await
            .expect_err("non-owner SetUpdatePolicy");
        assert!(matches!(
            err.code(),
            tonic::Code::PermissionDenied | tonic::Code::Unauthenticated
        ));
    }
    assert_eq!(
        server.state.manifest_hits.load(Ordering::SeqCst),
        0,
        "non-owner calls must be rejected before any network I/O"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn desktop_only_apply_writes_verified_handoff_with_zero_daemon_disruption_and_detects_tamper()
{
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
        14,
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

    // Apply desktop-only: writes verified handoff record with 0 daemon disruption.
    let apply_meta = cmd_meta(&owner, daemon.environment_id());
    let apply_req = v1::ApplyUpdateRequest {
        meta: apply_meta,
        version: "1.7.0".into(),
        apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
        drain_mode: None,
        grace_secs: None,
    };
    let apply = daemon
        .submit(&owner, apply_req.clone())
        .await
        .expect("desktop apply");
    assert_eq!(apply.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(
        activation_calls.load(Ordering::SeqCst),
        0,
        "desktop-only apply must never invoke daemon activation"
    );

    // Idempotent replay of the exact same request returns the original receipt without duplicating handoff.
    let replay = daemon
        .submit(&owner, apply_req)
        .await
        .expect("desktop apply replay");
    assert_eq!(replay.phase, Some(v1::ReceiptPhase::Completed as i32));
    assert_eq!(replay.result, apply.result);

    let status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("status while desktop applies");
    assert_eq!(status.phase, Some(v1::UpdatePhase::Applying as i32));
    assert_eq!(
        status.pending_target,
        Some(v1::UpdateApplyTarget::DesktopOnly as i32)
    );
    assert!(status.active_update_id.is_some());

    // Desktop supervisor reads and consumes the verified handoff record.
    let read_rec = read_desktop_handoff(daemon.state_dir())
        .await
        .expect("read handoff")
        .expect("handoff present");
    assert!(!read_rec.daemon_disruption);
    assert_eq!(read_rec.version, "1.7.0");
    assert_eq!(read_rec.sha256, expected_sha);
    assert_eq!(read_rec.size_bytes, payload.len() as u64);

    let consumed = consume_desktop_handoff(daemon.state_dir())
        .await
        .expect("consume handoff")
        .expect("handoff consumed");
    assert_eq!(consumed, read_rec);
    assert!(
        read_desktop_handoff(daemon.state_dir())
            .await
            .expect("empty after consume")
            .is_none()
    );

    // Post-stage disk tampering must be caught before writing a new handoff record!
    let artifact_path = daemon
        .state_dir()
        .join("updates")
        .join("1.7.0")
        .join("artifact.bin");
    let mut tampered = std::fs::read(&artifact_path).expect("read artifact");
    tampered[0] ^= 0x01;
    std::fs::write(&artifact_path, &tampered).expect("tamper artifact");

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
    assert!(
        !daemon
            .state_dir()
            .join("updates")
            .join("desktop-handoff.json")
            .exists(),
        "tampered artifact must never produce a handoff record"
    );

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
    assert!(!daemon.state_dir().join("updates").join("1.7.0").exists());
    let final_status = daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("final status");
    assert_eq!(final_status.phase, Some(v1::UpdatePhase::Idle as i32));
    assert!(final_status.staged.is_none());
    daemon.shutdown();
}

#[tokio::test]
async fn daemon_apply_hands_verified_candidate_to_updater_activate() {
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
        14,
        &artifact_url,
        &expected_sha,
        payload.len() as u64,
    );

    // Phase 1: Without an activation hook, daemon ApplyUpdate verifies the candidate and
    // calls the real `updater::activate::begin_daemon_activation` (currently stub -> Unsupported).
    {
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

        // Unstaged version is rejected with NotFound before reaching updater::activate.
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

        let real_stub = daemon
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
            .expect("daemon apply to activate stub");
        assert_eq!(real_stub.phase, Some(v1::ReceiptPhase::Rejected as i32));
        assert_eq!(
            real_stub.issue.and_then(|i| i.code),
            Some(v1::IssueCode::Unsupported as i32)
        );
    }

    // Phase 2: With activation succeeding, daemon ApplyUpdate hands the verified ActivationPlan
    // and commits UpdatePhase::Draining with UpdateApplyTarget::Daemon.
    let handed_plans = Arc::new(Mutex::new(Vec::new()));
    let handed_plans_hook = handed_plans.clone();
    {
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

        let apply = daemon
            .submit(
                &owner,
                v1::ApplyUpdateRequest {
                    meta: cmd_meta(&owner, daemon.environment_id()),
                    version: "1.8.0".into(),
                    apply_target: Some(v1::UpdateApplyTarget::Daemon as i32),
                    drain_mode: Some(v1::UpdateDrainMode::HibernateNow as i32),
                    grace_secs: Some(15),
                },
            )
            .await
            .expect("daemon apply");
        assert_eq!(apply.phase, Some(v1::ReceiptPhase::Accepted as i32));
    }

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
    assert!(status.active_update_id.is_some());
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
