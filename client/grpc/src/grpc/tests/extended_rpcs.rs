//! Extended unary RPC dispatch, auth retry, and upload cap tests.

use std::convert::Infallible;

use parking_lot::Mutex;
use prost::Message;
use prost::bytes::{Buf, BufMut};
use tonic::codegen::{BoxFuture, Service, http};

use super::*;
use crate::client::grpc_path;

const DECODE_LIMIT: usize = crate::client::MAX_UPLOAD_ARTIFACT_BYTES + 128 * 1024;

struct RawEncoder;
struct RawDecoder;
struct RawCodec;

impl tonic::codec::Encoder for RawEncoder {
    type Item = Vec<u8>;
    type Error = tonic::Status;

    fn encode(
        &mut self,
        item: Vec<u8>,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), tonic::Status> {
        dst.put_slice(&item);
        Ok(())
    }
}

impl tonic::codec::Decoder for RawDecoder {
    type Item = Vec<u8>;
    type Error = tonic::Status;

    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<Vec<u8>>, tonic::Status> {
        Ok(Some(src.copy_to_bytes(src.remaining()).to_vec()))
    }
}

impl tonic::codec::Codec for RawCodec {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = RawEncoder;
    type Decoder = RawDecoder;

    fn encoder(&mut self) -> RawEncoder {
        RawEncoder
    }

    fn decoder(&mut self) -> RawDecoder {
        RawDecoder
    }
}

#[derive(Clone, Debug)]
struct Call {
    path: String,
    actor: Option<String>,
    device: Option<String>,
    credential: Option<String>,
    body: Vec<u8>,
}

#[derive(Clone, Default)]
struct Recorder {
    calls: Arc<Mutex<Vec<Call>>>,
    reject_credential: Arc<Mutex<Option<String>>>,
}

macro_rules! reply_bytes {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        fn reply_bytes(path: &str) -> Vec<u8> {
            $($(
                if grpc_path(stringify!($method)).as_deref() == Some(path) {
                    return v1::$resp::default().encode_to_vec();
                }
            )*)*
            panic!("no reply for {path}")
        }
    };
}
crate::client::for_each_extended_unary_rpc!(reply_bytes);

struct Handler {
    recorder: Recorder,
    path: String,
}

impl tonic::server::UnaryService<Vec<u8>> for Handler {
    type Response = Vec<u8>;
    type Future = BoxFuture<tonic::Response<Vec<u8>>, tonic::Status>;

    fn call(&mut self, request: tonic::Request<Vec<u8>>) -> Self::Future {
        let header = |name: &str| {
            request
                .metadata()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let call = Call {
            path: self.path.clone(),
            actor: header(ACTOR_HEADER),
            device: header(DEVICE_HEADER),
            credential: header(CREDENTIAL_HEADER),
            body: request.into_inner(),
        };
        let rejected = self
            .recorder
            .reject_credential
            .lock()
            .as_deref()
            .is_some_and(|bad| call.credential.as_deref() == Some(bad));
        let reply = (!rejected).then(|| reply_bytes(&call.path));
        self.recorder.calls.lock().push(call);
        Box::pin(async move {
            reply
                .map(tonic::Response::new)
                .ok_or_else(|| tonic::Status::unauthenticated("stale token"))
        })
    }
}

#[derive(Clone)]
struct Fake<const SERVICE: u8>(Recorder);

impl tonic::server::NamedService for Fake<0> {
    const NAME: &'static str = "akort.v1.DocsService";
}
impl tonic::server::NamedService for Fake<1> {
    const NAME: &'static str = "akort.v1.ArtifactService";
}
impl tonic::server::NamedService for Fake<2> {
    const NAME: &'static str = "akort.v1.MissionService";
}
impl tonic::server::NamedService for Fake<3> {
    const NAME: &'static str = "akort.v1.EnvironmentService";
}
impl tonic::server::NamedService for Fake<4> {
    const NAME: &'static str = "akort.v1.ScheduleService";
}
impl tonic::server::NamedService for Fake<5> {
    const NAME: &'static str = "akort.v1.ProjectService";
}
impl tonic::server::NamedService for Fake<6> {
    const NAME: &'static str = "akort.v1.PlanService";
}
impl tonic::server::NamedService for Fake<7> {
    const NAME: &'static str = "akort.v1.ActivityService";
}
impl tonic::server::NamedService for Fake<8> {
    const NAME: &'static str = "akort.v1.RoutingService";
}

impl<const SERVICE: u8> Service<http::Request<tonic::body::Body>> for Fake<SERVICE> {
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Infallible>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let handler = Handler {
            recorder: self.0.clone(),
            path: request.uri().path().to_owned(),
        };
        Box::pin(async move {
            let mut grpc =
                tonic::server::Grpc::new(RawCodec).max_decoding_message_size(DECODE_LIMIT);
            Ok(grpc.unary(handler, request).await)
        })
    }
}

struct Harness {
    recorder: Recorder,
    endpoint: String,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl Drop for Harness {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Harness {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (conn_tx, conn_rx) = mpsc::channel::<Result<tokio::net::TcpStream, std::io::Error>>(8);
        let accept = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                if conn_tx.send(Ok(stream)).await.is_err() {
                    break;
                }
            }
        });
        let recorder = Recorder::default();
        let routes = recorder.clone();
        let server = tokio::spawn(async move {
            let _ = tonic::transport::Server::builder()
                .add_service(Fake::<0>(routes.clone()))
                .add_service(Fake::<1>(routes.clone()))
                .add_service(Fake::<2>(routes.clone()))
                .add_service(Fake::<3>(routes.clone()))
                .add_service(Fake::<4>(routes.clone()))
                .add_service(Fake::<5>(routes.clone()))
                .add_service(Fake::<6>(routes.clone()))
                .add_service(Fake::<7>(routes.clone()))
                .add_service(Fake::<8>(routes))
                .serve_with_incoming(ReceiverStream::new(conn_rx))
                .await;
        });
        Self {
            recorder,
            endpoint: format!("http://{addr}"),
            tasks: [accept, server],
        }
    }

    async fn transport(&self, auth: Option<GrpcAuth>) -> GrpcTransport {
        GrpcTransport::connect_with_auth(&self.endpoint, auth)
            .await
            .expect("connect")
    }

    fn calls(&self) -> Vec<Call> {
        self.recorder.calls.lock().clone()
    }
}

macro_rules! call_all {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        async fn call_all(transport: &GrpcTransport) -> Vec<(String, Vec<u8>)> {
            let mut sent = Vec::new();
            $($(
                {
                    let request = v1::$req {
                        ..Default::default()
                    };
                    sent.push((
                        grpc_path(stringify!($method)).unwrap(),
                        request.encode_to_vec(),
                    ));
                    transport
                        .$method(request)
                        .await
                        .unwrap_or_else(|error| panic!("{}: {error:?}", stringify!($method)));
                }
            )*)*
            sent
        }
    };
}
crate::client::for_each_extended_unary_rpc!(call_all);

macro_rules! refuse_all {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        async fn refuse_all(transport: &GrpcTransport) -> usize {
            let mut refused = 0;
            $($(
                assert!(
                    matches!(
                        transport.$method(v1::$req::default()).await,
                        Err(ClientError::InvalidArgument(message)) if message.contains("pairing channel")
                    ),
                    "{}",
                    stringify!($method)
                );
                refused += 1;
            )*)*
            refused
        }
    };
}
crate::client::for_each_extended_unary_rpc!(refuse_all);

#[tokio::test]
async fn every_extended_rpc_reaches_its_path_with_auth_headers() {
    let harness = Harness::start().await;
    let auth = GrpcAuth::owner("desktop-local", "secret-token");
    let transport = harness.transport(Some(auth)).await;
    let sent = call_all(&transport).await;
    assert_eq!(sent.len(), 31);

    let calls = harness.calls();
    assert_eq!(calls.len(), 31);
    for (call, (path, body)) in calls.iter().zip(&sent) {
        assert_eq!(&call.path, path);
        assert_eq!(&call.body, body, "{path}");
        assert_eq!(call.actor.as_deref(), Some("owner"), "{path}");
        assert_eq!(call.device.as_deref(), Some("desktop-local"), "{path}");
        assert_eq!(call.credential.as_deref(), Some("secret-token"), "{path}");
    }
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.path.starts_with("/akort.v1.DocsService/"))
            .count(),
        9
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.path.starts_with("/akort.v1.ScheduleService/"))
            .count(),
        4
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.path.starts_with("/akort.v1.ProjectService/"))
            .count(),
        5
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.path.starts_with("/akort.v1.ArtifactService/"))
            .count(),
        2
    );
    assert_eq!(
        calls
            .iter()
            .filter(|call| call.path == "/akort.v1.RoutingService/StoreAccountSecret")
            .count(),
        1
    );
}

#[tokio::test]
async fn pairing_only_transport_refuses_every_extended_rpc() {
    let mut transport = GrpcTransport::lazy("grpc://127.0.0.1:1").unwrap();
    transport.pairing_only = true;
    assert_eq!(refuse_all(&transport).await, 31);
}

#[tokio::test]
async fn extended_rpc_retries_once_after_token_reload() {
    let dir = std::env::temp_dir().join(format!("akort-extended-auth-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let token_path = dir.join(SESSION_TOKEN_FILE);
    std::fs::write(&token_path, "old-token").unwrap();

    let harness = Harness::start().await;
    *harness.recorder.reject_credential.lock() = Some("old-token".into());
    let auth = GrpcAuth::from_token_file(&token_path, "owner-user", "device-1").unwrap();
    let transport = harness.transport(Some(auth)).await;

    let unchanged = transport
        .docs_upsert(v1::DocsUpsertRequest::default())
        .await;
    assert!(matches!(unchanged, Err(ClientError::Unauthorized(_))));
    assert_eq!(harness.calls().len(), 1, "unchanged token does not retry");

    std::fs::write(&token_path, "new-token").unwrap();
    transport
        .docs_upsert(v1::DocsUpsertRequest::default())
        .await
        .expect("retry succeeds after reload");
    let calls = harness.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[1].credential.as_deref(), Some("old-token"));
    assert_eq!(calls[2].credential.as_deref(), Some("new-token"));
    assert_eq!(calls[2].actor.as_deref(), Some("owner-user"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn upload_artifact_carries_the_daemon_cap_but_not_more() {
    let harness = Harness::start().await;
    let transport = harness.transport(None).await;
    let at_cap = crate::client::upload_artifact_request(
        v1::Target::default(),
        "application/octet-stream",
        "blob.bin",
        vec![7; crate::client::MAX_UPLOAD_ARTIFACT_BYTES],
        None,
        None,
    )
    .unwrap();
    transport
        .upload_artifact(at_cap)
        .await
        .expect("a 16 MiB upload fits the encode cap");
    let calls = harness.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].path, "/akort.v1.ArtifactService/UploadArtifact");

    let over_headroom = v1::UploadArtifactRequest {
        data: vec![7; crate::client::MAX_UPLOAD_ARTIFACT_BYTES + 64 * 1024 + 1],
        ..Default::default()
    };
    assert!(transport.upload_artifact(over_headroom).await.is_err());
    assert_eq!(harness.calls().len(), 1, "oversize request never sent");
}
