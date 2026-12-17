//! `codex app-server`: one detached host per account, driven over its WebSocket-over-UDS control socket.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use base64::Engine;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinHandle;

use super::Observed;
use super::replay::render_replay;
use super::shared_host::{
    DurableBinding, HostBinding, HostInstance, HostLauncher, HostLookup, HostProof,
    SharedHostSupervisor, StartedHost, UnbindProof, terminate_detached,
};
use crate::Io;
use crate::harness::pool::{
    CancelOutcome, LaunchSpec, PoolError, Prepared, ReattachRefused, Reattached, RuntimeAdapter,
    RuntimeClass, SessionBinding, SessionKey, SessionLaunch, TerminateOutcome, ToolCallEvent,
    TurnAccepted, TurnAttempt, TurnObserver, TurnOutcome, TurnReconcile, TurnRequest,
    in_process_launch, terminate_verified,
};
use crate::harness::{ProviderSignal, QuotaWindowKind};
use crate::mcp::advisories::{CallUsage, CommandSample, SampleSession, UsageSample};
use crate::process::{Liveness, ProcessHost, ProcfsHost};

const SOCKET_FILE: &str = "app.sock";
const HOST_FILE: &str = "host.json";
const LOG_FILE: &str = "app-server.log";
const BINDINGS_DIR: &str = "bindings";
/// `sockaddr_un.sun_path` holds 108 bytes including the NUL.
const SUN_PATH_MAX: usize = 107;
/// Events for turns this daemon never claimed (e.g. started before a restart) are kept only this deep.
const ORPHAN_EVENTS_KEPT: usize = 512;
const MAX_FRAME_BYTES: u64 = 64 * 1024 * 1024;

/// Launch settings for the shared `codex app-server` host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexConfig {
    pub binary: PathBuf,
    /// Per-instance directories (control socket, binding records, log) live here and must outlive akortd.
    pub state_dir: PathBuf,
    /// Extra environment for the host, e.g. `CODEX_HOME` to isolate one account's codex state.
    pub env: BTreeMap<String, String>,
    pub startup_timeout: Duration,
    pub request_timeout: Duration,
    /// Oldest app-server version verified to implement `turn/steer`; `None` keeps steering unsupported.
    pub steer_since: Option<Version>,
    /// Notification bytes queued per session before the socket reader stops reading.
    pub ingress_bytes: usize,
    /// Bytes a session may queue past `ingress_bytes` while a request awaits its reply; beyond it the connection is dropped.
    pub ingress_spill_bytes: usize,
    /// How long a closed control socket may wait for its host process to be seen exiting.
    pub exit_grace: Duration,
}

/// An app-server `major.minor.patch`, taken from the `userAgent` its `initialize` answers with.
pub type Version = (u64, u64, u64);

impl Default for CodexConfig {
    fn default() -> Self {
        let state_root = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/state")))
            .unwrap_or_else(std::env::temp_dir);
        Self {
            binary: PathBuf::from("codex"),
            state_dir: state_root.join("akort/codex"),
            env: BTreeMap::new(),
            startup_timeout: Duration::from_secs(30),
            request_timeout: Duration::from_secs(30),
            steer_since: Some((0, 177, 3)),
            ingress_bytes: 4 * 1024 * 1024,
            ingress_spill_bytes: 32 * 1024 * 1024,
            exit_grace: Duration::from_secs(2),
        }
    }
}

impl CodexConfig {
    fn ingress(&self) -> Ingress {
        Ingress {
            soft: self.ingress_bytes,
            spill: self.ingress_spill_bytes.max(self.ingress_bytes),
        }
    }
}

/// The version in a `name/1.2.3 (...)` user agent; absent components count as 0.
fn agent_version(user_agent: &str) -> Option<Version> {
    let version = user_agent.split_whitespace().find_map(|token| {
        token
            .split_once('/')
            .map(|(_, version)| version)
            .filter(|version| version.starts_with(|c: char| c.is_ascii_digit()))
    })?;
    let numeric = version
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()?;
    let parts = numeric
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let part = |index: usize| parts.get(index).copied().unwrap_or(0);
    Some((part(0), part(1), part(2)))
}

fn socket_uri(path: &Path) -> String {
    format!("unix://{}", path.display())
}

/// The socket path of a `unix://` URI, in the form `codex app-server --listen` takes.
fn socket_path(uri: &str) -> Option<PathBuf> {
    uri.strip_prefix("unix://")
        .filter(|path| path.starts_with('/'))
        .map(PathBuf::from)
}

/// The `threadSource` a session is created with, so a fresh daemon can find it by bind token.
fn bind_tag(session_bind_token: &str) -> String {
    format!("akort:{session_bind_token}")
}

fn binding_file(session_bind_token: &str) -> String {
    let safe: String = session_bind_token
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.json")
}

fn str_at<'v>(value: &'v Value, pointer: &str) -> Option<&'v str> {
    value.pointer(pointer).and_then(Value::as_str)
}

fn u64_at(value: &Value, pointer: &str) -> u64 {
    value.pointer(pointer).and_then(Value::as_u64).unwrap_or(0)
}

/// Minimal RFC 6455 client framing: the codex control socket upgrades to WebSocket before JSON-RPC.
mod ws {
    use super::*;

    pub(super) const OP_CONTINUATION: u8 = 0x0;
    pub(super) const OP_TEXT: u8 = 0x1;
    pub(super) const OP_BINARY: u8 = 0x2;
    pub(super) const OP_CLOSE: u8 = 0x8;
    pub(super) const OP_PING: u8 = 0x9;
    pub(super) const OP_PONG: u8 = 0xA;

    pub(super) enum Message {
        Text(String),
        Ping(Vec<u8>),
        Close,
    }

    fn invalid(detail: impl Into<String>) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, detail.into())
    }

    /// Upgrades `stream`; returns the buffered read half positioned at the first frame.
    pub(super) async fn handshake(
        stream: UnixStream,
    ) -> std::io::Result<(BufReader<OwnedReadHalf>, OwnedWriteHalf)> {
        let (read, mut write) = stream.into_split();
        let key = base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 16]>());
        let request = format!(
            "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        write.write_all(request.as_bytes()).await?;
        let mut reader = BufReader::new(read);
        let mut status = String::new();
        reader.read_line(&mut status).await?;
        if !status.starts_with("HTTP/1.1 101") {
            return Err(invalid(format!("upgrade refused: {}", status.trim())));
        }
        let mut header_bytes = 0;
        loop {
            let mut line = String::new();
            let read = reader.read_line(&mut line).await?;
            header_bytes += read;
            if read == 0 || header_bytes > 16 * 1024 {
                return Err(invalid("truncated or oversized upgrade response"));
            }
            if line == "\r\n" {
                return Ok((reader, write));
            }
        }
    }

    /// One client frame; RFC 6455 requires client frames to be masked.
    pub(super) fn client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        match payload.len() {
            len @ 0..=125 => frame.push(0x80 | len as u8),
            len @ 126..=0xFFFF => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
            len => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
        }
        let mask = rand::random::<[u8; 4]>();
        frame.extend_from_slice(&mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        frame
    }

    /// The next complete message, reassembling fragments and skipping pongs.
    /// No frame, and no message reassembled from fragments, may exceed `max_message` bytes.
    pub(super) async fn read_message<R: AsyncBufRead + Unpin>(
        reader: &mut R,
        max_message: u64,
    ) -> std::io::Result<Message> {
        let mut assembled: Option<Vec<u8>> = None;
        loop {
            let mut head = [0u8; 2];
            reader.read_exact(&mut head).await?;
            let fin = head[0] & 0x80 != 0;
            let opcode = head[0] & 0x0F;
            let masked = head[1] & 0x80 != 0;
            let len = match head[1] & 0x7F {
                126 => u64::from(reader.read_u16().await?),
                127 => reader.read_u64().await?,
                len => u64::from(len),
            };
            let held = assembled.as_ref().map_or(0, |buffer| buffer.len() as u64);
            if len.saturating_add(held) > max_message {
                return Err(invalid(format!(
                    "message of {} bytes exceeds the {max_message} byte bound",
                    len.saturating_add(held)
                )));
            }
            let mut mask = [0u8; 4];
            if masked {
                reader.read_exact(&mut mask).await?;
            }
            let mut payload = vec![0u8; len as usize];
            reader.read_exact(&mut payload).await?;
            if masked {
                for (i, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[i % 4];
                }
            }
            match opcode {
                OP_PING => return Ok(Message::Ping(payload)),
                OP_PONG => continue,
                OP_CLOSE => return Ok(Message::Close),
                OP_TEXT | OP_BINARY if assembled.is_none() => assembled = Some(payload),
                OP_CONTINUATION if assembled.is_some() => {
                    if let Some(buffer) = assembled.as_mut() {
                        buffer.extend_from_slice(&payload);
                    }
                }
                other => return Err(invalid(format!("unexpected opcode {other:#x}"))),
            }
            if fin && let Some(bytes) = assembled.take() {
                return String::from_utf8(bytes)
                    .map(Message::Text)
                    .map_err(|_| invalid("non-UTF-8 text frame"));
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RpcError {
    /// The request never left this daemon, so the host provably did not act on it.
    NotSent(String),
    /// The host answered with a JSON-RPC error `code`, `message` and structured `data`.
    Rejected(i64, String, Option<Value>),
    /// The request was sent but its answer was lost; the host may have acted on it.
    Lost(String),
}

/// JSON-RPC "invalid request" / "invalid params": the same request can never succeed.
fn invalid_request(code: i64) -> bool {
    matches!(code, -32600 | -32602)
}

impl RpcError {
    fn into_pool(self, method: &str) -> PoolError {
        match self {
            Self::Rejected(code, detail, _) if method == "thread/resume" => {
                PoolError::ResumeUnsupported(format!("codex thread/resume ({code}): {detail}"))
            }
            Self::Rejected(code, detail, _)
                if matches!(method, "turn/start" | "turn/interrupt" | "turn/steer")
                    && invalid_request(code) =>
            {
                PoolError::TurnRejected(format!("codex {method} ({code}): {detail}"))
            }
            Self::Rejected(code, detail, _) => {
                PoolError::Launch(format!("codex {method}: rejected ({code}): {detail}"))
            }
            Self::NotSent(detail) => {
                PoolError::Launch(format!("codex {method}: not sent: {detail}"))
            }
            Self::Lost(detail) => {
                PoolError::Launch(format!("codex {method}: outcome unknown: {detail}"))
            }
        }
    }
}

/// What a connection routes to the session that owns a thread, in arrival order.
enum Inbound {
    /// A notification and the bytes it occupied on the wire.
    Event(Value, usize),
    /// The daemon accepted `turn_id` for `attempt`; its earlier events were held until now.
    Claim(String, TurnAttempt),
    /// The stream ended; `remote` when the host closed it, not this daemon.
    Closed { reason: String, remote: bool },
}

#[derive(Default)]
struct InboxState {
    queue: VecDeque<(Inbound, usize)>,
    /// Bytes of queued events; control messages are not counted.
    bytes: usize,
    closed: bool,
}

/// A session's ordered ingress: events are bounded by bytes, control messages never wait.
struct Inbox {
    state: Mutex<InboxState>,
    ready: Notify,
    /// Wakes the socket reader when room frees up.
    space: Arc<Notify>,
}

impl Inbox {
    fn new(space: Arc<Notify>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(InboxState::default()),
            ready: Notify::new(),
            space,
        })
    }

    /// Queues a control message; `false` once closed.
    fn control(&self, message: Inbound) -> bool {
        let mut state = self.state.lock();
        if state.closed {
            return false;
        }
        state.queue.push_back((message, 0));
        drop(state);
        self.ready.notify_one();
        true
    }

    /// Queues an event of `size` bytes unless that would pass `limit`; hands it back when full.
    fn offer(&self, event: Inbound, size: usize, limit: usize) -> Result<(), Inbound> {
        let mut state = self.state.lock();
        if state.closed {
            return Ok(());
        }
        if state.bytes > 0 && state.bytes + size > limit {
            return Err(event);
        }
        state.bytes += size;
        state.queue.push_back((event, size));
        drop(state);
        self.ready.notify_one();
        Ok(())
    }

    fn try_recv(&self) -> Option<Inbound> {
        let mut state = self.state.lock();
        let (message, size) = state.queue.pop_front()?;
        state.bytes -= size;
        drop(state);
        if size > 0 {
            self.space.notify_waiters();
        }
        Some(message)
    }

    async fn recv(&self) -> Option<Inbound> {
        loop {
            let ready = self.ready.notified();
            if let Some(message) = self.try_recv() {
                return Some(message);
            }
            if self.state.lock().closed {
                return None;
            }
            ready.await;
        }
    }

    fn close(&self) {
        self.state.lock().closed = true;
        self.ready.notify_one();
        self.space.notify_waiters();
    }
}

#[derive(Default)]
struct ConnState {
    closed: Option<String>,
    pending: HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>,
    routes: HashMap<String, Arc<Inbox>>,
}

/// How much notification traffic a connection holds back before it stops reading its socket.
#[derive(Debug, Clone, Copy)]
struct Ingress {
    soft: usize,
    spill: usize,
}

/// One initialized JSON-RPC connection to a host; requests multiplex by id, notifications route by `threadId`.
struct Conn {
    outbound: mpsc::UnboundedSender<Vec<u8>>,
    state: Mutex<ConnState>,
    next_id: AtomicU64,
    timeout: Duration,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    version: Mutex<Option<Version>>,
    ingress: Ingress,
    /// Set once the connection is closed: both socket halves stop and are dropped, so the host sees the end.
    halt: tokio::sync::watch::Sender<bool>,
    /// Signalled when queued events drain or a request starts waiting, so a blocked reader re-evaluates.
    space: Arc<Notify>,
}

impl Conn {
    async fn open(socket: &Path, timeout: Duration, ingress: Ingress) -> Result<Arc<Self>, String> {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|error| format!("connect {}: {error}", socket.display()))?;
        let (reader, writer) = tokio::time::timeout(timeout, ws::handshake(stream))
            .await
            .map_err(|_| "websocket upgrade timed out".to_owned())?
            .map_err(|error| format!("websocket upgrade: {error}"))?;
        let (outbound, frames) = mpsc::unbounded_channel();
        let conn = Arc::new(Self {
            outbound,
            state: Mutex::new(ConnState::default()),
            next_id: AtomicU64::new(1),
            timeout,
            tasks: Mutex::new(Vec::new()),
            version: Mutex::new(None),
            ingress,
            halt: tokio::sync::watch::channel(false).0,
            space: Arc::new(Notify::new()),
        });
        let write = tokio::spawn(write_loop(writer, frames, conn.halt.subscribe()));
        let max_message = (ingress.spill as u64).clamp(1, MAX_FRAME_BYTES);
        let read = tokio::spawn(read_loop(
            Arc::downgrade(&conn),
            reader,
            conn.halt.subscribe(),
            max_message,
        ));
        conn.tasks.lock().extend([write, read]);
        let client_info = json!({
            "clientInfo": { "name": "akort", "version": env!("CARGO_PKG_VERSION") },
            "capabilities": { "experimentalApi": false },
        });
        let initialized = conn
            .request("initialize", client_info)
            .await
            .map_err(|error| format!("initialize: {error:?}"))?;
        *conn.version.lock() = str_at(&initialized, "/userAgent").and_then(agent_version);
        conn.notify("initialized", Value::Null);
        Ok(conn)
    }

    fn version(&self) -> Option<Version> {
        *self.version.lock()
    }

    fn is_open(&self) -> bool {
        self.state.lock().closed.is_none()
    }

    fn send(&self, message: &Value) -> bool {
        let frame = ws::client_frame(ws::OP_TEXT, message.to_string().as_bytes());
        self.outbound.send(frame).is_ok()
    }

    fn notify(&self, method: &str, params: Value) {
        let mut message = json!({ "method": method });
        if !params.is_null() {
            message["params"] = params;
        }
        self.send(&message);
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (answer, answered) = oneshot::channel();
        {
            let mut state = self.state.lock();
            if let Some(reason) = &state.closed {
                return Err(RpcError::NotSent(reason.clone()));
            }
            state.pending.insert(id, answer);
        }
        self.space.notify_waiters();
        if !self.send(&json!({ "id": id, "method": method, "params": params })) {
            self.state.lock().pending.remove(&id);
            return Err(RpcError::NotSent("connection writer stopped".into()));
        }
        match tokio::time::timeout(self.timeout, answered).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(RpcError::Lost("connection dropped".into())),
            Err(_) => {
                self.state.lock().pending.remove(&id);
                Err(RpcError::Lost(format!("{method} timed out")))
            }
        }
    }

    /// Routes `thread_id`'s notifications to `route`; refuses on a closed connection.
    fn route(&self, thread_id: &str, route: Arc<Inbox>) -> bool {
        let mut state = self.state.lock();
        if state.closed.is_some() {
            return false;
        }
        state.routes.insert(thread_id.to_owned(), route);
        true
    }

    fn unroute(&self, thread_id: &str) -> Option<Arc<Inbox>> {
        self.state.lock().routes.remove(thread_id)
    }

    async fn dispatch(&self, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            tracing::debug!(%text, "unparsed codex message");
            return;
        };
        match (message.get("id"), message.get("method")) {
            (Some(id), Some(method)) => {
                tracing::warn!(%method, "codex server request refused; akort sessions run with approvalPolicy=never");
                self.send(&json!({
                    "id": id,
                    "error": { "code": -32601, "message": "akort does not serve codex server requests" },
                }));
            }
            (Some(id), None) => {
                let Some(answer) = id
                    .as_u64()
                    .and_then(|id| self.state.lock().pending.remove(&id))
                else {
                    return;
                };
                let result = match message.get("error") {
                    Some(error) => Err(RpcError::Rejected(
                        error.get("code").and_then(Value::as_i64).unwrap_or(0),
                        str_at(error, "/message").unwrap_or("error").to_owned(),
                        error.get("data").cloned(),
                    )),
                    None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
                };
                let _ = answer.send(result);
            }
            (None, Some(_)) => {
                let Some(thread_id) = str_at(&message, "/params/threadId") else {
                    return;
                };
                let route = self.state.lock().routes.get(thread_id).cloned();
                if let Some(route) = route {
                    self.enqueue(&route, Inbound::Event(message, text.len()), text.len())
                        .await;
                }
            }
            (None, None) => {}
        }
    }

    /// Queues one notification without ever starving replies: past the soft bound the reader waits for the
    /// session to drain, but while a request is pending it keeps reading (up to the spill bound) so the
    /// reply behind the burst can arrive. Past the spill bound the connection is dropped, never the event.
    async fn enqueue(&self, route: &Inbox, event: Inbound, size: usize) {
        let mut event = event;
        loop {
            let space = self.space.notified();
            let (spill, closed) = {
                let state = self.state.lock();
                (!state.pending.is_empty(), state.closed.is_some())
            };
            if closed {
                return;
            }
            let limit = match spill {
                true => self.ingress.spill,
                false => self.ingress.soft,
            };
            match route.offer(event, size, limit) {
                Ok(()) => return,
                Err(_) if spill => {
                    self.close("codex event ingress exceeded its bound");
                    return;
                }
                Err(held) => event = held,
            }
            space.await;
        }
    }

    /// Fails every pending request as lost and tells every routed session the connection is gone.
    fn close(&self, reason: &str) {
        let (pending, routes) = {
            let mut state = self.state.lock();
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(reason.to_owned());
            (
                std::mem::take(&mut state.pending),
                std::mem::take(&mut state.routes),
            )
        };
        self.halt.send_replace(true);
        for (_, answer) in pending {
            let _ = answer.send(Err(RpcError::Lost(reason.to_owned())));
        }
        for (_, route) in routes {
            route.control(Inbound::Closed {
                reason: reason.to_owned(),
                remote: true,
            });
        }
        self.space.notify_waiters();
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.close("codex connection dropped");
        for task in self.tasks.lock().drain(..) {
            task.abort();
        }
    }
}

async fn halted(halt: &mut tokio::sync::watch::Receiver<bool>) {
    let _ = halt.wait_for(|halted| *halted).await;
}

async fn write_loop(
    mut writer: OwnedWriteHalf,
    mut frames: mpsc::UnboundedReceiver<Vec<u8>>,
    mut halt: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        let frame = tokio::select! {
            biased;
            _ = halted(&mut halt) => break,
            frame = frames.recv() => match frame {
                Some(frame) => frame,
                None => break,
            },
        };
        // A write blocked on a peer that stopped reading must end with the connection too.
        let written = tokio::select! {
            biased;
            _ = halted(&mut halt) => break,
            written = writer.write_all(&frame) => written,
        };
        if written.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn read_loop(
    conn: Weak<Conn>,
    mut reader: BufReader<OwnedReadHalf>,
    mut halt: tokio::sync::watch::Receiver<bool>,
    max_message: u64,
) {
    let reason = loop {
        let message = tokio::select! {
            biased;
            _ = halted(&mut halt) => return,
            message = ws::read_message(&mut reader, max_message) => message,
        };
        let Some(conn) = conn.upgrade() else {
            return;
        };
        match message {
            Ok(ws::Message::Text(text)) => conn.dispatch(&text).await,
            Ok(ws::Message::Ping(payload)) => {
                let _ = conn.outbound.send(ws::client_frame(ws::OP_PONG, &payload));
            }
            Ok(ws::Message::Close) => break "codex host closed its control socket".to_owned(),
            Err(error) => break format!("codex control socket: {error}"),
        }
    };
    if let Some(conn) = conn.upgrade() {
        conn.close(&reason);
    }
}

/// The host process identity recorded beside its socket so any daemon can stop it verifiably.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct HostRecord {
    pid: u32,
    start_identity: String,
    account_key: String,
}

/// A binding as recorded in the host's instance directory; `thread_id` is set once the session RPC returned.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct BindingRecord {
    resume_attempt_id: String,
    session_gen: i64,
    session_bind_token: String,
    control_channel_uri: Option<String>,
    thread_id: Option<String>,
    /// Kept after an exact unbind as durable proof the binding was dropped.
    #[serde(default)]
    unbound: bool,
}

impl BindingRecord {
    fn binding(&self) -> SessionBinding {
        SessionBinding {
            resume_attempt_id: self.resume_attempt_id.clone(),
            session_gen: self.session_gen,
            session_bind_token: self.session_bind_token.clone(),
            control_channel_uri: self.control_channel_uri.clone(),
        }
    }
}

/// Writes `name` in `dir` via a synced temp file and rename, then syncs the directory.
fn write_durably(dir: &Path, name: &str, bytes: &[u8]) -> Result<(), PoolError> {
    use std::io::Write;
    let fail = |err: std::io::Error| PoolError::Launch(format!("codex: writing {name}: {err}"));
    let temp = dir.join(format!(".{name}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true).truncate(true);
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp).map_err(fail)?;
    file.write_all(bytes).map_err(fail)?;
    file.sync_all().map_err(fail)?;
    std::fs::rename(&temp, dir.join(name)).map_err(fail)?;
    std::fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(fail)
}

/// A live connection to one `codex app-server` instance and the directory that records its bindings.
pub struct CodexHost {
    dir: PathBuf,
    conn: Arc<Conn>,
}

impl CodexHost {
    fn bindings_dir(&self) -> PathBuf {
        self.dir.join(BINDINGS_DIR)
    }

    fn read_record(&self, session_bind_token: &str) -> Result<Option<BindingRecord>, PoolError> {
        read_record(&self.bindings_dir().join(binding_file(session_bind_token)))
    }

    fn write_record(&self, record: &BindingRecord) -> Result<(), PoolError> {
        let bytes = serde_json::to_vec(record)
            .map_err(|error| PoolError::Launch(format!("codex: binding record: {error}")))?;
        write_durably(
            &self.bindings_dir(),
            &binding_file(&record.session_bind_token),
            &bytes,
        )
    }

    fn records(&self) -> Result<Vec<BindingRecord>, PoolError> {
        let entries = match std::fs::read_dir(self.bindings_dir()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(PoolError::Launch(format!("codex: bindings: {error}"))),
        };
        let mut records = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let visible = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".json") && !name.starts_with('.'));
            if visible && let Some(record) = read_record(&path)? {
                records.push(record);
            }
        }
        Ok(records)
    }

    async fn loaded_threads(&self) -> Result<BTreeSet<String>, RpcError> {
        let mut loaded = BTreeSet::new();
        let mut cursor = Value::Null;
        loop {
            let page = self
                .conn
                .request("thread/loaded/list", json!({ "cursor": cursor }))
                .await?;
            let ids = page
                .get("data")
                .and_then(Value::as_array)
                .and_then(|data| data.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                .ok_or_else(|| RpcError::Lost("malformed thread/loaded/list reply".into()))?;
            loaded.extend(ids.into_iter().map(str::to_owned));
            match page.get("nextCursor").filter(|next| !next.is_null()) {
                Some(next) => cursor = next.clone(),
                None => return Ok(loaded),
            }
        }
    }
}

fn read_record(path: &Path) -> Result<Option<BindingRecord>, PoolError> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| PoolError::Launch(format!("codex: {}: {error}", path.display()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(PoolError::Launch(format!(
            "codex: {}: {error}",
            path.display()
        ))),
    }
}

/// Starts `codex app-server --listen unix://…` detached in its own process group so it outlives akortd.
pub struct CodexLauncher {
    config: CodexConfig,
    host: Arc<dyn ProcessHost>,
}

impl CodexLauncher {
    fn record_of(dir: &Path) -> Result<HostRecord, PoolError> {
        let bytes = std::fs::read(dir.join(HOST_FILE))
            .map_err(|error| PoolError::Unverified(format!("codex host record: {error}")))?;
        serde_json::from_slice(&bytes)
            .map_err(|error| PoolError::Unverified(format!("codex host record: {error}")))
    }

    fn signal(&self, record: &HostRecord) -> Result<TerminateOutcome, PoolError> {
        let leader = SessionLaunch {
            pid: Some(record.pid),
            start_identity: Some(record.start_identity.clone()),
            external_session_id: String::new(),
            control_channel_uri: None,
            session_bind_token: String::new(),
            process_group_token: None,
        };
        terminate_verified(self.host.as_ref(), &leader)
    }

    async fn await_ready(
        &self,
        socket: &Path,
        record: &HostRecord,
    ) -> Result<Arc<Conn>, PoolError> {
        let deadline = Instant::now() + self.config.startup_timeout;
        let mut delay = Duration::from_millis(10);
        loop {
            let last = match Conn::open(socket, self.config.request_timeout, self.config.ingress())
                .await
            {
                Ok(conn) => return Ok(conn),
                Err(error) => error,
            };
            if self.host.inspect(record.pid, &record.start_identity) != Liveness::Alive {
                return Err(PoolError::Launch(format!(
                    "codex app-server exited before listening ({last}); see {}",
                    socket.with_file_name(LOG_FILE).display()
                )));
            }
            if Instant::now() >= deadline {
                return Err(PoolError::Launch(format!(
                    "codex app-server not ready after {:?}: {last}",
                    self.config.startup_timeout
                )));
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(250));
        }
    }
}

impl HostLauncher for CodexLauncher {
    type Handle = CodexHost;

    fn start<'a>(
        &'a self,
        account_key: &'a str,
        instance_id: &'a str,
    ) -> Io<'a, Result<StartedHost<CodexHost>, PoolError>> {
        Box::pin(async move {
            let dir = self.config.state_dir.join(instance_id);
            let socket = dir.join(SOCKET_FILE);
            if socket.as_os_str().len() > SUN_PATH_MAX {
                return Err(PoolError::LaunchRefused(format!(
                    "codex: control socket path {} exceeds {SUN_PATH_MAX} bytes",
                    socket.display()
                )));
            }
            let mut dirs = std::fs::DirBuilder::new();
            dirs.recursive(true);
            std::os::unix::fs::DirBuilderExt::mode(&mut dirs, 0o700);
            dirs.create(dir.join(BINDINGS_DIR))
                .map_err(|error| PoolError::Launch(format!("codex: {}: {error}", dir.display())))?;
            let log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join(LOG_FILE))
                .map_err(|error| PoolError::Launch(format!("codex: opening log: {error}")))?;
            let log_err = log
                .try_clone()
                .map_err(|error| PoolError::Launch(format!("codex: opening log: {error}")))?;
            let uri = socket_uri(&socket);
            let mut command = std::process::Command::new(&self.config.binary);
            command
                .args(["app-server", "--listen", &uri])
                .current_dir(&dir)
                .envs(&self.config.env)
                .stdin(std::process::Stdio::null())
                .stdout(log)
                .stderr(log_err);
            std::os::unix::process::CommandExt::process_group(&mut command, 0);
            let mut child = command.spawn().map_err(|error| {
                let message = format!("codex: spawning {:?}: {error}", self.config.binary);
                match error.kind() {
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied => {
                        PoolError::LaunchRefused(message)
                    }
                    _ => PoolError::Launch(message),
                }
            })?;
            let pid = child.id();
            let Some(start_identity) = ProcfsHost::start_identity(pid) else {
                let _ = child.kill();
                let _ = child.wait();
                return Err(PoolError::Launch(
                    "codex: app-server has no verifiable identity".into(),
                ));
            };
            // Reaps the host if it exits while akortd lives; after akortd exits, init adopts it.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            let record = HostRecord {
                pid,
                start_identity,
                account_key: account_key.to_owned(),
            };
            let ready = match serde_json::to_vec(&record) {
                Ok(bytes) => match write_durably(&dir, HOST_FILE, &bytes) {
                    Ok(()) => self.await_ready(&socket, &record).await,
                    Err(error) => Err(error),
                },
                Err(error) => Err(PoolError::Launch(format!("codex: host record: {error}"))),
            };
            match ready {
                Ok(conn) => Ok(StartedHost {
                    handle: CodexHost { dir, conn },
                    control_channel_uri: uri,
                }),
                Err(error) => {
                    if let Err(stop) = self.signal(&record) {
                        tracing::warn!(%stop, "could not stop a codex app-server that never became ready");
                    }
                    Err(error)
                }
            }
        })
    }

    fn connect<'a>(&'a self, uri: &'a str) -> Io<'a, Result<CodexHost, PoolError>> {
        Box::pin(async move {
            let socket = socket_path(uri)
                .ok_or_else(|| PoolError::Launch(format!("codex: not a unix:// URI: {uri}")))?;
            let dir = socket
                .parent()
                .ok_or_else(|| PoolError::Launch(format!("codex: no instance dir in {uri}")))?
                .to_path_buf();
            let conn = Conn::open(&socket, self.config.request_timeout, self.config.ingress())
                .await
                .map_err(|error| PoolError::Launch(format!("codex: {error}")))?;
            Ok(CodexHost { dir, conn })
        })
    }

    fn is_alive(&self, handle: &CodexHost) -> bool {
        handle.conn.is_open()
    }

    fn stop<'a>(&'a self, handle: &'a CodexHost) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            handle.conn.close("codex host stopped");
            let record = Self::record_of(&handle.dir)?;
            self.signal(&record).map(|_| ())
        })
    }

    fn write_binding<'a>(
        &'a self,
        handle: &'a CodexHost,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            handle.write_record(&BindingRecord {
                resume_attempt_id: binding.resume_attempt_id.clone(),
                session_gen: binding.session_gen,
                session_bind_token: binding.session_bind_token.clone(),
                control_channel_uri: binding.control_channel_uri.clone(),
                thread_id: None,
                unbound: false,
            })
        })
    }

    /// Only a live binding record is ever held; its thread counts once loaded in the live host, and an unconfirmed one is matched against unconfirmed loaded threads' `threadSource` tags.
    fn lookup<'a>(
        &'a self,
        handle: &'a CodexHost,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<HostLookup, PoolError>> {
        Box::pin(async move {
            let rpc = |error: RpcError| error.into_pool("lookup");
            let token = &binding.session_bind_token;
            let Some(mut record) = handle.read_record(token)?.filter(|record| !record.unbound)
            else {
                return Ok(HostLookup::Unknown);
            };
            let loaded = handle.loaded_threads().await.map_err(rpc)?;
            if let Some(thread_id) = &record.thread_id {
                return Ok(HostLookup::Held(HostBinding {
                    binding: record.binding(),
                    external_session_id: loaded.contains(thread_id).then(|| thread_id.clone()),
                }));
            }
            let confirmed: BTreeSet<String> = handle
                .records()?
                .into_iter()
                .filter_map(|record| record.thread_id)
                .collect();
            let tag = bind_tag(token);
            let mut found = None;
            for thread_id in loaded.iter().filter(|id| !confirmed.contains(*id)) {
                let read = handle
                    .conn
                    .request("thread/read", json!({ "threadId": thread_id }))
                    .await
                    .map_err(rpc)?;
                if str_at(&read, "/thread/threadSource") == Some(tag.as_str()) {
                    found = Some(thread_id.clone());
                    break;
                }
            }
            if let Some(thread_id) = &found {
                record.thread_id = Some(thread_id.clone());
                handle.write_record(&record)?;
            }
            Ok(HostLookup::Held(HostBinding {
                binding: record.binding(),
                external_session_id: found,
            }))
        })
    }

    fn stored_binding<'a>(
        &'a self,
        handle: &'a CodexHost,
        session_bind_token: &'a str,
    ) -> Io<'a, Result<Option<DurableBinding>, PoolError>> {
        Box::pin(async move {
            Ok(handle
                .read_record(session_bind_token)?
                .map(|record| DurableBinding {
                    binding: record.binding(),
                    unbound: record.unbound,
                }))
        })
    }

    fn remove_binding<'a>(
        &'a self,
        handle: &'a CodexHost,
        binding: &'a SessionBinding,
        _proof: &'a UnbindProof,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let thread_id = handle
                .read_record(&binding.session_bind_token)?
                .and_then(|record| record.thread_id);
            handle.write_record(&BindingRecord {
                resume_attempt_id: binding.resume_attempt_id.clone(),
                session_gen: binding.session_gen,
                session_bind_token: binding.session_bind_token.clone(),
                control_channel_uri: binding.control_channel_uri.clone(),
                thread_id,
                unbound: true,
            })
        })
    }
}

struct Delivered {
    attempt: TurnAttempt,
    accepted: TurnAccepted,
    turn_id: String,
    cancel_requested: bool,
    /// Reported to the observer; an interrupt refused after this is a benign race, not a rejection.
    settled: bool,
}

#[derive(Default)]
struct Book {
    delivered: BTreeMap<String, Delivered>,
    /// `turn/start` was sent but its answer lost; the host may be running these.
    uncertain: BTreeSet<String>,
    closed: Option<String>,
}

/// The part of a session its event pump needs; it holds no host reference, so a dropped adapter frees the host.
struct Core {
    agent_id: String,
    /// The binding's own identity; every usage sample carries it, never the live session's.
    identity: SampleSession,
    model: Mutex<String>,
    /// The thread's cumulative `total.totalTokens` last counted; a snapshot that does not advance it repeats a call already counted.
    counted_total: Mutex<u64>,
    /// What proves the host process gone when the control socket closes.
    host: Option<HostProof>,
    /// Bytes of events for unclaimed turns held back; older ones are dropped past it.
    orphan_bytes_max: usize,
    thread_id: String,
    book: Mutex<Book>,
}

/// One codex thread bound to an akort session, keyed in [`CodexAppServer`] by its `session_bind_token`.
struct Session {
    core: Arc<Core>,
    account_key: String,
    binding: SessionBinding,
    instance: Arc<HostInstance<CodexHost>>,
    events: Arc<Inbox>,
    observer: Option<Arc<dyn TurnObserver>>,
    /// Created by this daemon, so it cannot hold a turn this daemon did not deliver.
    fresh: bool,
    /// Serialises `turn/start` per session so a retried intent is never sent twice.
    delivery: tokio::sync::Mutex<()>,
    pump: Mutex<Option<JoinHandle<()>>>,
}

impl Session {
    fn launch(&self) -> SessionLaunch {
        in_process_launch(self.core.thread_id.clone(), &self.binding)
    }
}

pub struct CodexAppServer {
    supervisor: SharedHostSupervisor<CodexLauncher>,
    observer: Option<Arc<dyn TurnObserver>>,
    sessions: Mutex<BTreeMap<String, Arc<Session>>>,
    steer_since: Option<Version>,
}

impl CodexAppServer {
    pub fn new(host: Arc<dyn ProcessHost>, config: CodexConfig) -> Self {
        let steer_since = config.steer_since;
        Self {
            supervisor: SharedHostSupervisor::new(CodexLauncher { config, host }),
            observer: None,
            sessions: Mutex::new(BTreeMap::new()),
            steer_since,
        }
    }

    pub fn with_observer(mut self, observer: Arc<dyn TurnObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub fn observer(&self) -> Option<&Arc<dyn TurnObserver>> {
        self.observer.as_ref()
    }

    fn session(&self, launch: &SessionLaunch) -> Result<Arc<Session>, PoolError> {
        self.sessions
            .lock()
            .get(&launch.session_bind_token)
            .filter(|session| session.core.thread_id == launch.external_session_id)
            .cloned()
            .ok_or_else(|| {
                PoolError::Launch(format!(
                    "codex: no live session for {}",
                    launch.external_session_id
                ))
            })
    }

    /// The account's current host, which must be the one `binding` was prepared on.
    async fn bound_host(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Result<Arc<HostInstance<CodexHost>>, PoolError> {
        self.supervisor
            .reserve_binding(&key.account_key, binding)
            .await?;
        let instance = self.supervisor.ensure(&key.account_key).await?;
        if binding.control_channel_uri.as_deref() != Some(&instance.control_channel_uri) {
            return Err(PoolError::BindingMismatch(
                "codex host was replaced after prepare".into(),
            ));
        }
        Ok(instance)
    }

    /// Creates or loads a thread under `binding`; `resume` names the thread to load.
    async fn open(
        &self,
        key: &SessionKey,
        spec: &LaunchSpec,
        binding: &SessionBinding,
        resume: Option<&str>,
    ) -> Result<SessionLaunch, PoolError> {
        let instance = self.bound_host(key, binding).await?;
        let mut params = json!({ "cwd": spec.cwd, "approvalPolicy": "never" });
        if let Some(model) = &spec.model {
            params["model"] = json!(model);
        }
        let method = match resume {
            Some(thread_id) => {
                params["threadId"] = json!(thread_id);
                params["excludeTurns"] = json!(true);
                "thread/resume"
            }
            None => {
                params["threadSource"] = json!(bind_tag(&binding.session_bind_token));
                params["ephemeral"] = json!(false);
                "thread/start"
            }
        };
        let opened = match instance.handle.conn.request(method, params).await {
            Ok(opened) => opened,
            // An error can follow thread creation, so the binding stays held for reattach to judge.
            Err(error) => return Err(error.into_pool(method)),
        };
        let thread_id = str_at(&opened, "/thread/id")
            .filter(|id| resume.is_none_or(|wanted| wanted == *id))
            .ok_or_else(|| {
                PoolError::BindingMismatch(format!("codex {method} returned another thread"))
            })?
            .to_owned();
        match instance.handle.read_record(&binding.session_bind_token) {
            Ok(Some(mut record)) => {
                record.thread_id = Some(thread_id.clone());
                if let Err(error) = instance.handle.write_record(&record) {
                    tracing::warn!(%error, "codex binding left unconfirmed; reattach falls back to its tag");
                }
            }
            Ok(None) => {
                return Err(PoolError::BindingMismatch(
                    "codex binding record vanished during the session RPC".into(),
                ));
            }
            Err(error) => tracing::warn!(%error, "codex binding record unreadable"),
        }
        let counted = self.counted_before(key, &thread_id).await;
        let session = self.attach(key, binding, instance, thread_id, resume.is_none(), counted)?;
        if let Some(model) = str_at(&opened, "/model") {
            *session.core.model.lock() = model.to_owned();
        }
        Ok(session.launch())
    }

    /// The thread total already counted: the committed watermark, or a live session's own count when its settle has not committed yet.
    async fn counted_before(&self, key: &SessionKey, thread_id: &str) -> u64 {
        let committed = match &self.observer {
            Some(observer) => observer.thread_watermark(&key.account_key, thread_id).await,
            None => 0,
        };
        let live = self
            .sessions
            .lock()
            .values()
            .filter(|session| session.core.thread_id == thread_id)
            .map(|session| *session.core.counted_total.lock())
            .max()
            .unwrap_or(0);
        committed.max(live)
    }

    fn attach(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
        instance: Arc<HostInstance<CodexHost>>,
        thread_id: String,
        fresh: bool,
        counted: u64,
    ) -> Result<Arc<Session>, PoolError> {
        let events = Inbox::new(instance.handle.conn.space.clone());
        if !instance.handle.conn.route(&thread_id, events.clone()) {
            return Err(PoolError::Launch("codex host connection closed".into()));
        }
        let launcher = self.supervisor.launcher();
        let host = CodexLauncher::record_of(&instance.handle.dir)
            .ok()
            .map(|record| HostProof {
                host: launcher.host.clone(),
                pid: record.pid,
                start_identity: record.start_identity,
                grace: launcher.config.exit_grace,
            });
        let core = Arc::new(Core {
            agent_id: key.agent_id.clone(),
            identity: key.sample_session(binding.session_gen),
            model: Mutex::new(String::new()),
            counted_total: Mutex::new(counted),
            host,
            orphan_bytes_max: launcher.config.ingress().spill,
            thread_id,
            book: Mutex::new(Book::default()),
        });
        let pump = tokio::spawn(pump(core.clone(), events.clone(), self.observer.clone()));
        let session = Arc::new(Session {
            core,
            account_key: key.account_key.clone(),
            binding: binding.clone(),
            instance,
            events,
            observer: self.observer.clone(),
            fresh,
            delivery: tokio::sync::Mutex::new(()),
            pump: Mutex::new(Some(pump)),
        });
        let replaced = self
            .sessions
            .lock()
            .insert(binding.session_bind_token.clone(), session.clone());
        if let Some(pump) = replaced.and_then(|replaced| replaced.pump.lock().take()) {
            pump.abort();
        }
        Ok(session)
    }

    /// Stops routing a session's events and settles whatever it still had in flight.
    fn detach(&self, session: &Session, reason: &str) {
        let conn = &session.instance.handle.conn;
        if conn.unroute(&session.core.thread_id).is_some() {
            session.events.control(Inbound::Closed {
                reason: reason.to_owned(),
                remote: false,
            });
        }
    }

    async fn reattach_live(
        &self,
        key: &SessionKey,
        binding: &SessionBinding,
    ) -> Result<Reattached, ReattachRefused> {
        let existing = self
            .sessions
            .lock()
            .get(&binding.session_bind_token)
            .cloned();
        if let Some(session) = existing {
            if session.binding != *binding {
                return Err(ReattachRefused::Mismatch);
            }
            if session.instance.handle.conn.is_open() {
                return Ok(Reattached {
                    launch: session.launch(),
                    session_gen: binding.session_gen,
                });
            }
            self.sessions.lock().remove(&binding.session_bind_token);
        }
        let target = self.supervisor.reattach(&key.account_key, binding).await?;
        let conn = target.instance.handle.conn.clone();
        let counted = self.counted_before(key, &target.external_session_id).await;
        let session = self
            .attach(
                key,
                binding,
                target.instance,
                target.external_session_id.clone(),
                false,
                counted,
            )
            .map_err(|_| ReattachRefused::Mismatch)?;
        // A new connection only sees a loaded thread's events once it resumes (subscribes to) it.
        let subscribe = json!({ "threadId": target.external_session_id, "excludeTurns": true });
        let subscribed = conn
            .request("thread/resume", subscribe)
            .await
            .ok()
            .filter(|resumed| {
                str_at(resumed, "/thread/id") == Some(target.external_session_id.as_str())
            });
        let Some(subscribed) = subscribed else {
            self.sessions.lock().remove(&binding.session_bind_token);
            self.detach(&session, "codex reattach could not subscribe");
            return Err(ReattachRefused::Mismatch);
        };
        if let Some(model) = str_at(&subscribed, "/model") {
            model.clone_into(&mut session.core.model.lock());
        }
        Ok(Reattached {
            launch: session.launch(),
            session_gen: binding.session_gen,
        })
    }
}

impl Observed for CodexAppServer {
    fn with_observer(self, observer: Arc<dyn TurnObserver>) -> Self {
        CodexAppServer::with_observer(self, observer)
    }
}

/// The provider path an account without its own route endpoint is probed on.
pub const CODEX_API_BASE: &str = "https://api.openai.com";

impl RuntimeAdapter for CodexAppServer {
    fn adapter_key(&self) -> &'static str {
        "codex"
    }

    fn probe<'a>(
        &'a self,
        target: &'a crate::harness::pool::ProbeTarget,
    ) -> Io<'a, crate::harness::pool::ProbeOutcome> {
        Box::pin(crate::harness::outage::probe_fixed_base(
            target,
            CODEX_API_BASE,
        ))
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::Multiplexed
    }

    /// Ensures the account's reconnectable host; its URI is persisted before any session RPC.
    fn prepare<'a>(
        &'a self,
        key: &'a SessionKey,
        _spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        Box::pin(async move {
            let instance = self.supervisor.ensure(&key.account_key).await?;
            Ok(Prepared {
                control_channel_uri: Some(instance.control_channel_uri.clone()),
            })
        })
    }

    fn spawn<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(self.open(key, spec, binding, None))
    }

    fn resume<'a>(
        &'a self,
        key: &'a SessionKey,
        spec: &'a LaunchSpec,
        external_session_id: &'a str,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        Box::pin(self.open(key, spec, binding, Some(external_session_id)))
    }

    fn reattach<'a>(
        &'a self,
        key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(self.reattach_live(key, binding))
    }

    /// Unbinds the session only; the shared host keeps serving the account's other sessions.
    fn terminate<'a>(
        &'a self,
        launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async move {
            let owned = self.sessions.lock().remove(&launch.session_bind_token);
            let Some(session) = owned else {
                return terminate_detached(&self.supervisor, launch, "codex").await;
            };
            self.detach(&session, "codex session terminated");
            let pump = session.pump.lock().take();
            if let Some(pump) = pump {
                let _ = pump.await;
            }
            let conn = &session.instance.handle.conn;
            let unsubscribe = json!({ "threadId": session.core.thread_id });
            if let Err(error) = conn.request("thread/unsubscribe", unsubscribe).await {
                tracing::debug!(?error, "codex thread/unsubscribe failed");
            }
            match self
                .supervisor
                .unbind(
                    &session.account_key,
                    &session.binding,
                    &session.core.thread_id,
                )
                .await?
            {
                true => Ok(TerminateOutcome::NotRunning),
                false => Err(PoolError::BindingMismatch(format!(
                    "codex: no host proof that binding {} is gone",
                    session.binding.session_bind_token
                ))),
            }
        })
    }

    fn deliver_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        turn: &'a TurnRequest,
    ) -> Io<'a, Result<TurnAccepted, PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let turn = turn.clone();
            // Detached so a dropped caller cannot leave a sent but unrecorded turn.
            tokio::spawn(deliver(session, turn))
                .await
                .map_err(|error| PoolError::Launch(format!("codex: delivery task: {error}")))?
        })
    }

    fn reconcile_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        intent_key: &'a str,
    ) -> Io<'a, TurnReconcile> {
        Box::pin(async move {
            let Ok(session) = self.session(launch) else {
                return TurnReconcile::Unknown(format!(
                    "codex session {} is not live in this daemon",
                    launch.external_session_id
                ));
            };
            let _delivery = session.delivery.lock().await;
            let book = session.core.book.lock();
            if let Some(delivered) = book.delivered.get(intent_key) {
                return TurnReconcile::Accepted(delivered.accepted.clone());
            }
            if book.uncertain.contains(intent_key) {
                return TurnReconcile::Unknown("codex turn/start answer was lost".into());
            }
            match session.fresh {
                true => TurnReconcile::NotExecuted,
                false => TurnReconcile::Unknown(
                    "codex session was resumed or reattached; earlier deliveries are not visible"
                        .into(),
                ),
            }
        })
    }

    /// Sends `turn/interrupt` for the attempt's codex turn; it settles `Cancelled` when codex reports it interrupted.
    fn cancel_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let turn_id = {
                let _delivery = session.delivery.lock().await;
                let mut book = session.core.book.lock();
                match book.delivered.get_mut(&attempt.intent_key) {
                    Some(delivered) if delivered.attempt == *attempt => {
                        delivered.cancel_requested = true;
                        delivered.turn_id.clone()
                    }
                    _ => return Ok(()),
                }
            };
            let interrupt = json!({ "threadId": session.core.thread_id, "turnId": turn_id });
            let refused = session
                .instance
                .handle
                .conn
                .request("turn/interrupt", interrupt)
                .await
                .err();
            match refused {
                None => Ok(()),
                Some(RpcError::Rejected(..)) if settled(&session.core, &attempt.intent_key) => {
                    Ok(())
                }
                Some(error) => Err(error.into_pool("turn/interrupt")),
            }
        })
    }

    /// Injects `text` into the attempt's running codex turn with `turn/steer`, on a host at or above the pinned version.
    fn steer_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        text: &'a str,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let conn = &session.instance.handle.conn;
            if !matches!((self.steer_since, conn.version()), (Some(pin), Some(host)) if host >= pin)
            {
                return Err(PoolError::Unsupported("steer_turn"));
            }
            let turn_id = {
                let _delivery = session.delivery.lock().await;
                let book = session.core.book.lock();
                match book.delivered.get(&attempt.intent_key) {
                    Some(delivered) if delivered.attempt == *attempt && !delivered.settled => {
                        delivered.turn_id.clone()
                    }
                    _ => {
                        return Err(PoolError::TurnRejected(
                            "codex: the attempt is not a running turn".into(),
                        ));
                    }
                }
            };
            let steer = json!({
                "threadId": session.core.thread_id,
                "expectedTurnId": turn_id,
                "input": [{ "type": "text", "text": text }],
            });
            let answered = conn
                .request("turn/steer", steer)
                .await
                .map_err(|error| error.into_pool("turn/steer"))?;
            match str_at(&answered, "/turnId") == Some(turn_id.as_str()) {
                true => Ok(()),
                false => Err(PoolError::Launch(
                    "codex: turn/steer answered for another turn".into(),
                )),
            }
        })
    }

    fn turn_identity<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
    ) -> Io<'a, Option<String>> {
        Box::pin(async move {
            let session = self.session(launch).ok()?;
            let book = session.core.book.lock();
            book.delivered
                .get(&attempt.intent_key)
                .filter(|delivered| delivered.attempt == *attempt)
                .map(|delivered| delivered.turn_id.clone())
        })
    }

    /// Adopts the persisted `provider_turn_id` into a reattached session: a turn still running settles through the pump, one that already ended is reported now.
    fn resume_tracking<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: Option<&'a str>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let session = self.session(launch)?;
            let Some(turn_id) = provider_turn_id else {
                return Err(PoolError::Unsupported(
                    "resume_tracking without a provider turn id",
                ));
            };
            let _delivery = session.delivery.lock().await;
            if let Some(delivered) = session.core.book.lock().delivered.get(&attempt.intent_key) {
                return match delivered.attempt == *attempt && delivered.turn_id == turn_id {
                    true => Ok(()),
                    false => Err(PoolError::BindingMismatch(format!(
                        "codex: {} already tracks another turn",
                        attempt.intent_key
                    ))),
                };
            }
            let conn = &session.instance.handle.conn;
            let turn = find_turn(conn, &session.core.thread_id, turn_id)
                .await
                .map_err(|error| error.into_pool("thread/turns/list"))?
                .ok_or_else(|| {
                    PoolError::Launch(format!("codex: the thread has no turn {turn_id}"))
                })?;
            let Some(status) = turn_status(&turn) else {
                return Err(PoolError::Launch(format!(
                    "codex: turn {turn_id} has no known status"
                )));
            };
            let ended = status != TurnStatus::InProgress;
            {
                let mut book = session.core.book.lock();
                if let Some(reason) = &book.closed {
                    return Err(PoolError::Launch(format!(
                        "codex: session closed: {reason}"
                    )));
                }
                book.delivered.insert(
                    attempt.intent_key.clone(),
                    Delivered {
                        attempt: attempt.clone(),
                        accepted: TurnAccepted {
                            runtime_ack_id: ack_id(&session.core.thread_id, turn_id),
                        },
                        turn_id: turn_id.to_owned(),
                        cancel_requested: false,
                        settled: ended,
                    },
                );
                if !ended
                    && !session
                        .events
                        .control(Inbound::Claim(turn_id.to_owned(), attempt.clone()))
                {
                    book.delivered.remove(&attempt.intent_key);
                    return Err(PoolError::Launch("codex session closed".into()));
                }
            }
            if let Some(outcome) = turn_outcome(&turn, false)
                && let Some(observer) = &session.observer
            {
                let agent_id = &session.core.agent_id;
                if let Some(signal) = turn_signal(&turn) {
                    observer.on_provider_error(agent_id, attempt, signal).await;
                }
                observer.on_turn_settled(agent_id, attempt, outcome).await;
            }
            Ok(())
        })
    }

    /// Interrupts `provider_turn_id` only after the thread proves it is running; an unproven turn is never reported as cancelled.
    fn cancel_provider_turn<'a>(
        &'a self,
        launch: &'a SessionLaunch,
        attempt: &'a TurnAttempt,
        provider_turn_id: &'a str,
    ) -> Io<'a, CancelOutcome> {
        Box::pin(async move {
            let Ok(session) = self.session(launch) else {
                return CancelOutcome::Unknown;
            };
            {
                let _delivery = session.delivery.lock().await;
                let mut book = session.core.book.lock();
                if let Some(delivered) = book.delivered.get_mut(&attempt.intent_key) {
                    if delivered.attempt != *attempt || delivered.turn_id != provider_turn_id {
                        return CancelOutcome::Unknown;
                    }
                    if delivered.settled {
                        return CancelOutcome::AlreadyTerminal;
                    }
                    delivered.cancel_requested = true;
                }
            }
            let conn = &session.instance.handle.conn;
            let thread_id = &session.core.thread_id;
            let running = |turn: Result<Option<Value>, RpcError>| match turn {
                Ok(Some(turn)) => turn_status(&turn).map(|status| status == TurnStatus::InProgress),
                _ => None,
            };
            match running(find_turn(conn, thread_id, provider_turn_id).await) {
                Some(true) => {}
                Some(false) => return CancelOutcome::AlreadyTerminal,
                None => return CancelOutcome::Unknown,
            }
            let interrupt = json!({ "threadId": thread_id, "turnId": provider_turn_id });
            match conn.request("turn/interrupt", interrupt).await {
                Ok(_) => CancelOutcome::Cancelled,
                Err(_) => match running(find_turn(conn, thread_id, provider_turn_id).await) {
                    Some(false) => CancelOutcome::AlreadyTerminal,
                    _ => CancelOutcome::Unknown,
                },
            }
        })
    }
}

const TURN_LIST_PAGE: u32 = 25;
const TURN_LIST_PAGES: usize = 8;

fn ack_id(thread_id: &str, turn_id: &str) -> String {
    format!("codex:{thread_id}:{turn_id}")
}

/// `turn_id` as the thread lists it, newest first, within the bounded recent history.
async fn find_turn(conn: &Conn, thread_id: &str, turn_id: &str) -> Result<Option<Value>, RpcError> {
    let mut cursor = Value::Null;
    for _ in 0..TURN_LIST_PAGES {
        let page = conn
            .request(
                "thread/turns/list",
                json!({
                    "threadId": thread_id,
                    "itemsView": "notLoaded",
                    "limit": TURN_LIST_PAGE,
                    "cursor": cursor,
                }),
            )
            .await?;
        let found = page
            .get("data")
            .and_then(Value::as_array)
            .and_then(|turns| {
                turns
                    .iter()
                    .find(|turn| str_at(turn, "/id") == Some(turn_id))
            });
        if let Some(turn) = found {
            return Ok(Some(turn.clone()));
        }
        match str_at(&page, "/nextCursor") {
            Some(next) => cursor = json!(next),
            None => return Ok(None),
        }
    }
    Ok(None)
}

fn turn_input(turn: &TurnRequest) -> Value {
    let mut input = Vec::new();
    if let Some(replay) = &turn.replay {
        input.push(json!({ "type": "text", "text": render_replay(replay) }));
    }
    input.push(json!({ "type": "text", "text": turn.text }));
    Value::Array(input)
}

async fn deliver(session: Arc<Session>, turn: TurnRequest) -> Result<TurnAccepted, PoolError> {
    let _delivery = session.delivery.lock().await;
    let intent_key = &turn.attempt.intent_key;
    {
        let book = session.core.book.lock();
        if let Some(delivered) = book.delivered.get(intent_key) {
            return Ok(delivered.accepted.clone());
        }
        if book.uncertain.contains(intent_key) {
            return Err(PoolError::Launch(format!(
                "codex: delivery of {intent_key} has an unknown outcome; reconcile it"
            )));
        }
        if let Some(reason) = &book.closed {
            return Err(PoolError::Launch(format!(
                "codex: session closed: {reason}"
            )));
        }
    }
    let params = json!({
        "threadId": session.core.thread_id,
        "input": turn_input(&turn),
        "clientUserMessageId": intent_key,
    });
    let started = session
        .instance
        .handle
        .conn
        .request("turn/start", params)
        .await;
    let turn_id = match started {
        Ok(started) => str_at(&started, "/turn/id").map(str::to_owned),
        Err(RpcError::Lost(detail)) => {
            session
                .core
                .book
                .lock()
                .uncertain
                .insert(intent_key.clone());
            return Err(RpcError::Lost(detail).into_pool("turn/start"));
        }
        Err(error) => {
            let signal = match &error {
                RpcError::Rejected(_, message, data) => rejection_signal(message, data.as_ref()),
                _ => None,
            };
            if let (Some(signal), Some(observer)) = (&signal, &session.observer) {
                observer
                    .on_provider_error(&session.core.agent_id, &turn.attempt, signal.clone())
                    .await;
            }
            // An error response to turn/start is the host refusing it: the turn never started.
            let error = error.into_pool("turn/start");
            return Err(match signal {
                Some(signal) => PoolError::Refused {
                    error: Box::new(error),
                    signal: Box::new(signal),
                },
                None => error,
            });
        }
    };
    let Some(turn_id) = turn_id else {
        session
            .core
            .book
            .lock()
            .uncertain
            .insert(intent_key.clone());
        return Err(PoolError::Launch(
            "codex: turn/start answered without a turn id".into(),
        ));
    };
    let accepted = TurnAccepted {
        runtime_ack_id: ack_id(&session.core.thread_id, &turn_id),
    };
    {
        let mut book = session.core.book.lock();
        book.delivered.insert(
            intent_key.clone(),
            Delivered {
                attempt: turn.attempt.clone(),
                accepted: accepted.clone(),
                turn_id: turn_id.clone(),
                cancel_requested: false,
                settled: false,
            },
        );
        // A session that closed meanwhile cannot claim the turn; it stays open until its outcome is proven.
        session
            .events
            .control(Inbound::Claim(turn_id, turn.attempt.clone()));
    }
    Ok(accepted)
}

struct LiveTurn {
    attempt: TurnAttempt,
    usage: Option<Value>,
    /// Sum of every model call's `last` breakdown this turn.
    calls: CallUsage,
}

impl LiveTurn {
    fn new(attempt: TurnAttempt) -> Self {
        Self {
            attempt,
            usage: None,
            calls: CallUsage::default(),
        }
    }

    /// Adds `last` only when the thread's cumulative total advanced past what was already counted.
    fn add_call(&mut self, core: &Core, usage: &Value) {
        let total = u64_at(usage, "/total/totalTokens");
        {
            let mut counted = core.counted_total.lock();
            if total <= *counted {
                return;
            }
            *counted = total;
        }
        let input = u64_at(usage, "/last/inputTokens");
        let cached = u64_at(usage, "/last/cachedInputTokens");
        let calls = &mut self.calls;
        calls.uncached_input_tokens += input.saturating_sub(cached);
        calls.cached_read_tokens += cached;
        calls.output_tokens += u64_at(usage, "/last/outputTokens");
        calls.reasoning_tokens += u64_at(usage, "/last/reasoningOutputTokens");
        calls.context_window_tokens = u64_at(usage, "/modelContextWindow");
    }
}

/// Applies a session's inbound events in order, reporting each to the observer under its claimed attempt.
async fn pump(core: Arc<Core>, inbound: Arc<Inbox>, observer: Option<Arc<dyn TurnObserver>>) {
    let observer = observer.as_deref();
    let mut turns: HashMap<String, LiveTurn> = HashMap::new();
    let mut orphans: VecDeque<(String, Value, usize)> = VecDeque::new();
    let mut orphan_bytes = 0usize;
    while let Some(message) = inbound.recv().await {
        match message {
            Inbound::Claim(turn_id, attempt) => {
                turns.insert(turn_id.clone(), LiveTurn::new(attempt));
                let (held, kept): (VecDeque<_>, VecDeque<_>) =
                    orphans.drain(..).partition(|(id, ..)| *id == turn_id);
                orphans = kept;
                orphan_bytes = orphans.iter().map(|(.., size)| size).sum();
                for (_, event, _) in held {
                    apply(&core, &mut turns, &turn_id, &event, observer).await;
                }
            }
            Inbound::Event(event, size) => {
                let Some(turn_id) = str_at(&event, "/params/turnId")
                    .or_else(|| str_at(&event, "/params/turn/id"))
                    .map(str::to_owned)
                else {
                    continue;
                };
                if turns.contains_key(&turn_id) {
                    apply(&core, &mut turns, &turn_id, &event, observer).await;
                } else {
                    orphan_bytes += size;
                    orphans.push_back((turn_id, event, size));
                    while orphans.len() > ORPHAN_EVENTS_KEPT || orphan_bytes > core.orphan_bytes_max
                    {
                        let Some((.., dropped)) = orphans.pop_front() else {
                            break;
                        };
                        orphan_bytes -= dropped;
                    }
                }
            }
            Inbound::Closed { reason, remote } => {
                core.book.lock().closed = Some(reason.clone());
                inbound.close();
                while let Some(late) = inbound.try_recv() {
                    if let Inbound::Claim(turn_id, attempt) = late {
                        turns.insert(turn_id, LiveTurn::new(attempt));
                    }
                }
                // A closed stream says nothing about the turn: only a host seen exiting ends it.
                let host_gone = match (&core.host, remote && !turns.is_empty()) {
                    (Some(proof), true) => proof.exited().await,
                    _ => false,
                };
                if !host_gone {
                    if !turns.is_empty() {
                        tracing::warn!(%reason, open = turns.len(), "codex stream closed with the host still running; turns stay open for reattach");
                    }
                    return;
                }
                for (turn_id, live) in turns.drain() {
                    let outcome = match settle(&core, &turn_id) {
                        true => TurnOutcome::Cancelled,
                        false => TurnOutcome::Failed(reason.clone()),
                    };
                    if let Some(observer) = observer {
                        observer
                            .on_turn_settled(&core.agent_id, &live.attempt, outcome)
                            .await;
                    }
                }
                return;
            }
        }
    }
}

fn cancel_requested(core: &Core, turn_id: &str) -> bool {
    core.book
        .lock()
        .delivered
        .values()
        .any(|delivered| delivered.turn_id == turn_id && delivered.cancel_requested)
}

/// Marks `turn_id` settled before it is reported; returns whether a cancel was requested for it.
fn settle(core: &Core, turn_id: &str) -> bool {
    let mut book = core.book.lock();
    let delivered = book
        .delivered
        .values_mut()
        .find(|delivered| delivered.turn_id == turn_id);
    delivered.is_some_and(|delivered| {
        delivered.settled = true;
        delivered.cancel_requested
    })
}

fn settled(core: &Core, intent_key: &str) -> bool {
    core.book
        .lock()
        .delivered
        .get(intent_key)
        .is_some_and(|delivered| delivered.settled)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnStatus {
    InProgress,
    Completed,
    Interrupted,
    Failed,
}

/// The turn's status when codex named one this adapter knows; anything else proves nothing.
fn turn_status(turn: &Value) -> Option<TurnStatus> {
    match str_at(turn, "/status")? {
        "inProgress" => Some(TurnStatus::InProgress),
        "completed" => Some(TurnStatus::Completed),
        "interrupted" => Some(TurnStatus::Interrupted),
        "failed" => Some(TurnStatus::Failed),
        _ => None,
    }
}

/// The terminal outcome the turn proves, or `None` while it runs or its status is unknown.
fn turn_outcome(turn: &Value, cancelled: bool) -> Option<TurnOutcome> {
    match turn_status(turn)? {
        TurnStatus::InProgress => None,
        TurnStatus::Interrupted => Some(TurnOutcome::Cancelled),
        TurnStatus::Failed => Some(TurnOutcome::Failed(
            str_at(turn, "/error/message")
                .unwrap_or("codex turn failed")
                .to_owned(),
        )),
        TurnStatus::Completed if cancelled => Some(TurnOutcome::Cancelled),
        TurnStatus::Completed => Some(TurnOutcome::Completed),
    }
}

/// The classified provider evidence of a failed turn, if codex attributed the failure to the provider.
fn turn_signal(turn: &Value) -> Option<ProviderSignal> {
    match turn_status(turn) {
        Some(TurnStatus::Failed) => provider_signal(turn.get("error")?, chrono::Utc::now()),
        _ => None,
    }
}

/// The provider evidence in a JSON-RPC error's structured `data`, if the host attached any.
fn rejection_signal(message: &str, data: Option<&Value>) -> Option<ProviderSignal> {
    let info = data?
        .get("codexErrorInfo")
        .or_else(|| data?.get("codex_error_info"))?;
    provider_signal(
        &json!({ "message": message, "codexErrorInfo": info }),
        chrono::Utc::now(),
    )
}

fn provider_signal(error: &Value, now: chrono::DateTime<chrono::Utc>) -> Option<ProviderSignal> {
    let (kind, status) = match error.get("codexErrorInfo")? {
        Value::String(kind) => (kind.as_str(), None),
        Value::Object(info) => {
            let (kind, detail) = info.iter().next()?;
            let status = detail
                .get("httpStatusCode")
                .and_then(Value::as_u64)
                .and_then(|status| u16::try_from(status).ok());
            (kind.as_str(), status)
        }
        _ => return None,
    };
    let wait = retry_hint(str_at(error, "/message").unwrap_or_default());
    let mut signal = ProviderSignal {
        reason_code: format!("codex:{kind}"),
        ..ProviderSignal::default()
    };
    match kind {
        "usageLimitExceeded"
        | "sessionBudgetExceeded"
        | "apiKeySpendLimitExceeded"
        | "projectSpendLimitExceeded"
        | "organizationSpendLimitExceeded" => {
            signal.http_status = Some(429);
            signal.retry_after_ms = wait;
            signal.resets_at = wait.and_then(|ms| {
                now.checked_add_signed(chrono::Duration::milliseconds(i64::try_from(ms).ok()?))
            });
            signal.quota_window = Some(match wait {
                Some(ms) if ms <= FIVE_HOURS_MS => QuotaWindowKind::FiveHour,
                _ => QuotaWindowKind::Weekly,
            });
        }
        "rateLimitExceeded" => {
            signal.http_status = Some(429);
            signal.retry_after_ms = wait;
            signal.quota_window = Some(QuotaWindowKind::Burst);
        }
        "serverOverloaded" => signal.http_status = Some(529),
        "internalServerError" => signal.http_status = Some(500),
        "unauthorized" => {
            signal.http_status = Some(401);
            signal.credential_rejected = true;
        }
        "modelNotFound" => signal.unknown_model = true,
        "httpConnectionFailed"
        | "responseStreamConnectionFailed"
        | "responseStreamDisconnected"
        | "responseTooManyFailedAttempts" => {
            signal.http_status = status;
            signal.network_failure = status.is_none();
        }
        _ => return None,
    }
    Some(signal)
}

const FIVE_HOURS_MS: u64 = 5 * 3_600_000;

/// The wait codex's message names after "in", such as "in 2 days 3 hours 5 minutes" or "in 20s", in milliseconds.
fn retry_hint(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    let mut words = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .skip_while(|word| *word != "in")
        .skip(1)
        .peekable();
    let mut total: Option<u64> = None;
    while let Some(word) = words.next() {
        let digits = word
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(word.len());
        if digits == 0 {
            continue;
        }
        // An oversized count saturates, so the wait reads as unusable rather than absent.
        let count = word[..digits]
            .parse::<u64>()
            .unwrap_or(crate::harness::UNUSABLE_RETRY_AFTER_MS);
        let attached = digits < word.len();
        let unit = match attached {
            true => &word[digits..],
            false => words.peek().copied().unwrap_or_default(),
        };
        let unit_ms: u64 = match unit {
            "d" | "day" | "days" => 86_400_000,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000,
            "m" | "min" | "mins" | "minute" | "minutes" => 60_000,
            "s" | "sec" | "secs" | "second" | "seconds" => 1_000,
            _ => continue,
        };
        if !attached {
            words.next();
        }
        total = Some(
            total
                .unwrap_or(0)
                .saturating_add(count.saturating_mul(unit_ms)),
        );
    }
    total
}

fn changed_lines(diff: &str) -> u64 {
    diff.lines()
        .filter(|line| {
            (line.starts_with('+') && !line.starts_with("+++"))
                || (line.starts_with('-') && !line.starts_with("---"))
        })
        .count() as u64
}

fn tool_call(item: &Value) -> Option<ToolCallEvent> {
    let id = str_at(item, "/id")?.to_owned();
    let (name, arguments) = match str_at(item, "/type")? {
        "commandExecution" => (
            "shell".to_owned(),
            json!({ "command": item.get("command"), "cwd": item.get("cwd") }),
        ),
        "mcpToolCall" => (
            format!(
                "mcp__{}__{}",
                str_at(item, "/server").unwrap_or_default(),
                str_at(item, "/tool").unwrap_or_default()
            ),
            item.get("arguments").cloned().unwrap_or(Value::Null),
        ),
        "dynamicToolCall" => (
            str_at(item, "/tool").unwrap_or_default().to_owned(),
            item.get("arguments").cloned().unwrap_or(Value::Null),
        ),
        "fileChange" => (
            "apply_patch".to_owned(),
            json!({ "changes": item.get("changes") }),
        ),
        _ => return None,
    };
    Some(ToolCallEvent {
        id,
        name,
        arguments_json: arguments.to_string(),
    })
}

async fn apply(
    core: &Core,
    turns: &mut HashMap<String, LiveTurn>,
    turn_id: &str,
    event: &Value,
    observer: Option<&dyn TurnObserver>,
) {
    let Some(live) = turns.get_mut(turn_id) else {
        return;
    };
    let agent_id = core.agent_id.as_str();
    let params = event.get("params").unwrap_or(&Value::Null);
    match str_at(event, "/method").unwrap_or_default() {
        "item/agentMessage/delta" => {
            if let (Some(observer), Some(delta)) = (observer, str_at(params, "/delta")) {
                observer.on_text(agent_id, &live.attempt, delta).await;
            }
        }
        "item/started" => {
            if let (Some(observer), Some(call)) = (observer, params.get("item").and_then(tool_call))
            {
                observer.on_tool_call(agent_id, &live.attempt, call).await;
            }
        }
        "item/completed" => {
            let (Some(observer), Some(item)) = (observer, params.get("item")) else {
                return;
            };
            match str_at(item, "/type") {
                Some("commandExecution") => {
                    let sample = CommandSample {
                        command: str_at(item, "/command").unwrap_or_default().to_owned(),
                        output_bytes: str_at(item, "/aggregatedOutput").map_or(0, |out| out.len())
                            as u64,
                        elapsed: Duration::from_millis(u64_at(item, "/durationMs")),
                    };
                    observer.on_command(agent_id, sample).await;
                }
                Some("fileChange") if str_at(item, "/status") == Some("completed") => {
                    let changes = item.get("changes").and_then(Value::as_array);
                    for change in changes.into_iter().flatten() {
                        if let Some(path) = str_at(change, "/path") {
                            let loc = changed_lines(str_at(change, "/diff").unwrap_or_default());
                            observer.on_file_edit(agent_id, path, loc).await;
                        }
                    }
                }
                _ => {}
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some(usage) = params.get("tokenUsage") {
                live.add_call(core, usage);
                live.usage = Some(usage.clone());
            }
        }
        "turn/completed" => {
            let turn = params.get("turn").unwrap_or(&Value::Null);
            let Some(outcome) = turn_outcome(turn, cancel_requested(core, turn_id)) else {
                tracing::warn!(
                    turn_id,
                    "codex ended a turn without a known terminal status; it stays open"
                );
                return;
            };
            let Some(live) = turns.remove(turn_id) else {
                return;
            };
            settle(core, turn_id);
            let Some(observer) = observer else {
                return;
            };
            if let Some(usage) = &live.usage {
                let sample = UsageSample {
                    context_tokens: u64_at(usage, "/last/inputTokens"),
                    cumulative_input_tokens: u64_at(usage, "/total/inputTokens"),
                    elapsed: Duration::from_millis(u64_at(params, "/turn/durationMs")),
                    session: Some(core.identity.clone()),
                    call: Some(CallUsage {
                        call_key: live.attempt.intent_key.clone(),
                        model_key: core.model.lock().clone(),
                        ..live.calls.clone()
                    }),
                };
                let counted = *core.counted_total.lock();
                observer
                    .on_thread_watermark(
                        agent_id,
                        &live.attempt,
                        &core.identity.account_key,
                        &core.thread_id,
                        counted,
                    )
                    .await;
                observer
                    .on_attempt_usage(agent_id, &live.attempt, sample)
                    .await;
            }
            if let Some(signal) = turn_signal(turn) {
                observer
                    .on_provider_error(agent_id, &live.attempt, signal)
                    .await;
            }
            observer
                .on_turn_settled(agent_id, &live.attempt, outcome)
                .await;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn decode(bytes: Vec<u8>) -> Vec<String> {
        let mut reader = BufReader::new(std::io::Cursor::new(bytes));
        let mut texts = Vec::new();
        while let Ok(message) = ws::read_message(&mut reader, MAX_FRAME_BYTES).await {
            match message {
                ws::Message::Text(text) => texts.push(text),
                ws::Message::Ping(payload) => texts.push(format!("ping:{}", payload.len())),
                ws::Message::Close => texts.push("close".into()),
            }
        }
        texts
    }

    #[tokio::test]
    async fn frames_round_trip_every_length_class_and_fragments() {
        let lengths = [0, 125, 126, 300, 0xFFFF, 70_000];
        let mut stream = Vec::new();
        for len in lengths {
            stream.extend(ws::client_frame(ws::OP_TEXT, "x".repeat(len).as_bytes()));
        }
        stream.extend(ws::client_frame(ws::OP_PING, b"hi"));
        let mut first = ws::client_frame(ws::OP_TEXT, b"frag");
        first[0] &= 0x7F;
        stream.extend(first);
        stream.extend(ws::client_frame(ws::OP_PONG, b""));
        stream.extend(ws::client_frame(ws::OP_CONTINUATION, b"mented"));
        stream.extend(ws::client_frame(ws::OP_CLOSE, b""));
        let mut expected: Vec<String> = lengths.iter().map(|len| "x".repeat(*len)).collect();
        expected.extend(["ping:2".into(), "fragmented".into(), "close".into()]);
        assert_eq!(decode(stream).await, expected);
    }

    struct FixedHost(Liveness);

    impl ProcessHost for FixedHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            self.0
        }
    }

    #[derive(Default)]
    struct Settles(Mutex<Vec<TurnOutcome>>, Mutex<Vec<String>>);

    impl TurnObserver for Settles {
        fn on_usage<'a>(&'a self, _: &'a str, _: UsageSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_file_edit<'a>(&'a self, _: &'a str, _: &'a str, _: u64) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_command<'a>(&'a self, _: &'a str, _: CommandSample) -> Io<'a, ()> {
            Box::pin(async {})
        }

        fn on_text<'a>(&'a self, _: &'a str, _: &'a TurnAttempt, delta: &'a str) -> Io<'a, ()> {
            Box::pin(async move { self.1.lock().push(delta.to_owned()) })
        }

        fn on_turn_settled<'a>(
            &'a self,
            _: &'a str,
            _: &'a TurnAttempt,
            outcome: TurnOutcome,
        ) -> Io<'a, ()> {
            Box::pin(async move { self.0.lock().push(outcome) })
        }
    }

    /// Runs a pump over one claimed turn and a closure, returning what it reported.
    async fn settles_after_close(liveness: Liveness, remote: bool) -> Vec<TurnOutcome> {
        let key = SessionKey {
            agent_id: "agent".into(),
            harness_key: "codex".into(),
            provider_key: "openai".into(),
            account_key: "acct".into(),
        };
        let core = Arc::new(Core {
            agent_id: key.agent_id.clone(),
            identity: key.sample_session(1),
            model: Mutex::new(String::new()),
            counted_total: Mutex::new(0),
            orphan_bytes_max: 1024,
            host: Some(HostProof {
                host: Arc::new(FixedHost(liveness)),
                pid: std::process::id(),
                start_identity: "test".into(),
                grace: Duration::from_millis(50),
            }),
            thread_id: "thread".into(),
            book: Mutex::new(Book::default()),
        });
        let inbox = Inbox::new(Arc::new(Notify::new()));
        let attempt = TurnAttempt {
            intent_key: "intent".into(),
            turn_id: "turn".into(),
            turn_generation: 1,
        };
        inbox.control(Inbound::Claim("t1".into(), attempt));
        inbox.control(Inbound::Closed {
            reason: "closed".into(),
            remote,
        });
        let settles = Arc::new(Settles::default());
        pump(core, inbox, Some(settles.clone())).await;
        settles.0.lock().clone()
    }

    #[tokio::test]
    async fn a_closed_stream_ends_turns_only_when_the_host_is_seen_gone() {
        assert_eq!(
            settles_after_close(Liveness::Exited, true).await,
            [TurnOutcome::Failed("closed".into())]
        );
        assert_eq!(
            settles_after_close(Liveness::Reused, true).await,
            [TurnOutcome::Failed("closed".into())]
        );
        for liveness in [Liveness::Alive, Liveness::Unknown] {
            assert!(
                settles_after_close(liveness, true).await.is_empty(),
                "{liveness:?}: a live or unproven host may still run the turn"
            );
        }
        assert!(
            settles_after_close(Liveness::Exited, false)
                .await
                .is_empty(),
            "a local unsubscribe never ends a turn"
        );
    }

    fn server_frame(payload: &str) -> Vec<u8> {
        let bytes = payload.as_bytes();
        let mut frame = vec![0x81];
        match bytes.len() {
            len @ 0..=125 => frame.push(len as u8),
            len @ 126..=0xFFFF => {
                frame.push(126);
                frame.extend_from_slice(&(len as u16).to_be_bytes());
            }
            len => {
                frame.push(127);
                frame.extend_from_slice(&(len as u64).to_be_bytes());
            }
        }
        frame.extend_from_slice(bytes);
        frame
    }

    /// Accepts one client, upgrades it and answers `initialize`; returns once `initialized` arrived.
    async fn accept_ws(
        listener: &tokio::net::UnixListener,
    ) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
        let (stream, _) = listener.accept().await.unwrap();
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
        }
        write
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
            .await
            .unwrap();
        let ws::Message::Text(init) = ws::read_message(&mut reader, MAX_FRAME_BYTES)
            .await
            .unwrap()
        else {
            panic!("initialize expected");
        };
        let id = serde_json::from_str::<Value>(&init).unwrap()["id"].clone();
        let answer = json!({ "id": id, "result": { "userAgent": "x/1.0.0" } });
        write
            .write_all(&server_frame(&answer.to_string()))
            .await
            .unwrap();
        ws::read_message(&mut reader, MAX_FRAME_BYTES)
            .await
            .unwrap();
        (reader, write)
    }

    fn scratch_socket(label: &str) -> PathBuf {
        PathBuf::from(format!(
            "/tmp/akx-{label}-{}.sock",
            &uuid::Uuid::now_v7().simple().to_string()[20..]
        ))
    }

    #[tokio::test]
    async fn a_halt_ends_a_write_blocked_on_a_peer_that_stopped_reading() {
        let path = scratch_socket("halt-write");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let (started, started_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let (mut reader, _write) = accept_ws(&listener).await;
            // The first byte of the big frame proves the client's write is under way; then the peer stops reading.
            reader.read_u8().await.unwrap();
            let _ = started.send(());
            let _ = release_rx.await;
            let mut sink = [0u8; 64 * 1024];
            loop {
                match reader.read(&mut sink).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        });
        let ingress = Ingress {
            soft: 8 * 1024,
            spill: 32 * 1024,
        };
        let conn = Conn::open(&path, Duration::from_secs(5), ingress)
            .await
            .unwrap();
        conn.send(&json!({ "blob": "x".repeat(16 * 1024 * 1024) }));
        started_rx.await.unwrap();

        conn.close("codex event ingress exceeded its bound");
        let writer = conn.tasks.lock().remove(0);
        tokio::time::timeout(Duration::from_secs(5), writer)
            .await
            .expect("the blocked write ended with the connection")
            .unwrap();
        let _ = release.send(());
        tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .expect("the peer saw the connection close")
            .unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn fragments_count_against_the_message_bound() {
        let fragments = |total_fin: bool| {
            let mut stream = Vec::new();
            let mut first = ws::client_frame(ws::OP_TEXT, &[b'a'; 10]);
            first[0] &= 0x7F;
            stream.extend(first);
            let mut middle = ws::client_frame(ws::OP_CONTINUATION, &[b'b'; 10]);
            middle[0] &= 0x7F;
            stream.extend(middle);
            let mut last = ws::client_frame(ws::OP_CONTINUATION, &[b'c'; 10]);
            if !total_fin {
                last[0] &= 0x7F;
            }
            stream.extend(last);
            stream
        };
        let read = |limit: u64| async move {
            let mut reader = BufReader::new(std::io::Cursor::new(fragments(true)));
            ws::read_message(&mut reader, limit).await
        };
        assert!(matches!(read(30).await, Ok(ws::Message::Text(text)) if text.len() == 30));
        assert!(
            read(29).await.is_err(),
            "30 reassembled bytes pass a 29 byte bound"
        );
    }

    #[tokio::test]
    async fn a_peer_sees_the_connection_end_once_the_spill_bound_is_passed() {
        let path = scratch_socket("spill");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let peer = tokio::spawn(async move {
            let (mut reader, mut write) = accept_ws(&listener).await;
            let delta = json!({ "method": "item/agentMessage/delta", "params": {
                "threadId": "t", "turnId": "t1", "delta": "x".repeat(4096) } });
            for _ in 0..256 {
                if write
                    .write_all(&server_frame(&delta.to_string()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let mut buf = [0u8; 256];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        });
        let ingress = Ingress {
            soft: 8 * 1024,
            spill: 32 * 1024,
        };
        let conn = Conn::open(&path, Duration::from_secs(5), ingress)
            .await
            .unwrap();
        let inbox = Inbox::new(conn.space.clone());
        assert!(conn.route("t", inbox));
        let pending = conn.request("noop", json!({})).await;
        assert!(matches!(pending, Err(RpcError::Lost(_))), "{pending:?}");
        assert!(!conn.is_open());
        tokio::time::timeout(Duration::from_secs(10), peer)
            .await
            .expect("the peer saw both socket halves close")
            .unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn unclaimed_turn_events_are_held_only_up_to_their_byte_bound() {
        let core = Arc::new(Core {
            agent_id: "agent".into(),
            identity: SessionKey {
                agent_id: "agent".into(),
                harness_key: "codex".into(),
                provider_key: "openai".into(),
                account_key: "acct".into(),
            }
            .sample_session(1),
            model: Mutex::new(String::new()),
            counted_total: Mutex::new(0),
            orphan_bytes_max: 1024,
            host: None,
            thread_id: "thread".into(),
            book: Mutex::new(Book::default()),
        });
        let inbox = Inbox::new(Arc::new(Notify::new()));
        let delta = |text: &str| {
            json!({ "method": "item/agentMessage/delta",
                "params": { "threadId": "t", "turnId": "t1", "delta": text } })
        };
        for index in 0..5 {
            inbox.control(Inbound::Event(delta(&index.to_string()), 500));
        }
        let attempt = TurnAttempt {
            intent_key: "intent".into(),
            turn_id: "turn".into(),
            turn_generation: 1,
        };
        inbox.control(Inbound::Claim("t1".into(), attempt));
        inbox.control(Inbound::Closed {
            reason: "done".into(),
            remote: false,
        });
        let seen = Arc::new(Settles::default());
        pump(core, inbox, Some(seen.clone())).await;
        assert_eq!(
            *seen.1.lock(),
            ["3", "4"],
            "only the newest 1024 bytes were kept"
        );
    }

    #[test]
    fn agent_versions_parse_from_the_user_agent() {
        assert_eq!(
            agent_version("codex_cli_rs/0.177.3 (Arch Linux; x86_64) tty"),
            Some((0, 177, 3))
        );
        assert_eq!(agent_version("mock-codex/0"), Some((0, 0, 0)));
        assert_eq!(agent_version("x/1.2.3-alpha.1"), Some((1, 2, 3)));
        assert_eq!(agent_version("Codex Desktop"), None);
        assert!((0, 177, 3) < (0, 178, 0) && (0, 177, 3) < (1, 0, 0));
    }

    #[test]
    fn retry_hints_read_the_wait_after_in() {
        let hour = 3_600_000;
        assert_eq!(
            retry_hint("Try again in 2 days 3 hours 5 minutes."),
            Some(48 * hour + 3 * hour + 5 * 60_000)
        );
        assert_eq!(retry_hint("Please try again in 20s."), Some(20_000));
        assert_eq!(retry_hint("try again in 1h 5m"), Some(hour + 300_000));
        assert_eq!(retry_hint("Try again at 5:00 PM."), None);
        assert_eq!(
            retry_hint("Try again in 99999999999999999999 days."),
            Some(crate::harness::UNUSABLE_RETRY_AFTER_MS),
            "an oversized wait is unusable, never absent"
        );
        assert_eq!(retry_hint("You've hit your usage limit."), None);
    }

    #[test]
    fn provider_errors_classify_through_the_shared_classifier() {
        use akort_proto::v1::ErrorClass;
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let signal = |info: Value, message: &str| {
            provider_signal(&json!({ "message": message, "codexErrorInfo": info }), now)
        };
        let classed = |signal: Option<ProviderSignal>| signal.map(|s| crate::harness::classify(&s));

        let weekly = signal(
            json!("usageLimitExceeded"),
            "You've hit your usage limit. Try again in 2 days 3 hours.",
        )
        .unwrap();
        assert_eq!(weekly.retry_after_ms, Some(51 * 3_600_000));
        assert_eq!(weekly.resets_at, Some(now + chrono::Duration::hours(51)));
        assert_eq!(
            crate::harness::classify(&weekly),
            ErrorClass::MacroQuotaExhausted
        );
        let rate = signal(json!("rateLimitExceeded"), "Retry in 20s").unwrap();
        assert_eq!(rate.retry_after_ms, Some(20_000));
        assert_eq!(crate::harness::classify(&rate), ErrorClass::MicroRateLimit);
        assert_eq!(
            classed(signal(json!("unauthorized"), "bad key")),
            Some(ErrorClass::FatalConfig)
        );
        assert_eq!(
            classed(signal(json!("serverOverloaded"), "busy")),
            Some(ErrorClass::ProviderOutage)
        );
        assert_eq!(
            classed(signal(
                json!({ "httpConnectionFailed": { "httpStatusCode": null } }),
                "no route"
            )),
            Some(ErrorClass::TransientNetwork)
        );
        assert_eq!(
            classed(signal(
                json!({ "responseStreamDisconnected": { "httpStatusCode": 503 } }),
                "stream cut"
            )),
            Some(ErrorClass::ProviderOutage)
        );
        for not_the_provider in [
            "badRequest",
            "contextWindowExceeded",
            "sandboxError",
            "other",
        ] {
            assert_eq!(signal(json!(not_the_provider), "x"), None);
        }
        let completed = json!({ "status": "completed" });
        assert_eq!(turn_signal(&completed), None);
    }

    #[test]
    fn uris_and_record_names_stay_in_their_directory() {
        assert_eq!(
            socket_path("unix:///run/akort/codex/i/app.sock"),
            Some(PathBuf::from("/run/akort/codex/i/app.sock"))
        );
        assert_eq!(socket_path("unix://relative.sock"), None);
        assert_eq!(socket_path("ws://127.0.0.1:1"), None);
        assert_eq!(binding_file("bind:../x/y"), "bind____x_y.json");
        assert_eq!(
            changed_lines("--- a\n+++ b\n@@\n-old\n+new\n+more\n ctx\n"),
            3
        );
    }
}
