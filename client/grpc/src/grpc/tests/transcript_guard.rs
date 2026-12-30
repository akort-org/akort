//! Pre-decode raw attachment guard tests.

use std::convert::Infallible;

use prost::Message;
use prost::bytes::{Buf, BufMut};
use prost::encoding::{WireType, encode_key, encode_varint};
use tonic::codegen::{BoxFuture, Service, http};

use super::*;
use crate::sync::{
    MAX_ATTACHMENT_METADATA_BYTES, MAX_ATTACHMENTS_PER_ITEM,
    MAX_TRANSCRIPT_ATTACHMENTS_BYTES, decode_attachment_proto,
    validate_transcript_attachments,
};

struct RawCodec;
struct RawEncoder;
struct RawDecoder;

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

/// Replays fixed wire bytes, so tests can send what a generated server would never encode.
#[derive(Clone)]
struct Replay(Arc<Vec<Vec<u8>>>);

impl tonic::server::UnaryService<Vec<u8>> for Replay {
    type Response = Vec<u8>;
    type Future = BoxFuture<tonic::Response<Vec<u8>>, tonic::Status>;

    fn call(&mut self, _: tonic::Request<Vec<u8>>) -> Self::Future {
        let body = self.0[0].clone();
        Box::pin(async move { Ok(tonic::Response::new(body)) })
    }
}

impl tonic::server::StreamingService<Vec<u8>> for Replay {
    type Response = Vec<u8>;
    type ResponseStream =
        tokio_stream::Iter<std::vec::IntoIter<Result<Vec<u8>, tonic::Status>>>;
    type Future = BoxFuture<tonic::Response<Self::ResponseStream>, tonic::Status>;

    fn call(&mut self, _: tonic::Request<tonic::Streaming<Vec<u8>>>) -> Self::Future {
        let frames: Vec<_> = self.0.iter().cloned().map(Ok).collect();
        Box::pin(async move { Ok(tonic::Response::new(tokio_stream::iter(frames))) })
    }
}

#[derive(Clone)]
struct RawServer<const STREAMING: bool>(Replay);

impl tonic::server::NamedService for RawServer<false> {
    const NAME: &'static str = "akort.v1.MissionService";
}

impl tonic::server::NamedService for RawServer<true> {
    const NAME: &'static str = "akort.v1.EventStreamService";
}

impl<const STREAMING: bool> Service<http::Request<tonic::body::Body>> for RawServer<STREAMING> {
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Infallible>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let replay = self.0.clone();
        Box::pin(async move {
            let mut grpc = tonic::server::Grpc::new(RawCodec);
            Ok(if STREAMING {
                grpc.streaming(replay, request).await
            } else {
                grpc.unary(replay, request).await
            })
        })
    }
}

struct RawTestServer {
    transport: GrpcTransport,
    tasks: [tokio::task::JoinHandle<()>; 2],
}

impl Drop for RawTestServer {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn serve<const STREAMING: bool>(frames: Vec<Vec<u8>>) -> RawTestServer
where
    RawServer<STREAMING>: tonic::server::NamedService,
{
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
    let service = RawServer::<STREAMING>(Replay(Arc::new(frames)));
    let server = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(ReceiverStream::new(conn_rx))
            .await;
    });
    let transport = GrpcTransport::connect_with_auth(&format!("http://{addr}"), None)
        .await
        .expect("connect");
    RawTestServer {
        transport,
        tasks: [accept, server],
    }
}

fn len_field(field: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_key(field, WireType::LengthDelimited, &mut out);
    encode_varint(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    out
}

fn attachment(id: &str) -> v1::Attachment {
    v1::Attachment {
        id: id.into(),
        media_type: "image/png".into(),
        byte_size: 12,
        sha256: "a".repeat(64),
        name: "shot.png".into(),
        width: Some(10),
        height: Some(20),
        artifact: Some(v1::Ref {
            kind: "artifact".into(),
            id: format!("artifact-{id}"),
            revision: 1,
            environment_id: "env-a".into(),
        }),
    }
}

fn max_attachment(id: &str) -> Vec<u8> {
    let mut spec = attachment(id);
    while spec.encoded_len() < MAX_ATTACHMENT_METADATA_BYTES {
        spec.name.push('n');
    }
    let encoded = spec.encode_to_vec();
    assert_eq!(encoded.len(), MAX_ATTACHMENT_METADATA_BYTES);
    encoded
}

/// A canonical attachment plus an unknown field 15 that prost silently drops on decode.
fn bloated_attachment(id: &str, unknown_bytes: usize) -> Vec<u8> {
    let mut raw = attachment(id).encode_to_vec();
    raw.extend(len_field(15, &vec![0xAB; unknown_bytes]));
    raw
}

fn item(attachments: &[Vec<u8>]) -> Vec<u8> {
    attachments
        .iter()
        .flat_map(|raw| len_field(TRANSCRIPT_ITEM_ATTACHMENTS_FIELD as u32, raw))
        .collect()
}

fn list_response(items: &[Vec<u8>]) -> Vec<u8> {
    items
        .iter()
        .flat_map(|item| len_field(LIST_TRANSCRIPT_ROWS_FIELD as u32, item))
        .collect()
}

fn delta_frame(items: &[Vec<u8>]) -> Vec<u8> {
    let event: Vec<u8> = items
        .iter()
        .flat_map(|item| len_field(EVENT_TRANSCRIPT_ITEM_FIELD as u32, item))
        .collect();
    len_field(
        SERVER_FRAME_DELTA_FIELD as u32,
        &len_field(DELTA_FRAME_EVENT_FIELD as u32, &event),
    )
}

fn attachments(count: usize) -> Vec<Vec<u8>> {
    (0..count)
        .map(|i| attachment(&format!("att-{i}")).encode_to_vec())
        .collect()
}

fn assert_rejected(result: Result<(), String>, fragment: &str) {
    let error = result.expect_err("raw guard must reject");
    assert!(error.contains(fragment), "{error}");
}

fn assert_invalid_argument(error: &ClientError, fragment: &str) {
    assert!(
        matches!(error, ClientError::InvalidArgument(message) if message.contains(fragment)),
        "{error:?}"
    );
}

#[test]
fn unknown_field_bloat_slips_past_prost_and_post_decode_checks() {
    let raw = bloated_attachment("att-0", 4_000);
    assert!(raw.len() > 4_000);
    let decoded = v1::Attachment::decode(raw.as_slice()).expect("prost drops unknown");
    assert_eq!(decoded, attachment("att-0"));
    let row =
        v1::TranscriptItem::decode(item(std::slice::from_ref(&raw)).as_slice()).unwrap();
    assert!(validate_transcript_attachments(&row.attachments).is_ok());

    let refused = decode_attachment_proto(&raw).expect_err("raw cap");
    assert_invalid_argument(&refused, "maximum is 1024");
    let expected = format!(
        "attachment metadata is {} bytes; maximum is 1024",
        raw.len()
    );
    assert_rejected(
        guard_list_transcript_response(&list_response(&[item(std::slice::from_ref(&raw))])),
        &expected,
    );
    assert_rejected(guard_server_frame(&delta_frame(&[item(&[raw])])), &expected);
}

#[derive(Clone)]
struct RawBrowserServer(Replay);

impl tonic::server::NamedService for RawBrowserServer {
    const NAME: &'static str = "akort.v1.BrowserService";
}

impl Service<http::Request<tonic::body::Body>> for RawBrowserServer {
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Infallible>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<tonic::body::Body>) -> Self::Future {
        let replay = self.0.clone();
        Box::pin(async move {
            let mut grpc = tonic::server::Grpc::new(RawCodec);
            Ok(grpc.unary(replay, request).await)
        })
    }
}

async fn serve_browser(frames: Vec<Vec<u8>>) -> RawTestServer {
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
    let service = RawBrowserServer(Replay(Arc::new(frames)));
    let server = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(ReceiverStream::new(conn_rx))
            .await;
    });
    let transport = GrpcTransport::connect_with_auth(&format!("http://{addr}"), None)
        .await
        .expect("connect");
    RawTestServer {
        transport,
        tasks: [accept, server],
    }
}

fn browser_response(attachments: &[Vec<u8>]) -> Vec<u8> {
    attachments
        .iter()
        .flat_map(|raw| len_field(BROWSER_TOOL_RESPONSE_ATTACHMENTS_FIELD as u32, raw))
        .collect()
}

#[tokio::test]
async fn invoke_browser_tool_rejects_raw_attachment_bloat_before_decode() {
    let bloated = browser_response(&[bloated_attachment("att-b0", 4_000)]);
    let server = serve_browser(vec![bloated]).await;
    let error = server
        .transport
        .invoke_browser_tool(Default::default())
        .await
        .expect_err("bloated browser attachment must fail closed");
    assert_invalid_argument(&error, "maximum is 1024");

    let canonical = browser_response(&[max_attachment("att-b1")]);
    let server = serve_browser(vec![canonical]).await;
    let response = server
        .transport
        .invoke_browser_tool(Default::default())
        .await
        .expect("canonical browser attachment passes");
    assert_eq!(response.attachments.len(), 1);
    assert!(validate_transcript_attachments(&response.attachments).is_ok());
}

#[tokio::test]
async fn list_transcript_rejects_raw_attachment_bloat_before_decode() {
    let body = list_response(&[item(&[bloated_attachment("att-0", 4_000)])]);
    let server = serve::<false>(vec![body]).await;
    let error = server
        .transport
        .list_transcript(Default::default())
        .await
        .expect_err("bloated attachment must fail closed");
    assert_invalid_argument(&error, "maximum is 1024");
}

#[tokio::test]
async fn sync_events_rejects_raw_attachment_bloat_before_decode() {
    let frame = delta_frame(&[item(&[bloated_attachment("att-0", 4_000)])]);
    let server = serve::<true>(vec![frame]).await;
    let (_outbound, rx) = mpsc::channel(1);
    let mut inbound = server
        .transport
        .sync_events(ReceiverStream::new(rx))
        .await
        .expect("stream opens");
    let error = inbound
        .next()
        .await
        .expect("an item")
        .expect_err("bloated attachment must fail closed");
    assert_invalid_argument(&error, "maximum is 1024");
}

#[tokio::test]
async fn canonical_attachments_at_the_exact_caps_pass_both_paths() {
    let full: Vec<Vec<u8>> = (0..MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| max_attachment(&format!("att-{i}")))
        .collect();
    let total: usize = full.iter().map(Vec::len).sum();
    assert_eq!(total, MAX_TRANSCRIPT_ATTACHMENTS_BYTES);

    let server = serve::<false>(vec![list_response(&[item(&full), item(&full)])]).await;
    let response = server
        .transport
        .list_transcript(Default::default())
        .await
        .expect("canonical rows pass");
    assert_eq!(response.rows.len(), 2);
    for row in &response.rows {
        assert_eq!(row.attachments.len(), MAX_ATTACHMENTS_PER_ITEM);
        assert!(validate_transcript_attachments(&row.attachments).is_ok());
    }

    let server = serve::<true>(vec![delta_frame(&[item(&full)])]).await;
    let (_outbound, rx) = mpsc::channel(1);
    let mut inbound = server
        .transport
        .sync_events(ReceiverStream::new(rx))
        .await
        .expect("stream opens");
    let frame = inbound
        .next()
        .await
        .expect("a frame")
        .expect("frame passes");
    let Some(v1::server_frame::Frame::Delta(delta)) = frame.frame else {
        panic!("expected delta");
    };
    let Some(v1::event::Change::TranscriptItem(row)) = delta.event.unwrap().change else {
        panic!("expected transcript item");
    };
    assert_eq!(row.attachments.len(), MAX_ATTACHMENTS_PER_ITEM);
}

#[test]
fn raw_guards_enforce_count_and_total_boundaries() {
    let too_many = item(&attachments(MAX_ATTACHMENTS_PER_ITEM + 1));
    let count = "transcript item has 17 attachments; maximum is 16";
    assert_rejected(
        guard_list_transcript_response(&list_response(std::slice::from_ref(&too_many))),
        count,
    );
    assert_rejected(guard_server_frame(&delta_frame(&[too_many])), count);

    let mut over_total: Vec<Vec<u8>> = (0..MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| max_attachment(&format!("att-{i}")))
        .collect();
    over_total[0].push(0);
    let total: usize = over_total.iter().map(Vec::len).sum();
    assert_eq!(total, MAX_TRANSCRIPT_ATTACHMENTS_BYTES + 1);
    let one_byte_over = "attachment metadata is 1025 bytes; maximum is 1024";
    assert_rejected(
        guard_list_transcript_response(&list_response(&[item(&over_total)])),
        one_byte_over,
    );
    assert_rejected(
        guard_server_frame(&delta_frame(&[item(&over_total)])),
        one_byte_over,
    );
}

#[test]
fn server_frame_tally_spans_every_occurrence_prost_merges() {
    let half = item(&attachments(9));
    let split = delta_frame(&[half.clone(), half.clone()]);
    let merged = v1::ServerFrame::decode(split.as_slice()).unwrap();
    let Some(v1::server_frame::Frame::Delta(delta)) = merged.frame else {
        panic!("expected delta");
    };
    let Some(v1::event::Change::TranscriptItem(row)) = delta.event.unwrap().change else {
        panic!("expected transcript item");
    };
    assert_eq!(
        row.attachments.len(),
        18,
        "prost merges repeated transcript_item"
    );
    assert_rejected(guard_server_frame(&split), "17 attachments");

    let across_deltas = [
        delta_frame(std::slice::from_ref(&half)),
        delta_frame(&[half]),
    ]
    .concat();
    assert_rejected(guard_server_frame(&across_deltas), "17 attachments");

    let fits = item(&attachments(8));
    assert!(guard_server_frame(&delta_frame(&[fits.clone(), fits.clone()])).is_ok());
    let rows = list_response(&[item(&attachments(9)), item(&attachments(9))]);
    assert!(
        guard_list_transcript_response(&rows).is_ok(),
        "rows are separate items"
    );
}

#[test]
fn raw_guards_reject_malformed_wire_without_panicking() {
    for (wire, fragment) in [
        (vec![0x12, 0x05, 0x01], "truncated field"),
        (vec![0x12], "truncated varint"),
        (
            vec![
                0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
            ],
            "overflows",
        ),
        (vec![0x0b], "wire type 3"),
        (vec![0x0c], "wire type 4"),
        (vec![0x02, 0x00], "field number 0"),
        (vec![0x12, 0xff, 0xff, 0xff, 0xff, 0x0f], "truncated field"),
    ] {
        assert_rejected(guard_server_frame(&wire), fragment);
        assert_rejected(guard_list_transcript_response(&wire), fragment);
    }
    let nested = delta_frame(&[vec![0x72, 0x03, 0x00]]);
    assert_rejected(guard_server_frame(&nested), "truncated field");
    assert!(guard_server_frame(&[0x09, 0, 0, 0, 0, 0, 0, 0, 0, 0x15, 0, 0, 0, 0]).is_ok());
}
