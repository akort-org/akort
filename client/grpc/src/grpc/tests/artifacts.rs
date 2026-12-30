//! Artifact streaming, auth retry, and integrity tests.

use std::sync::Arc;

use parking_lot::Mutex;

use super::*;
use akort_rpc::v1::artifact_service_server::{ArtifactService, ArtifactServiceServer};

type Recorded = Arc<Mutex<Vec<ArtifactCall>>>;

#[derive(Clone, Debug, PartialEq)]
struct ArtifactCall {
    actor: Option<String>,
    device: Option<String>,
    credential: Option<String>,
    request: v1::FetchArtifactRequest,
}

enum Reply {
    Unauthenticated,
    Chunks(Vec<v1::ArtifactChunk>),
    ChunksThenStatus(Vec<v1::ArtifactChunk>, tonic::Status),
    Stalled {
        first: v1::ArtifactChunk,
        closed: Arc<tokio::sync::Notify>,
    },
}

#[derive(Clone)]
struct FakeArtifact {
    calls: Recorded,
    respond: Arc<dyn Fn(&ArtifactCall) -> Reply + Send + Sync>,
}

impl FakeArtifact {
    fn new(respond: impl Fn(&ArtifactCall) -> Reply + Send + Sync + 'static) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            respond: Arc::new(respond),
        }
    }

    fn calls(&self) -> Vec<ArtifactCall> {
        self.calls.lock().clone()
    }
}

#[tonic::async_trait]
impl ArtifactService for FakeArtifact {
    type FetchArtifactStream =
        tokio_stream::wrappers::ReceiverStream<Result<v1::ArtifactChunk, tonic::Status>>;

    async fn fetch_artifact(
        &self,
        request: tonic::Request<v1::FetchArtifactRequest>,
    ) -> Result<tonic::Response<Self::FetchArtifactStream>, tonic::Status> {
        let get = |name: &str| {
            request
                .metadata()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let call = ArtifactCall {
            actor: get(ACTOR_HEADER),
            device: get(DEVICE_HEADER),
            credential: get(CREDENTIAL_HEADER),
            request: request.into_inner(),
        };
        let reply = (self.respond)(&call);
        self.calls.lock().push(call);
        match reply {
            Reply::Unauthenticated => Err(tonic::Status::unauthenticated("stale token")),
            Reply::Chunks(chunks) => {
                let (tx, rx) = mpsc::channel(chunks.len().max(1));
                for chunk in chunks {
                    tx.send(Ok(chunk))
                        .await
                        .map_err(|_| tonic::Status::internal("closed"))?;
                }
                Ok(tonic::Response::new(ReceiverStream::new(rx)))
            }
            Reply::ChunksThenStatus(chunks, status) => {
                let (tx, rx) = mpsc::channel(chunks.len() + 1);
                for chunk in chunks {
                    tx.send(Ok(chunk))
                        .await
                        .map_err(|_| tonic::Status::internal("closed"))?;
                }
                let _ = tx.send(Err(status)).await;
                Ok(tonic::Response::new(ReceiverStream::new(rx)))
            }
            Reply::Stalled { first, closed } => {
                let (tx, rx) = mpsc::channel(1);
                tx.send(Ok(first))
                    .await
                    .map_err(|_| tonic::Status::internal("closed"))?;
                tokio::spawn(async move {
                    tx.closed().await;
                    closed.notify_one();
                });
                Ok(tonic::Response::new(ReceiverStream::new(rx)))
            }
        }
    }

    async fn upload_artifact(
        &self,
        _request: tonic::Request<v1::UploadArtifactRequest>,
    ) -> Result<tonic::Response<v1::UploadArtifactResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("fake"))
    }

    async fn render_design_preview(
        &self,
        _request: tonic::Request<v1::RenderDesignPreviewRequest>,
    ) -> Result<tonic::Response<v1::RenderDesignPreviewResponse>, tonic::Status>
    {
        Err(tonic::Status::unimplemented("fake"))
    }
}

struct ArtifactTestServer {
    endpoint: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<()>,
    accept: tokio::task::JoinHandle<()>,
}

impl ArtifactTestServer {
    async fn start(fake: FakeArtifact) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (conn_tx, conn_rx) =
            mpsc::channel::<Result<tokio::net::TcpStream, std::io::Error>>(8);
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if conn_tx.send(Ok(stream)).await.is_err() {
                    break;
                }
            }
        });
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(ArtifactServiceServer::new(fake))
                .serve_with_incoming_shutdown(ReceiverStream::new(conn_rx), async move {
                    let _ = stop_rx.await;
                })
                .await;
        });
        Self {
            endpoint: format!("http://{addr}"),
            stop: Some(stop_tx),
            server,
            accept,
        }
    }

    async fn transport(&self, auth: Option<GrpcAuth>) -> GrpcTransport {
        GrpcTransport::connect_with_auth(&self.endpoint, auth)
            .await
            .expect("connect")
    }

    async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.accept.abort();
        let _ = self.server.await;
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&akort_mesh::canon::sha256(bytes))
}

fn chunk(
    offset: u64,
    data: &[u8],
    final_chunk: bool,
    total_bytes: u64,
    sha256: &str,
) -> v1::ArtifactChunk {
    v1::ArtifactChunk {
        offset,
        data: data.to_vec(),
        final_chunk,
        total_bytes,
        sha256: sha256.to_owned(),
    }
}

async fn drain(mut stream: ArtifactStream) -> Vec<Result<v1::ArtifactChunk, ClientError>> {
    let mut items = Vec::new();
    while let Some(item) = stream.next().await {
        items.push(item);
    }
    items
}

fn assert_incompatible_after(
    items: &[Result<v1::ArtifactChunk, ClientError>],
    fragment: &str,
) {
    let Some((last, earlier)) = items.split_last() else {
        panic!("expected an error, got no items");
    };
    let Err(ClientError::IncompatibleProtocol(message)) = last else {
        panic!("expected final IncompatibleProtocol error, got {items:?}");
    };
    assert!(
        message.contains(fragment),
        "expected `{fragment}` in `{message}`"
    );
    assert!(
        !earlier.iter().any(Result::is_err),
        "stream yielded more items after an error: {items:?}"
    );
}

#[tokio::test]
async fn fetch_artifact_sends_auth_headers_and_retries_once_after_token_reload() {
    let dir =
        std::env::temp_dir().join(format!("akort-artifact-auth-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let token_path = dir.join(SESSION_TOKEN_FILE);
    std::fs::write(&token_path, "old-token").unwrap();

    let payload = b"hello artifact";
    let sha = sha256_hex(payload);
    let expected_payload = payload.to_vec();
    let reply_payload = expected_payload.clone();
    let fake = FakeArtifact::new(move |call| {
        if call.credential.as_deref() == Some("new-token") {
            Reply::Chunks(vec![chunk(
                0,
                &reply_payload,
                true,
                reply_payload.len() as u64,
                &sha,
            )])
        } else {
            Reply::Unauthenticated
        }
    });
    let server = ArtifactTestServer::start(fake.clone()).await;
    let auth = GrpcAuth::from_token_file(&token_path, "owner-user", "device-1").unwrap();
    let transport = server.transport(Some(auth)).await;
    std::fs::write(&token_path, "new-token").unwrap();

    let request = v1::FetchArtifactRequest {
        artifact_id: "art-1".into(),
        ..Default::default()
    };
    let stream = transport
        .fetch_artifact(request.clone())
        .await
        .expect("retry succeeds after reload");
    let items = drain(stream).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].as_ref().unwrap().data, expected_payload);

    let calls = fake.calls();
    assert_eq!(calls.len(), 2, "expected one authenticated retry");
    assert_eq!(calls[0].actor.as_deref(), Some("owner-user"));
    assert_eq!(calls[0].device.as_deref(), Some("device-1"));
    assert_eq!(calls[0].credential.as_deref(), Some("old-token"));
    assert_eq!(calls[0].request, request);
    assert_eq!(calls[1].actor.as_deref(), Some("owner-user"));
    assert_eq!(calls[1].device.as_deref(), Some("device-1"));
    assert_eq!(calls[1].credential.as_deref(), Some("new-token"));
    assert_eq!(calls[1].request, request);

    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fetch_artifact_retries_at_most_once() {
    let dir =
        std::env::temp_dir().join(format!("akort-artifact-auth-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let token_path = dir.join(SESSION_TOKEN_FILE);
    std::fs::write(&token_path, "old-token").unwrap();
    let fake = FakeArtifact::new(|_| Reply::Unauthenticated);
    let server = ArtifactTestServer::start(fake.clone()).await;
    let auth =
        GrpcAuth::from_token_file(&token_path, DEFAULT_OWNER_ACTOR, "device-1").unwrap();
    let transport = server.transport(Some(auth)).await;
    let result = transport.fetch_artifact(Default::default()).await;
    assert!(matches!(result, Err(ClientError::Unauthorized(_))));
    assert_eq!(fake.calls().len(), 1, "unchanged token does not retry");

    std::fs::write(&token_path, "still-wrong-token").unwrap();
    let result = transport.fetch_artifact(Default::default()).await;
    assert!(matches!(result, Err(ClientError::Unauthorized(_))));
    assert_eq!(fake.calls().len(), 3, "retry happens once per call");
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn fetch_artifact_rejects_pairing_only_malformed_and_zero_caps() {
    let mut transport = GrpcTransport::lazy("grpc://127.0.0.1:1").unwrap();
    transport.pairing_only = true;
    assert!(matches!(
        transport.fetch_artifact(Default::default()).await,
        Err(ClientError::InvalidArgument(message)) if message.contains("pairing channel")
    ));
    assert!(matches!(
        transport
            .fetch_artifact_bytes(Default::default(), DEFAULT_MAX_ARTIFACT_TOTAL_BYTES)
            .await,
        Err(ClientError::InvalidArgument(message)) if message.contains("pairing channel")
    ));

    let transport = GrpcTransport::lazy("grpc://127.0.0.1:1").unwrap();
    assert!(matches!(
        transport
            .fetch_artifact_with_limits(Default::default(), 0, 1)
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        transport
            .fetch_artifact_with_limits(Default::default(), 1, 0)
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        transport
            .fetch_artifact(v1::FetchArtifactRequest {
                expected_sha256: "not-a-sha".into(),
                ..Default::default()
            })
            .await,
        Err(ClientError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn fetch_artifact_streams_valid_chunks_and_bytes() {
    let payload = b"alpha-beta-gamma-delta";
    let sha = sha256_hex(payload);
    let chunks = vec![
        chunk(0, &payload[..5], false, payload.len() as u64, &sha),
        chunk(5, &payload[5..10], false, payload.len() as u64, &sha),
        chunk(10, &payload[10..], true, payload.len() as u64, &sha),
    ];
    let fake = FakeArtifact::new(move |_| Reply::Chunks(chunks.clone()));
    let server = ArtifactTestServer::start(fake).await;
    let transport = server
        .transport(Some(GrpcAuth::owner("desktop-local", "secret-token")))
        .await;
    let request = v1::FetchArtifactRequest {
        artifact_id: "artifact-1".into(),
        expected_sha256: sha.clone(),
        ..Default::default()
    };

    let items = drain(transport.fetch_artifact(request.clone()).await.unwrap()).await;
    assert_eq!(items.len(), 3);
    let joined: Vec<u8> = items
        .into_iter()
        .flat_map(|item| item.unwrap().data)
        .collect();
    assert_eq!(joined, payload);

    let bytes = transport
        .fetch_artifact_bytes(request, DEFAULT_MAX_ARTIFACT_TOTAL_BYTES)
        .await
        .unwrap();
    assert_eq!(bytes, payload);
    server.shutdown().await;
}

#[tokio::test]
async fn fetch_artifact_bytes_rejects_digest_mismatch_for_whole_fetch() {
    let payload = b"tampered payload bytes";
    let declared_sha = sha256_hex(b"the real payload bytes");
    let chunks = vec![chunk(0, payload, true, payload.len() as u64, &declared_sha)];
    let fake = FakeArtifact::new(move |_| Reply::Chunks(chunks.clone()));
    let server = ArtifactTestServer::start(fake).await;
    let transport = server.transport(None).await;
    let result = transport
        .fetch_artifact_bytes(Default::default(), DEFAULT_MAX_ARTIFACT_TOTAL_BYTES)
        .await;
    assert!(
        matches!(&result, Err(ClientError::IncompatibleProtocol(message)) if message.contains("sha256 mismatch")),
        "{result:?}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn fetch_artifact_fails_closed_on_oversize_chunk_and_total() {
    let payload = b"0123456789";
    let sha = sha256_hex(payload);
    let fake = FakeArtifact::new(move |_| {
        Reply::Chunks(vec![
            chunk(0, payload, false, payload.len() as u64, &sha),
            chunk(payload.len() as u64, b"", true, payload.len() as u64, &sha),
        ])
    });
    let server = ArtifactTestServer::start(fake).await;
    let transport = server.transport(None).await;

    let items = drain(
        transport
            .fetch_artifact_with_limits(Default::default(), 4, 64)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(items.len(), 1, "oversize chunk terminates the stream");
    assert_incompatible_after(&items, "exceeds cap 4");

    let items = drain(
        transport
            .fetch_artifact_with_limits(Default::default(), 64, 9)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        items.len(),
        1,
        "oversize declared total terminates the stream"
    );
    assert_incompatible_after(&items, "exceeds cap 9");
    server.shutdown().await;
}

#[tokio::test]
async fn fetch_artifact_fails_closed_on_oversize_cumulative_total() {
    let whole = b"012345678";
    let sha = sha256_hex(&whole[..8]);
    let chunks = vec![
        chunk(0, &whole[..5], false, 8, &sha),
        chunk(5, &whole[5..], true, 8, &sha),
    ];
    let fake = FakeArtifact::new(move |_| Reply::Chunks(chunks.clone()));
    let server = ArtifactTestServer::start(fake).await;
    let transport = server.transport(None).await;
    let items = drain(
        transport
            .fetch_artifact_with_limits(Default::default(), 64, 8)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        items.len(),
        2,
        "valid chunk precedes the oversize cumulative failure"
    );
    assert_eq!(items[0].as_ref().unwrap().data, &whole[..5]);
    assert_incompatible_after(&items[1..], "received 9 bytes");
    server.shutdown().await;
}

#[test]
fn validate_artifact_chunk_enforces_cumulative_cap() {
    let sha = sha256_hex(b"hi");
    let mut state = ArtifactStreamState {
        expected_offset: 0,
        total_bytes: None,
        sha256: None,
        received_bytes: 7,
        final_seen: false,
    };
    let error =
        validate_artifact_chunk(chunk(0, b"hi", true, 2, &sha), "", 8, 8, &mut state)
            .unwrap_err();
    assert!(
        matches!(&error, ClientError::IncompatibleProtocol(message) if message.contains("received 9 bytes")),
        "{error:?}"
    );
}

#[tokio::test]
async fn fetch_artifact_fails_closed_on_protocol_violations() {
    let whole = b"abcd";
    let whole_sha = sha256_hex(whole);
    let other_sha = sha256_hex(b"other");
    type ArtifactViolationCase<'a> = (
        String,
        Vec<v1::ArtifactChunk>,
        usize,
        &'a str,
        Option<String>,
    );
    let cases: Vec<ArtifactViolationCase<'_>> = vec![
        (
            "expected_sha256 mismatch".into(),
            vec![chunk(0, whole, true, 4, &other_sha)],
            1,
            "expected_sha256",
            Some(whole_sha.clone()),
        ),
        (
            "non-contiguous offset".into(),
            vec![
                chunk(0, &whole[..2], false, 4, &whole_sha),
                chunk(3, &whole[3..], true, 4, &whole_sha),
            ],
            2,
            "not contiguous",
            None,
        ),
        (
            "empty non-final chunk".into(),
            vec![chunk(0, b"", false, 4, &whole_sha)],
            1,
            "empty non-final",
            None,
        ),
        (
            "trailing chunk after final_chunk".into(),
            vec![
                chunk(0, &whole[..2], true, 2, &whole_sha),
                chunk(2, b"", true, 2, &whole_sha),
            ],
            1,
            "after final_chunk",
            None,
        ),
        (
            "truncated stream".into(),
            vec![chunk(0, whole, false, 4, &whole_sha)],
            2,
            "before final_chunk",
            None,
        ),
    ];
    for (name, chunks, expected_len, fragment, expected_sha256) in cases {
        let fake = FakeArtifact::new(move |_| Reply::Chunks(chunks.clone()));
        let server = ArtifactTestServer::start(fake).await;
        let transport = server.transport(None).await;
        let items = drain(
            transport
                .fetch_artifact(v1::FetchArtifactRequest {
                    expected_sha256: expected_sha256.unwrap_or_default(),
                    ..Default::default()
                })
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(items.len(), expected_len, "{name}: {items:?}");
        let last = items.last().unwrap();
        match name.as_str() {
            "truncated stream" => {
                assert!(
                    matches!(last, Err(ClientError::Transport(message)) if message.contains(fragment)),
                    "{name}: {last:?}"
                );
            }
            _ => assert_incompatible_after(&items, fragment),
        }
        server.shutdown().await;
    }
}

#[tokio::test]
async fn corrupted_payload_with_matching_header_fails_closed_in_stream_and_bytes() {
    let whole = b"the real payload bytes";
    let correct_sha = sha256_hex(whole);
    let corrupted = b"the fake payload bytes";
    let chunks = vec![chunk(
        0,
        corrupted,
        true,
        corrupted.len() as u64,
        &correct_sha,
    )];
    let fake = FakeArtifact::new(move |_| Reply::Chunks(chunks.clone()));
    let server = ArtifactTestServer::start(fake).await;
    let transport = server.transport(None).await;

    let items = drain(transport.fetch_artifact(Default::default()).await.unwrap()).await;
    assert_eq!(
        items.len(),
        1,
        "final chunk must not be released: {items:?}"
    );
    assert_incompatible_after(&items, "sha256 mismatch");

    let result = transport
        .fetch_artifact_bytes(Default::default(), DEFAULT_MAX_ARTIFACT_TOTAL_BYTES)
        .await;
    assert!(
        matches!(&result, Err(ClientError::IncompatibleProtocol(message)) if message.contains("sha256 mismatch")),
        "{result:?}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn trailing_chunk_and_trailing_status_after_final_chunk_fail_closed_without_releasing_final()
 {
    let payload = b"abcd";
    let sha = sha256_hex(payload);
    let cases: Vec<(&str, Reply)> = vec![
        (
            "trailing chunk",
            Reply::Chunks(vec![
                chunk(0, payload, true, 4, &sha),
                chunk(4, b"", true, 4, &sha),
            ]),
        ),
        (
            "trailing status",
            Reply::ChunksThenStatus(
                vec![chunk(0, payload, true, 4, &sha)],
                tonic::Status::unavailable("late error"),
            ),
        ),
    ];
    for (name, reply) in cases {
        let reply = reply;
        let fake = FakeArtifact::new(move |_| match &reply {
            Reply::Chunks(chunks) => Reply::Chunks(chunks.clone()),
            Reply::ChunksThenStatus(chunks, status) => {
                Reply::ChunksThenStatus(chunks.clone(), status.clone())
            }
            _ => unreachable!(),
        });
        let server = ArtifactTestServer::start(fake).await;
        let transport = server.transport(None).await;
        let items =
            drain(transport.fetch_artifact(Default::default()).await.unwrap()).await;
        assert_eq!(items.len(), 1, "{name}: no final chunk released: {items:?}");
        assert!(
            items[0].is_err(),
            "{name}: expected error only, got {items:?}"
        );
        if name == "trailing chunk" {
            assert_incompatible_after(&items, "after final_chunk");
        } else {
            assert!(
                matches!(&items[0], Err(ClientError::Transport(message)) if message.contains("Unavailable")),
                "{name}: {items:?}"
            );
        }
        server.shutdown().await;
    }
}

#[tokio::test]
async fn empty_artifact_succeeds_in_stream_and_bytes() {
    let sha = sha256_hex(b"");
    let chunks = vec![chunk(0, b"", true, 0, &sha)];
    let fake = FakeArtifact::new(move |_| Reply::Chunks(chunks.clone()));
    let server = ArtifactTestServer::start(fake).await;
    let transport = server.transport(None).await;
    let items = drain(transport.fetch_artifact(Default::default()).await.unwrap()).await;
    assert_eq!(items.len(), 1);
    let yielded = items[0].as_ref().unwrap();
    assert!(yielded.final_chunk && yielded.data.is_empty());
    let bytes = transport
        .fetch_artifact_bytes(Default::default(), DEFAULT_MAX_ARTIFACT_TOTAL_BYTES)
        .await
        .unwrap();
    assert!(bytes.is_empty());
    server.shutdown().await;
}

#[tokio::test]
async fn resumed_fetch_rejects_offset_requires_prefix_and_verifies_full_digest() {
    let whole = b"prefix-and-tail-bytes";
    let prefix = &whole[..6];
    let tail = &whole[6..];
    let sha = sha256_hex(whole);
    let tail_chunks = vec![chunk(6, tail, true, whole.len() as u64, &sha)];
    let fake = FakeArtifact::new(move |_| Reply::Chunks(tail_chunks.clone()));
    let server = ArtifactTestServer::start(fake).await;
    let transport = server.transport(None).await;

    let resumed = v1::FetchArtifactRequest {
        offset: 6,
        expected_sha256: sha.clone(),
        ..Default::default()
    };
    assert!(matches!(
        transport.fetch_artifact(resumed.clone()).await,
        Err(ClientError::InvalidArgument(message)) if message.contains("requires retained prefix")
    ));
    assert!(matches!(
        transport
            .fetch_artifact_bytes(resumed.clone(), DEFAULT_MAX_ARTIFACT_TOTAL_BYTES)
            .await,
        Err(ClientError::InvalidArgument(message)) if message.contains("requires retained prefix")
    ));
    assert!(matches!(
        transport
            .fetch_artifact_resumed_with_limits(
                resumed.clone(),
                b"short",
                DEFAULT_MAX_ARTIFACT_CHUNK_BYTES,
                DEFAULT_MAX_ARTIFACT_TOTAL_BYTES,
            )
            .await,
        Err(ClientError::InvalidArgument(message)) if message.contains("does not match")
    ));
    assert!(matches!(
        transport
            .fetch_artifact_resumed_with_limits(
                resumed.clone(),
                prefix,
                DEFAULT_MAX_ARTIFACT_CHUNK_BYTES,
                5,
            )
            .await,
        Err(ClientError::InvalidArgument(message)) if message.contains("exceeds cap")
    ));

    let items = drain(
        transport
            .fetch_artifact_resumed_with_limits(
                resumed.clone(),
                prefix,
                DEFAULT_MAX_ARTIFACT_CHUNK_BYTES,
                DEFAULT_MAX_ARTIFACT_TOTAL_BYTES,
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(items.len(), 1);
    let mut joined = prefix.to_vec();
    joined.extend_from_slice(&items[0].as_ref().unwrap().data);
    assert_eq!(joined, whole);

    let bytes = transport
        .fetch_artifact_resumed_bytes(
            resumed.clone(),
            prefix,
            DEFAULT_MAX_ARTIFACT_TOTAL_BYTES,
        )
        .await
        .unwrap();
    assert_eq!(bytes, whole);

    let corrupted_prefix = b"XREFIX";
    let items = drain(
        transport
            .fetch_artifact_resumed_with_limits(
                resumed.clone(),
                corrupted_prefix,
                DEFAULT_MAX_ARTIFACT_CHUNK_BYTES,
                DEFAULT_MAX_ARTIFACT_TOTAL_BYTES,
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        items.len(),
        1,
        "corrupted prefix must not release final chunk: {items:?}"
    );
    assert_incompatible_after(&items, "sha256 mismatch");

    let mut corrupted_tail_data = tail.to_vec();
    corrupted_tail_data[0] ^= 0xff;
    let bad_tail = vec![chunk(
        6,
        &corrupted_tail_data,
        true,
        whole.len() as u64,
        &sha,
    )];
    let bad_fake = FakeArtifact::new(move |_| Reply::Chunks(bad_tail.clone()));
    let bad_server = ArtifactTestServer::start(bad_fake).await;
    let bad_transport = bad_server.transport(None).await;
    let items = drain(
        bad_transport
            .fetch_artifact_resumed_with_limits(
                resumed.clone(),
                prefix,
                DEFAULT_MAX_ARTIFACT_CHUNK_BYTES,
                DEFAULT_MAX_ARTIFACT_TOTAL_BYTES,
            )
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        items.len(),
        1,
        "corrupted tail must not release final chunk: {items:?}"
    );
    assert_incompatible_after(&items, "sha256 mismatch");

    bad_server.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn dropping_artifact_stream_closes_server_sender_promptly() {
    let closed = Arc::new(tokio::sync::Notify::new());
    let payload = b"first-part";
    let sha = sha256_hex(payload);
    let first = chunk(0, &payload[..5], false, payload.len() as u64, &sha);
    let notify = closed.clone();
    let fake = FakeArtifact::new(move |_| Reply::Stalled {
        first: first.clone(),
        closed: notify.clone(),
    });
    let server = ArtifactTestServer::start(fake).await;
    let transport = server.transport(None).await;
    let mut stream = transport.fetch_artifact(Default::default()).await.unwrap();
    let first_item = stream.next().await.expect("first chunk");
    assert!(first_item.is_ok());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), closed.notified())
            .await
            .is_err(),
        "stalled server sender must remain open while client holds stream"
    );
    drop(stream);
    tokio::time::timeout(std::time::Duration::from_secs(5), closed.notified())
        .await
        .expect("server sender channel should close promptly after client drop");
    server.shutdown().await;
}

#[tokio::test]
async fn tonic_decoder_limit_rejects_oversize_wire_message() {
    let payload = vec![7u8; 2048];
    let sha = sha256_hex(&payload);
    let chunks = vec![chunk(0, &payload, true, payload.len() as u64, &sha)];
    let fake = FakeArtifact::new(move |_| Reply::Chunks(chunks.clone()));
    let server = ArtifactTestServer::start(fake).await;
    let transport = server.transport(None).await;
    let mut stream = transport
        .fetch_artifact_with_limits(Default::default(), 4, 64 * 1024)
        .await
        .unwrap();
    let item = stream.next().await.expect("decoder error item");
    let error = item.expect_err("oversize wire message must fail cleanly");
    assert!(
        matches!(&error, ClientError::InvalidArgument(message) | ClientError::Transport(message) if message.contains("decoded message length too large")),
        "{error:?}"
    );
    server.shutdown().await;
}
