use super::*;

#[cfg(unix)]
pub(super) type Reader = tokio::net::unix::OwnedReadHalf;
#[cfg(unix)]
pub(super) type Writer = tokio::net::unix::OwnedWriteHalf;

#[cfg(unix)]
pub(super) async fn connect(socket: &Path) -> std::io::Result<(Reader, Writer)> {
    Ok(tokio::net::UnixStream::connect(socket).await?.into_split())
}

#[cfg(unix)]
pub(super) fn supported() -> Result<(), PoolError> {
    Ok(())
}

#[cfg(not(unix))]
pub(super) type Reader = tokio::io::Empty;
#[cfg(not(unix))]
pub(super) type Writer = tokio::io::Sink;

#[cfg(not(unix))]
pub(super) async fn connect(_socket: &Path) -> std::io::Result<(Reader, Writer)> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "codex: app-server control socket requires a unix host",
    ))
}

#[cfg(not(unix))]
pub(super) fn supported() -> Result<(), PoolError> {
    Err(PoolError::Unsupported(
        "codex: app-server control socket needs a unix host",
    ))
}

/// Minimal RFC 6455 client framing: the codex control socket upgrades to WebSocket before JSON-RPC.
pub(super) mod ws {
    use super::*;

    pub(crate) const OP_CONTINUATION: u8 = 0x0;
    pub(crate) const OP_TEXT: u8 = 0x1;
    pub(crate) const OP_BINARY: u8 = 0x2;
    pub(crate) const OP_CLOSE: u8 = 0x8;
    pub(crate) const OP_PING: u8 = 0x9;
    pub(crate) const OP_PONG: u8 = 0xA;

    pub(crate) enum Message {
        Text(String),
        Ping(Vec<u8>),
        Close,
    }

    fn invalid(detail: impl Into<String>) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidData, detail.into())
    }

    /// Upgrades the connection; returns the buffered read half positioned at the first frame.
    pub(crate) async fn handshake(
        read: super::Reader,
        mut write: super::Writer,
    ) -> std::io::Result<(BufReader<super::Reader>, super::Writer)> {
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
    pub(crate) fn client_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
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
    pub(crate) async fn read_message<R: AsyncBufRead + Unpin>(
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
pub(super) enum RpcError {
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
    pub(super) fn into_pool(self, method: &str) -> PoolError {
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
/// How this daemon came to own a claimed turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClaimOrigin {
    Delivered,
    /// Adopted after a daemon restart: the old process may have reported some of its tool calls.
    Resumed,
}

pub(super) enum Inbound {
    /// A notification and the bytes it occupied on the wire.
    Event(Value, usize),
    /// The daemon accepted `turn_id` for `attempt`; its earlier events were held until now.
    Claim(String, TurnAttempt, ClaimOrigin),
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
pub(super) struct Inbox {
    state: Mutex<InboxState>,
    ready: Notify,
    /// Wakes the socket reader when room frees up.
    space: Arc<Notify>,
}

impl Inbox {
    pub(super) fn new(space: Arc<Notify>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(InboxState::default()),
            ready: Notify::new(),
            space,
        })
    }

    /// Queues a control message; `false` once closed.
    pub(super) fn control(&self, message: Inbound) -> bool {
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

    pub(super) fn try_recv(&self) -> Option<Inbound> {
        let mut state = self.state.lock();
        let (message, size) = state.queue.pop_front()?;
        state.bytes -= size;
        drop(state);
        if size > 0 {
            self.space.notify_waiters();
        }
        Some(message)
    }

    pub(super) async fn recv(&self) -> Option<Inbound> {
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

    pub(super) fn close(&self) {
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
pub(super) struct Ingress {
    pub(super) soft: usize,
    pub(super) spill: usize,
}

/// One initialized JSON-RPC connection to a host; requests multiplex by id, notifications route by `threadId`.
pub(super) struct Conn {
    outbound: mpsc::UnboundedSender<Vec<u8>>,
    state: Mutex<ConnState>,
    next_id: AtomicU64,
    timeout: Duration,
    pub(super) tasks: Mutex<Vec<JoinHandle<()>>>,
    version: Mutex<Option<Version>>,
    /// Turns that codex started by itself since this connection began, in all its conversations.
    pub(super) own_turns: Arc<AtomicU32>,
    ingress: Ingress,
    /// Set once the connection is closed: both socket halves stop and are dropped, so the host sees the end.
    halt: tokio::sync::watch::Sender<bool>,
    /// Signalled when queued events drain or a request starts waiting, so a blocked reader re-evaluates.
    pub(super) space: Arc<Notify>,
}

impl Conn {
    pub(super) async fn open(
        socket: &Path,
        timeout: Duration,
        ingress: Ingress,
    ) -> Result<Arc<Self>, String> {
        let (read, write) = connect(socket)
            .await
            .map_err(|error| format!("connect {}: {error}", socket.display()))?;
        let (reader, writer) = tokio::time::timeout(timeout, ws::handshake(read, write))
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
            own_turns: Arc::default(),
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

    pub(super) fn version(&self) -> Option<Version> {
        *self.version.lock()
    }

    pub(super) fn is_open(&self) -> bool {
        self.state.lock().closed.is_none()
    }

    pub(super) fn send(&self, message: &Value) -> bool {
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

    pub(super) async fn request(&self, method: &str, params: Value) -> Result<Value, RpcError> {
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
    pub(super) fn route(&self, thread_id: &str, route: Arc<Inbox>) -> bool {
        let mut state = self.state.lock();
        if state.closed.is_some() {
            return false;
        }
        state.routes.insert(thread_id.to_owned(), route);
        true
    }

    pub(super) fn unroute(&self, thread_id: &str) -> Option<Arc<Inbox>> {
        self.state.lock().routes.remove(thread_id)
    }

    async fn dispatch(&self, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            tracing::debug!(bytes = text.len(), "unparsed codex message");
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
    pub(super) fn close(&self, reason: &str) {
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
    mut writer: Writer,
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
    mut reader: BufReader<Reader>,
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
