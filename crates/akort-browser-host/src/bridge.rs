//! The Native Messaging session: reads extension frames, forwards them to the daemon, writes replies.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_client::v1;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinHandle, JoinSet};

use crate::protocol::{
    Approval, Binding, ErrorCode, EventName, FrameError, Message, PROTOCOL_VERSION, Reply, ReplyId,
    encode_message, error_frame, hello_reply, parse_frame, parse_message, read_frame,
};

/// Upper bound for best-effort revocations and reverse-channel flushes still running at disconnect.
const REVOCATION_DRAIN: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonError {
    pub code: ErrorCode,
    pub message: String,
}

impl DaemonError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub call_id: String,
    pub tool: v1::BrowserTool,
    pub binding: Binding,
    pub arguments_json: String,
}

/// What the daemon's reverse-invoke channel delivers; `Reset` means the connection dropped with its calls.
#[derive(Debug, Clone, PartialEq)]
pub enum ReverseEvent {
    Frame(Value),
    Reset,
}

/// The daemon → extension `invoke`/`stop` channel and the path for the extension's `result`/`error` replies.
pub struct ReverseChannel {
    pub incoming: mpsc::Receiver<ReverseEvent>,
    pub outgoing: mpsc::UnboundedSender<Value>,
    /// The transport task; awaited (bounded) at shutdown so queued replies reach the daemon.
    pub pump: Option<JoinHandle<()>>,
}

/// The daemon side of the bridge; [`crate::ipc::IpcBrowserClient`] in production, an in-memory fake in tests.
pub trait BrowserDaemonClient: Send + Sync + 'static {
    fn check_connected(&self) -> impl Future<Output = bool> + Send;
    fn bind_tab(
        &self,
        binding: Binding,
    ) -> impl Future<Output = Result<v1::Receipt, DaemonError>> + Send;
    fn unbind_tab(
        &self,
        binding_id: String,
    ) -> impl Future<Output = Result<v1::Receipt, DaemonError>> + Send;
    fn invoke_browser_tool(
        &self,
        call: ToolCall,
    ) -> impl Future<Output = Result<v1::BrowserToolResponse, DaemonError>> + Send;
    /// Opens the reverse-invoke channel once per session; the implementation owns reconnects.
    fn open_reverse_channel(&self) -> Option<ReverseChannel>;
}

enum Out {
    Frame(Vec<u8>),
    Close,
}

struct InFlight {
    id: String,
    binding: Binding,
    abort: Option<AbortHandle>,
}

type InFlightTable = Arc<Mutex<HashMap<u64, InFlight>>>;
type ActiveBindings = Arc<Mutex<HashSet<String>>>;

/// A daemon-originated `invoke` waiting on the extension, keyed by `(id, binding_id)`.
struct ReverseCall {
    call_id: String,
    binding: Binding,
}

#[derive(Clone)]
struct Sender(mpsc::UnboundedSender<Out>);

impl Sender {
    /// Queues `message`; one that cannot fit a frame is answered `frame_too_large` and closes the session.
    fn send(&self, message: &Value) {
        match encode_message(message) {
            Ok(frame) => self.send_frame(frame),
            Err(oversized) => {
                log("outgoing frame exceeds the frame cap; closing the session");
                self.send_frame(oversized.error_frame);
                self.close();
            }
        }
    }

    fn send_frame(&self, frame: Vec<u8>) {
        let _ = self.0.send(Out::Frame(frame));
    }

    fn close(&self) {
        let _ = self.0.send(Out::Close);
    }
}

pub(crate) fn log(message: impl std::fmt::Display) {
    eprintln!("akort-browser-host: {message}");
}

async fn write_loop<W: AsyncWrite + Unpin>(mut writer: W, mut rx: mpsc::UnboundedReceiver<Out>) {
    while let Some(out) = rx.recv().await {
        let Out::Frame(frame) = out else { break };
        if let Err(error) = async {
            writer.write_all(&frame).await?;
            writer.flush().await
        }
        .await
        {
            log(format_args!("stdout write failed: {error}"));
            return;
        }
    }
    let _ = writer.flush().await;
    let _ = writer.shutdown().await;
}

/// Reads stdin on its own task so the session can also wait on the daemon without cancelling a half-read frame.
async fn read_loop<R: AsyncRead + Unpin>(
    mut reader: R,
    frames: mpsc::Sender<Result<Vec<u8>, FrameError>>,
) {
    loop {
        let (item, last) = match read_frame(&mut reader).await {
            Ok(None) => return,
            Ok(Some(payload)) => (Ok(payload), false),
            Err(FrameError::Empty) => (Err(FrameError::Empty), false),
            Err(error) => (Err(error), true),
        };
        if frames.send(item).await.is_err() || last {
            return;
        }
    }
}

async fn next_reverse(incoming: &mut Option<mpsc::Receiver<ReverseEvent>>) -> Option<ReverseEvent> {
    match incoming {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Runs one browser session until the extension disconnects or a fatal protocol error closes it.
pub async fn run_session<C, R, W>(client: Arc<C>, reader: R, writer: W)
where
    C: BrowserDaemonClient,
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::unbounded_channel();
    let writer_task = tokio::spawn(write_loop(writer, rx));
    let (frames_tx, mut frames) = mpsc::channel(1);
    let reader_task = tokio::spawn(read_loop(reader, frames_tx));
    let mut session = Session {
        client,
        out: Sender(tx),
        hello: false,
        tasks: JoinSet::new(),
        binds: JoinSet::new(),
        revocations: JoinSet::new(),
        in_flight: Arc::default(),
        next_call: 0,
        active_bindings: Arc::default(),
        reverse_opened: false,
        reverse_in: None,
        reverse_out: None,
        reverse_pump: None,
        reverse_calls: HashMap::new(),
    };
    loop {
        tokio::select! {
            () = session.out.0.closed() => break,
            frame = frames.recv() => match frame {
                None => break,
                Some(Ok(payload)) => {
                    if !session.handle(&payload).await {
                        break;
                    }
                }
                Some(Err(error)) => match error.to_protocol() {
                    Some(failure) => {
                        session.out.send(&error_frame(
                            &ReplyId::Absent,
                            failure.code,
                            &failure.message,
                            None,
                        ));
                        if failure.code.is_fatal() {
                            break;
                        }
                    }
                    None => {
                        log(format_args!("stdin read failed: {error:?}"));
                        break;
                    }
                },
            },
            event = next_reverse(&mut session.reverse_in) => match event {
                Some(event) => session.reverse_event(event),
                None => session.reverse_in = None,
            },
        }
        while session.tasks.try_join_next().is_some() {}
        while session.binds.try_join_next().is_some() {}
        while session.revocations.try_join_next().is_some() {}
    }
    reader_task.abort();
    session.tasks.abort_all();
    session.shutdown().await;
    session.out.close();
    drop(session);
    let _ = writer_task.await;
}

struct Session<C> {
    client: Arc<C>,
    out: Sender,
    hello: bool,
    tasks: JoinSet<()>,
    binds: JoinSet<()>,
    revocations: JoinSet<()>,
    in_flight: InFlightTable,
    next_call: u64,
    active_bindings: ActiveBindings,
    reverse_opened: bool,
    reverse_in: Option<mpsc::Receiver<ReverseEvent>>,
    reverse_out: Option<mpsc::UnboundedSender<Value>>,
    reverse_pump: Option<JoinHandle<()>>,
    reverse_calls: HashMap<(String, String), ReverseCall>,
}

impl<C: BrowserDaemonClient> Session<C> {
    /// Handles one frame; `false` closes the session.
    async fn handle(&mut self, payload: &[u8]) -> bool {
        let message = match parse_frame(payload) {
            Ok(message) => message,
            Err(rejection) => {
                self.out.send(&error_frame(
                    &rejection.id,
                    rejection.error.code,
                    &rejection.error.message,
                    rejection.binding.as_deref(),
                ));
                return !rejection.error.code.is_fatal();
            }
        };
        match message {
            Message::Reply(reply) => self.reply(reply),
            Message::Hello { id, .. } => {
                let connected = self.client.check_connected().await;
                self.hello = true;
                self.out.send(&hello_reply(&id, connected));
                self.open_reverse();
            }
            message if !self.hello => {
                let (id, binding) = reply_target(&message);
                self.out.send(&error_frame(
                    &id,
                    ErrorCode::NotBound,
                    "hello handshake is required before calls",
                    binding,
                ));
            }
            Message::Bind { id, binding } => self.bind(id, binding),
            Message::Unbind { id, binding_id } => self.unbind(id, binding_id),
            Message::Invoke {
                id,
                call_id,
                tool,
                arguments,
                binding,
            } => self.invoke(
                id,
                ToolCall {
                    call_id,
                    tool,
                    arguments_json: Value::Object(arguments).to_string(),
                    binding,
                },
            ),
            Message::Event { event, binding, .. } => self.event(event, binding),
            Message::Stop { id, binding } => self.stop(id, binding),
        }
        true
    }

    fn open_reverse(&mut self) {
        if std::mem::replace(&mut self.reverse_opened, true) {
            return;
        }
        if let Some(channel) = self.client.open_reverse_channel() {
            self.reverse_in = Some(channel.incoming);
            self.reverse_out = Some(channel.outgoing);
            self.reverse_pump = channel.pump;
        }
    }

    fn to_daemon(&self, frame: Value) {
        if let Some(out) = &self.reverse_out {
            let _ = out.send(frame);
        }
    }

    fn reject_to_daemon(
        &self,
        id: &ReplyId,
        code: ErrorCode,
        message: &str,
        binding: Option<&Binding>,
    ) {
        self.to_daemon(error_frame(id, code, message, binding));
    }

    fn reverse_event(&mut self, event: ReverseEvent) {
        let frame = match event {
            ReverseEvent::Frame(frame) => frame,
            ReverseEvent::Reset => {
                // The daemon already failed these calls; ask the page side to unwind them.
                let mut stopped = HashSet::new();
                for (_, call) in self.reverse_calls.drain() {
                    if stopped.insert(call.binding.id().to_owned()) {
                        self.out.send(&serde_json::json!({
                            "v": PROTOCOL_VERSION,
                            "type": "stop",
                            "binding": call.binding.to_json(),
                        }));
                    }
                }
                return;
            }
        };
        match parse_message(&frame) {
            Ok(Message::Invoke {
                id,
                call_id,
                binding,
                ..
            }) => {
                let key = (id.clone(), binding.id().to_owned());
                if self.reverse_calls.contains_key(&key) {
                    self.reject_to_daemon(
                        &id.as_str().into(),
                        ErrorCode::Internal,
                        "an invoke with this id is already in flight for the binding",
                        Some(&binding),
                    );
                    return;
                }
                match encode_message(&frame) {
                    Ok(bytes) => {
                        self.reverse_calls
                            .insert(key, ReverseCall { call_id, binding });
                        self.out.send_frame(bytes);
                    }
                    Err(_) => self.reject_to_daemon(
                        &id.as_str().into(),
                        ErrorCode::FrameTooLarge,
                        "invoke exceeds the native messaging frame cap",
                        Some(&binding),
                    ),
                }
            }
            Ok(Message::Stop { .. }) => self.out.send(&frame),
            Ok(other) => {
                let (id, binding) = reply_target(&other);
                self.reject_to_daemon(
                    &id,
                    ErrorCode::UnknownType,
                    "the daemon may only send invoke or stop",
                    binding,
                );
            }
            Err(rejection) => self.reject_to_daemon(
                &rejection.id,
                rejection.error.code,
                &rejection.error.message,
                rejection.binding.as_deref(),
            ),
        }
    }

    /// Routes an extension `result`/`error` to the daemon-originated invoke it answers.
    fn reply(&mut self, reply: Reply) {
        let ReplyId::Id(id) = &reply.id else {
            log(format_args!(
                "ignoring {} frame without an id",
                reply.kind.as_str()
            ));
            return;
        };
        let wanted = reply.binding.as_ref().and_then(|b| b.binding_id.as_deref());
        let mut matches = self.reverse_calls.keys().filter(|(call_id, binding_id)| {
            call_id == id && wanted.is_none_or(|w| w == binding_id)
        });
        let (Some(key), None) = (matches.next().cloned(), matches.next()) else {
            log(format_args!(
                "ignoring {} frame {id} that answers no pending daemon invoke",
                reply.kind.as_str()
            ));
            return;
        };
        if let Some(call_id) = &reply.call_id
            && *call_id != self.reverse_calls[&key].call_id
        {
            log(format_args!("ignoring result {id} for a different call_id"));
            return;
        }
        self.reverse_calls.remove(&key);
        self.to_daemon(Value::Object(reply.frame));
    }

    fn bind(&mut self, id: String, binding: Binding) {
        let client = Arc::clone(&self.client);
        let out = self.out.clone();
        let active = Arc::clone(&self.active_bindings);
        self.binds.spawn(async move {
            let reply = match client.bind_tab(binding.clone()).await {
                Ok(receipt) => {
                    if let Some(bound) = assigned_binding_id(&receipt) {
                        active
                            .lock()
                            .expect("active bindings")
                            .insert(bound.to_owned());
                    }
                    bind_reply(&id, binding, &receipt)
                }
                Err(error) => error_frame(
                    &id.as_str().into(),
                    error.code,
                    &error.message,
                    Some(&binding),
                ),
            };
            out.send(&reply);
        });
    }

    fn unbind(&mut self, id: String, binding_id: String) {
        let client = Arc::clone(&self.client);
        let out = self.out.clone();
        let active = Arc::clone(&self.active_bindings);
        self.tasks.spawn(async move {
            let reply = match client.unbind_tab(binding_id.clone()).await {
                Ok(receipt) => {
                    if receipt_rejection(&receipt).is_none() {
                        active.lock().expect("active bindings").remove(&binding_id);
                    }
                    unbind_reply(&id, &binding_id, &receipt)
                }
                Err(error) => error_frame(&id.as_str().into(), error.code, &error.message, None),
            };
            out.send(&reply);
        });
    }

    fn invoke(&mut self, id: String, call: ToolCall) {
        let key = self.next_call;
        self.next_call += 1;
        self.in_flight.lock().expect("in-flight table").insert(
            key,
            InFlight {
                id: id.clone(),
                binding: call.binding.clone(),
                abort: None,
            },
        );
        let client = Arc::clone(&self.client);
        let out = self.out.clone();
        let in_flight = Arc::clone(&self.in_flight);
        let abort = self.tasks.spawn(async move {
            let call_id = call.call_id.clone();
            let binding = call.binding.clone();
            let outcome = client.invoke_browser_tool(call).await;
            // A `stop` that already claimed this call answered it with `stopped`.
            if in_flight
                .lock()
                .expect("in-flight table")
                .remove(&key)
                .is_none()
            {
                return;
            }
            let reply = match outcome {
                Ok(response) => invoke_reply(&id, &call_id, &binding, response),
                Err(error) => error_frame(
                    &id.as_str().into(),
                    error.code,
                    &error.message,
                    Some(&binding),
                ),
            };
            out.send(&reply);
        });
        if let Some(entry) = self
            .in_flight
            .lock()
            .expect("in-flight table")
            .get_mut(&key)
        {
            entry.abort = Some(abort);
        }
    }

    fn event(&mut self, event: EventName, binding: Binding) {
        if event.revokes_binding() {
            self.revoke_binding(binding.id().to_owned(), event.as_str());
        }
    }

    /// Best-effort `UnbindTab` for a binding the browser can no longer use.
    fn revoke_binding(&mut self, binding_id: String, reason: &'static str) {
        self.active_bindings
            .lock()
            .expect("active bindings")
            .remove(&binding_id);
        self.revocations
            .spawn(revoke(Arc::clone(&self.client), binding_id, reason));
    }

    fn stop(&mut self, id: ReplyId, binding: Binding) {
        let stopped: Vec<InFlight> = {
            let mut table = self.in_flight.lock().expect("in-flight table");
            let keys: Vec<u64> = table
                .iter()
                .filter(|(_, entry)| entry.binding.id() == binding.id())
                .map(|(key, _)| *key)
                .collect();
            keys.iter().filter_map(|key| table.remove(key)).collect()
        };
        for call in stopped {
            if let Some(abort) = &call.abort {
                abort.abort();
            }
            self.out.send(&error_frame(
                &call.id.as_str().into(),
                ErrorCode::Stopped,
                "invocation stopped by the user",
                Some(&call.binding),
            ));
        }
        let reverse: Vec<(String, String)> = self
            .reverse_calls
            .keys()
            .filter(|(_, binding_id)| binding_id == binding.id())
            .cloned()
            .collect();
        for key in reverse {
            let call = self.reverse_calls.remove(&key).expect("listed key");
            self.to_daemon(error_frame(
                &key.0.as_str().into(),
                ErrorCode::Stopped,
                "invocation stopped by the user",
                Some(&call.binding),
            ));
        }
        let mut reply = result_base(&id.or_null());
        reply.insert("outcome".into(), "ok".into());
        reply.insert("stopped".into(), true.into());
        reply.insert("binding".into(), binding.to_json());
        self.out.send(&Value::Object(reply));
    }

    /// Fails pending daemon invokes, then (bounded) settles binds and revokes every binding still held.
    async fn shutdown(&mut self) {
        for ((id, _), call) in std::mem::take(&mut self.reverse_calls) {
            self.to_daemon(error_frame(
                &id.as_str().into(),
                ErrorCode::Stopped,
                "the browser extension disconnected",
                Some(&call.binding),
            ));
        }
        self.reverse_out = None;
        self.reverse_in = None;
        let pump = self.reverse_pump.take();
        let pump_abort = pump.as_ref().map(JoinHandle::abort_handle);
        let mut binds = std::mem::take(&mut self.binds);
        let mut revocations = std::mem::take(&mut self.revocations);
        let active = Arc::clone(&self.active_bindings);
        let client = Arc::clone(&self.client);
        let drain = async move {
            while binds.join_next().await.is_some() {}
            let held: Vec<String> = active.lock().expect("active bindings").drain().collect();
            for binding_id in held {
                revocations.spawn(revoke(Arc::clone(&client), binding_id, "disconnect"));
            }
            while revocations.join_next().await.is_some() {}
            if let Some(pump) = pump {
                let _ = pump.await;
            }
        };
        if tokio::time::timeout(REVOCATION_DRAIN, drain).await.is_err() {
            log("gave up waiting for binding revocations at shutdown");
            if let Some(abort) = pump_abort {
                abort.abort();
            }
        }
    }
}

async fn revoke<C: BrowserDaemonClient>(client: Arc<C>, binding_id: String, reason: &'static str) {
    match client.unbind_tab(binding_id.clone()).await {
        Ok(receipt) => {
            if let Some(error) = receipt_rejection(&receipt) {
                log(format_args!(
                    "revoking binding {binding_id} after {reason}: {}",
                    error.message
                ));
            }
        }
        Err(error) => log(format_args!(
            "revoking binding {binding_id} after {reason} failed: {} {}",
            error.code, error.message
        )),
    }
}

/// The daemon-assigned binding id of an accepted bind receipt.
fn assigned_binding_id(receipt: &v1::Receipt) -> Option<&str> {
    if receipt_rejection(receipt).is_some() {
        return None;
    }
    receipt
        .result
        .as_ref()
        .map(|reference| reference.id.as_str())
        .filter(|id| !id.is_empty())
}

/// The id and assigned binding an error reply to `message` echoes.
fn reply_target(message: &Message) -> (ReplyId, Option<&Binding>) {
    match message {
        Message::Hello { id, .. } | Message::Bind { id, .. } | Message::Unbind { id, .. } => {
            (id.as_str().into(), None)
        }
        Message::Invoke { id, binding, .. } => (id.as_str().into(), Some(binding)),
        Message::Event { id, binding, .. } | Message::Stop { id, binding } => {
            (id.clone(), Some(binding))
        }
        Message::Reply { .. } => (ReplyId::Absent, None),
    }
}

fn result_base(id: &ReplyId) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("v".into(), PROTOCOL_VERSION.into());
    id.insert_into(&mut out);
    out.insert("type".into(), "result".into());
    out
}

pub fn ref_json(reference: &v1::Ref) -> Value {
    serde_json::json!({
        "kind": reference.kind,
        "id": reference.id,
        "revision": reference.revision,
        "environment_id": reference.environment_id,
    })
}

fn receipt_json(receipt: &v1::Receipt, binding_id: &str) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("binding_id".into(), binding_id.into());
    out.insert(
        "client_request_id".into(),
        receipt.client_request_id.clone().into(),
    );
    if let Some(phase) = receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok())
    {
        let name = phase.as_str_name();
        let short = name.strip_prefix("RECEIPT_PHASE_").unwrap_or(name);
        out.insert("phase".into(), short.to_ascii_lowercase().into());
    }
    out.insert("revision".into(), receipt.revision.into());
    if let Some(result) = &receipt.result {
        out.insert("result".into(), ref_json(result));
    }
    out
}

/// A rejected or failed receipt as the protocol error it stands for; `None` for an accepted one.
pub fn receipt_rejection(receipt: &v1::Receipt) -> Option<DaemonError> {
    let phase = receipt
        .phase
        .and_then(|raw| v1::ReceiptPhase::try_from(raw).ok())?;
    if !matches!(phase, v1::ReceiptPhase::Rejected | v1::ReceiptPhase::Failed) {
        return None;
    }
    let issue = receipt
        .issue
        .as_ref()
        .and_then(|issue| issue.code)
        .and_then(|raw| v1::IssueCode::try_from(raw).ok());
    let code = match issue {
        Some(v1::IssueCode::InvalidArgument) => ErrorCode::InvalidBinding,
        Some(v1::IssueCode::PermissionDenied | v1::IssueCode::GateBlocked) => {
            ErrorCode::ApprovalDenied
        }
        Some(v1::IssueCode::NotFound) => ErrorCode::NotBound,
        Some(
            v1::IssueCode::RevisionConflict
            | v1::IssueCode::IdempotencyConflict
            | v1::IssueCode::StaleTurn
            | v1::IssueCode::OwnershipUncertain,
        ) => ErrorCode::IdentityMismatch,
        Some(v1::IssueCode::Unsupported) => ErrorCode::DaemonUnavailable,
        _ => ErrorCode::Internal,
    };
    let issue_name = issue.map_or("no issue", |issue| issue.as_str_name());
    Some(DaemonError::new(
        code,
        format!("daemon {} the request: {issue_name}", phase.as_str_name()),
    ))
}

pub fn bind_reply(id: &str, requested: Binding, receipt: &v1::Receipt) -> Value {
    let reply_id = ReplyId::from(id);
    if let Some(error) = receipt_rejection(receipt) {
        return error_frame(&reply_id, error.code, &error.message, Some(&requested));
    }
    let Some(assigned_id) = assigned_binding_id(receipt) else {
        return error_frame(
            &reply_id,
            ErrorCode::Internal,
            "daemon receipt carried no binding id",
            Some(&requested),
        );
    };
    let assigned = Binding {
        binding_id: Some(assigned_id.to_owned()),
        external_origin_approval: Some(
            requested
                .external_origin_approval
                .unwrap_or(Approval::NotRequired),
        ),
        ..requested
    };
    let mut reply = result_base(&reply_id);
    reply.insert("outcome".into(), "ok".into());
    reply.insert(
        "receipt".into(),
        Value::Object(receipt_json(receipt, assigned_id)),
    );
    reply.insert("binding".into(), assigned.to_json());
    Value::Object(reply)
}

pub fn unbind_reply(id: &str, binding_id: &str, receipt: &v1::Receipt) -> Value {
    let reply_id = ReplyId::from(id);
    if let Some(error) = receipt_rejection(receipt) {
        return error_frame(&reply_id, error.code, &error.message, None);
    }
    let mut reply = result_base(&reply_id);
    reply.insert("outcome".into(), "ok".into());
    reply.insert(
        "receipt".into(),
        Value::Object(receipt_json(receipt, binding_id)),
    );
    Value::Object(reply)
}

fn attachment_json(attachment: &v1::Attachment) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), attachment.id.clone().into());
    out.insert("media_type".into(), attachment.media_type.clone().into());
    out.insert("byte_size".into(), attachment.byte_size.into());
    out.insert("sha256".into(), attachment.sha256.clone().into());
    out.insert("name".into(), attachment.name.clone().into());
    if let Some(width) = attachment.width {
        out.insert("width".into(), width.into());
    }
    if let Some(height) = attachment.height {
        out.insert("height".into(), height.into());
    }
    if let Some(artifact) = &attachment.artifact {
        out.insert("artifact".into(), ref_json(artifact));
    }
    Value::Object(out)
}

pub fn invoke_reply(
    id: &str,
    call_id: &str,
    binding: &Binding,
    response: v1::BrowserToolResponse,
) -> Value {
    use v1::browser_tool_response::Outcome;
    let reply_id = ReplyId::from(id);
    let fail = |code, message: &str| error_frame(&reply_id, code, message, Some(binding));
    if !response.call_id.is_empty() && response.call_id != call_id {
        return fail(ErrorCode::Internal, "daemon answered a different call_id");
    }
    let mut reply = result_base(&reply_id);
    reply.insert("call_id".into(), call_id.into());
    match response.outcome {
        Some(Outcome::ResultJson(json)) => {
            let Ok(result) = serde_json::from_str::<Value>(&json) else {
                return fail(
                    ErrorCode::Internal,
                    "daemon returned a non-JSON tool result",
                );
            };
            reply.insert("outcome".into(), "ok".into());
            reply.insert("result".into(), result);
        }
        Some(Outcome::ApprovalRequest(reference)) => {
            reply.insert("outcome".into(), "approval_request".into());
            reply.insert("approval_request".into(), ref_json(&reference));
        }
        Some(Outcome::Error(error)) => {
            let code = if error.code.is_empty() {
                ErrorCode::Internal.as_str().to_owned()
            } else {
                error.code
            };
            reply.insert("outcome".into(), "error".into());
            reply.insert(
                "error".into(),
                serde_json::json!({ "code": code, "message": error.message }),
            );
        }
        None => return fail(ErrorCode::Internal, "daemon returned no tool outcome"),
    }
    if !response.attachments.is_empty() {
        reply.insert(
            "attachments".into(),
            response.attachments.iter().map(attachment_json).collect(),
        );
    }
    reply.insert("binding".into(), binding.to_json());
    Value::Object(reply)
}

#[cfg(test)]
mod tests;
