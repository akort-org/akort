//! Pre-decode raw protobuf wire guards for attachment-bearing RPCs.

use tokio_stream::Stream;
use tonic::transport::Channel;

use crate::v1;

/// `ListTranscriptResponse.rows` (proto/akort/v1/mission.proto).
pub(super) const LIST_TRANSCRIPT_ROWS_FIELD: u64 = 1;
/// `TranscriptItem.attachments` (proto/akort/v1/mission.proto).
pub(super) const TRANSCRIPT_ITEM_ATTACHMENTS_FIELD: u64 = 14;
/// `ServerFrame.delta` (proto/akort/v1/events.proto); no other `ServerFrame` path carries a `TranscriptItem`.
pub(super) const SERVER_FRAME_DELTA_FIELD: u64 = 2;
/// `DeltaFrame.event` (proto/akort/v1/events.proto).
pub(super) const DELTA_FRAME_EVENT_FIELD: u64 = 4;
/// `Event.transcript_item` (proto/akort/v1/events.proto).
pub(super) const EVENT_TRANSCRIPT_ITEM_FIELD: u64 = 7;
/// `BrowserToolResponse.attachments` (proto/akort/v1/browser.proto).
pub(super) const BROWSER_TOOL_RESPONSE_ATTACHMENTS_FIELD: u64 = 5;
const MAX_PROTO_FIELD_NUMBER: u64 = (1 << 29) - 1;

fn read_varint(buf: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut value = 0u64;
    for shift in 0..10 {
        let byte = *buf
            .get(*pos)
            .ok_or_else(|| "malformed protobuf: truncated varint".to_owned())?;
        *pos += 1;
        if shift == 9 && byte > 1 {
            return Err("malformed protobuf: varint overflows 64 bits".into());
        }
        value |= u64::from(byte & 0x7f) << (7 * shift);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err("malformed protobuf: varint overflows 64 bits".into())
}

fn skip_bytes(buf: &[u8], pos: &mut usize, len: u64) -> Result<(), String> {
    let end = usize::try_from(len)
        .ok()
        .and_then(|len| pos.checked_add(len))
        .filter(|end| *end <= buf.len())
        .ok_or_else(|| "malformed protobuf: truncated field".to_owned())?;
    *pos = end;
    Ok(())
}

/// Walks one message's fields without allocating, handing each length-delimited payload to `on_bytes`.
/// Groups and reserved wire types are refused: nothing in `akort.v1` uses them.
fn for_each_len_field(
    buf: &[u8],
    mut on_bytes: impl FnMut(u64, &[u8]) -> Result<(), String>,
) -> Result<(), String> {
    let mut pos = 0;
    while pos < buf.len() {
        let key = read_varint(buf, &mut pos)?;
        let field = key >> 3;
        if field == 0 || field > MAX_PROTO_FIELD_NUMBER {
            return Err(format!("malformed protobuf: invalid field number {field}"));
        }
        match key & 0x7 {
            0 => {
                read_varint(buf, &mut pos)?;
            }
            1 => skip_bytes(buf, &mut pos, 8)?,
            2 => {
                let len = read_varint(buf, &mut pos)?;
                let start = pos;
                skip_bytes(buf, &mut pos, len)?;
                on_bytes(field, &buf[start..pos])?;
            }
            5 => skip_bytes(buf, &mut pos, 4)?,
            wire_type => {
                return Err(format!(
                    "malformed protobuf: unsupported wire type {wire_type}"
                ));
            }
        }
    }
    Ok(())
}

/// Raw attachment tally for one decoded `TranscriptItem`, across every wire occurrence prost merges into it.
#[derive(Default)]
struct RawAttachmentTally {
    count: usize,
    total_bytes: usize,
}

impl RawAttachmentTally {
    fn scan_field(&mut self, msg: &[u8], target_field: u64) -> Result<(), String> {
        for_each_len_field(msg, |field, attachment| {
            if field != target_field {
                return Ok(());
            }
            crate::sync::check_raw_attachment_len(attachment.len())?;
            self.count += 1;
            crate::sync::check_attachment_count(self.count)?;
            self.total_bytes = self.total_bytes.saturating_add(attachment.len());
            crate::sync::check_attachments_total(self.total_bytes)
        })
    }

    fn scan_item(&mut self, item: &[u8]) -> Result<(), String> {
        self.scan_field(item, TRANSCRIPT_ITEM_ATTACHMENTS_FIELD)
    }
}

/// Raw caps for `BrowserToolResponse`: guards `attachments` (field 5) before decoding.
fn guard_browser_tool_response(buf: &[u8]) -> Result<(), String> {
    RawAttachmentTally::default().scan_field(buf, BROWSER_TOOL_RESPONSE_ATTACHMENTS_FIELD)
}

/// Raw caps for `ListTranscriptResponse`: each `rows` entry decodes to its own item.
pub(super) fn guard_list_transcript_response(buf: &[u8]) -> Result<(), String> {
    for_each_len_field(buf, |field, row| {
        if field == LIST_TRANSCRIPT_ROWS_FIELD {
            RawAttachmentTally::default().scan_item(row)?;
        }
        Ok(())
    })
}

/// Raw caps for `ServerFrame`: repeated `delta`/`event`/`transcript_item` occurrences merge into one item.
pub(super) fn guard_server_frame(buf: &[u8]) -> Result<(), String> {
    let mut tally = RawAttachmentTally::default();
    for_each_len_field(buf, |field, delta| {
        if field != SERVER_FRAME_DELTA_FIELD {
            return Ok(());
        }
        for_each_len_field(delta, |field, event| {
            if field != DELTA_FRAME_EVENT_FIELD {
                return Ok(());
            }
            for_each_len_field(event, |field, item| {
                if field == EVENT_TRANSCRIPT_ITEM_FIELD {
                    tally.scan_item(item)?;
                }
                Ok(())
            })
        })
    })
}

type RawGuard = fn(&[u8]) -> Result<(), String>;

/// Prost codec that runs a raw wire guard over each message before decoding it, since decoding drops
/// unknown fields and merges repeated ones, hiding wire bloat from post-decode size checks.
struct TranscriptGuardCodec<E, D> {
    guard: RawGuard,
    _types: std::marker::PhantomData<fn() -> (E, D)>,
}

impl<E, D> TranscriptGuardCodec<E, D> {
    fn new(guard: RawGuard) -> Self {
        Self {
            guard,
            _types: std::marker::PhantomData,
        }
    }
}

struct GuardEncoder<E>(std::marker::PhantomData<fn() -> E>);

impl<E: prost::Message> tonic::codec::Encoder for GuardEncoder<E> {
    type Item = E;
    type Error = tonic::Status;

    fn encode(
        &mut self,
        item: E,
        dst: &mut tonic::codec::EncodeBuf<'_>,
    ) -> Result<(), tonic::Status> {
        item.encode(dst)
            .map_err(|error| tonic::Status::internal(error.to_string()))
    }
}

struct GuardDecoder<D> {
    guard: RawGuard,
    _type: std::marker::PhantomData<fn() -> D>,
}

impl<D: prost::Message + Default> tonic::codec::Decoder for GuardDecoder<D> {
    type Item = D;
    type Error = tonic::Status;

    fn decode(
        &mut self,
        src: &mut tonic::codec::DecodeBuf<'_>,
    ) -> Result<Option<D>, tonic::Status> {
        use prost::bytes::Buf;
        let decoded = if src.chunk().len() == src.remaining() {
            (self.guard)(src.chunk()).map_err(tonic::Status::invalid_argument)?;
            D::decode(src)
        } else {
            let bytes = src.copy_to_bytes(src.remaining());
            (self.guard)(&bytes).map_err(tonic::Status::invalid_argument)?;
            D::decode(bytes)
        };
        decoded
            .map(Some)
            .map_err(|error| tonic::Status::internal(error.to_string()))
    }
}

impl<E, D> tonic::codec::Codec for TranscriptGuardCodec<E, D>
where
    E: prost::Message + Send + 'static,
    D: prost::Message + Default + Send + 'static,
{
    type Encode = E;
    type Decode = D;
    type Encoder = GuardEncoder<E>;
    type Decoder = GuardDecoder<D>;

    fn encoder(&mut self) -> Self::Encoder {
        GuardEncoder(std::marker::PhantomData)
    }

    fn decoder(&mut self) -> Self::Decoder {
        GuardDecoder {
            guard: self.guard,
            _type: std::marker::PhantomData,
        }
    }
}

async fn ready_grpc(channel: Channel) -> Result<tonic::client::Grpc<Channel>, tonic::Status> {
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready()
        .await
        .map_err(|error| tonic::Status::unknown(format!("Service was not ready: {error}")))?;
    Ok(grpc)
}

/// `MissionService` stub whose `list_transcript` guards raw attachment bytes before decoding.
pub(super) struct GuardedTranscriptClient(pub(super) Channel);

impl GuardedTranscriptClient {
    pub(super) async fn list_transcript(
        &mut self,
        mut request: tonic::Request<v1::ListTranscriptRequest>,
    ) -> Result<tonic::Response<v1::ListTranscriptResponse>, tonic::Status> {
        let mut grpc = ready_grpc(self.0.clone()).await?;
        request.extensions_mut().insert(tonic::GrpcMethod::new(
            "akort.v1.MissionService",
            "ListTranscript",
        ));
        grpc.unary(
            request,
            tonic::codegen::http::uri::PathAndQuery::from_static(
                "/akort.v1.MissionService/ListTranscript",
            ),
            TranscriptGuardCodec::new(guard_list_transcript_response),
        )
        .await
    }
}

pub(super) async fn guarded_sync_events(
    channel: Channel,
    mut request: tonic::Request<impl Stream<Item = v1::ClientFrame> + Send + 'static>,
) -> Result<tonic::Response<tonic::Streaming<v1::ServerFrame>>, tonic::Status> {
    let mut grpc = ready_grpc(channel).await?;
    request.extensions_mut().insert(tonic::GrpcMethod::new(
        "akort.v1.EventStreamService",
        "SyncEvents",
    ));
    grpc.streaming(
        request,
        tonic::codegen::http::uri::PathAndQuery::from_static(
            "/akort.v1.EventStreamService/SyncEvents",
        ),
        TranscriptGuardCodec::new(guard_server_frame),
    )
    .await
}

/// `BrowserService` stub whose `invoke_browser_tool` guards raw attachment bytes before decoding.
pub(super) struct GuardedBrowserClient(pub(super) Channel);

impl GuardedBrowserClient {
    pub(super) async fn invoke_browser_tool(
        &mut self,
        mut request: tonic::Request<v1::BrowserToolRequest>,
    ) -> Result<tonic::Response<v1::BrowserToolResponse>, tonic::Status> {
        let mut grpc = ready_grpc(self.0.clone()).await?;
        request.extensions_mut().insert(tonic::GrpcMethod::new(
            "akort.v1.BrowserService",
            "InvokeBrowserTool",
        ));
        grpc.unary(
            request,
            tonic::codegen::http::uri::PathAndQuery::from_static(
                "/akort.v1.BrowserService/InvokeBrowserTool",
            ),
            TranscriptGuardCodec::new(guard_browser_tool_response),
        )
        .await
    }
}
