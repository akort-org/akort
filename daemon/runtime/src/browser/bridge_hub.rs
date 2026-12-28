//! Local-IPC reverse-invoke hub: `akort-browser-host` dials in with its bridge token and the daemon
//! pushes `PROTOCOL.md` v1 `invoke` / `stop` frames to the extension through it. No TCP port is opened.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use akort_proto::v1;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tonic::Status;

use crate::clock::{Clock, SystemClock};
use crate::daemon::AkortDaemon;
use crate::ipc::BridgeTokenRecord;

pub const BRIDGE_SOCKET_FILE: &str = "browser-bridge.sock";
pub const MAX_FRAME_BYTES: usize = 1_048_576;
const INVOKE_TIMEOUT: Duration = Duration::from_secs(45);
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const OUTBOUND_QUEUE: usize = 64;

/// A connected, authenticated `akort-browser-host` for one browser profile.
struct Session {
    token_id: String,
    generation: u64,
    outbound: mpsc::Sender<Value>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
}

struct Listener {
    task: JoinHandle<()>,
    ready: watch::Receiver<Option<bool>>,
}

struct Hub {
    db_path: PathBuf,
    clock: Mutex<Arc<dyn Clock>>,
    listener: Mutex<Option<Listener>>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    changed: watch::Sender<u64>,
}

static HUBS: LazyLock<Mutex<HashMap<PathBuf, Arc<Hub>>>> = LazyLock::new(Default::default);
static GENERATION: AtomicU64 = AtomicU64::new(1);

/// Hubs are keyed by the canonical state directory, the parent of the ledger.
fn state_key(db_path: &Path) -> PathBuf {
    let dir = db_path.parent().unwrap_or(db_path);
    std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf())
}

fn hub_for(db_path: &Path) -> Arc<Hub> {
    HUBS.lock()
        .entry(state_key(db_path))
        .or_insert_with(|| {
            Arc::new(Hub {
                db_path: db_path.to_path_buf(),
                clock: Mutex::new(Arc::new(SystemClock)),
                listener: Mutex::new(None),
                sessions: Mutex::new(HashMap::new()),
                changed: watch::channel(0).0,
            })
        })
        .clone()
}

fn existing_hub(db_path: &Path) -> Option<Arc<Hub>> {
    HUBS.lock().get(&state_key(db_path)).cloned()
}

/// Whether any authenticated browser extension host is connected to this daemon.
pub fn has_connected_host(daemon: &AkortDaemon) -> bool {
    existing_hub(daemon.database_path()).is_some_and(|hub| !hub.sessions.lock().is_empty())
}

/// Whether an authenticated host for `profile_id` is connected to this daemon.
pub fn has_connected_profile(daemon: &AkortDaemon, profile_id: &str) -> bool {
    existing_hub(daemon.database_path())
        .is_some_and(|hub| hub.sessions.lock().contains_key(profile_id))
}

/// Starts the listener on the current runtime if it is not running; returns its readiness signal.
fn start(db_path: &Path, clock: Option<Arc<dyn Clock>>) -> Option<watch::Receiver<Option<bool>>> {
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    let hub = hub_for(db_path);
    if let Some(clock) = clock {
        *hub.clock.lock() = clock;
    }
    let mut slot = hub.listener.lock();
    if let Some(listener) = slot.as_ref().filter(|l| !l.task.is_finished()) {
        return Some(listener.ready.clone());
    }
    let (ready_tx, ready) = watch::channel(None);
    let task = runtime.spawn(listen(hub.clone(), ready_tx));
    *slot = Some(Listener {
        task,
        ready: ready.clone(),
    });
    Some(ready)
}

/// Lazily starts the listener for a ledger without waiting for it (sync read paths).
pub(crate) fn ensure_started(db_path: &Path) {
    start(db_path, None);
}

/// Starts the listener with the daemon clock and waits until it is bound (or failed to bind).
pub(crate) async fn ensure_ready(daemon: &AkortDaemon) {
    let Some(mut ready) = start(daemon.database_path(), Some(daemon.clock.clone())) else {
        return;
    };
    let _ = ready.wait_for(Option::is_some).await;
}

/// Resolves once an authenticated host for `profile_id` is connected to this daemon's hub.
pub async fn bridge_session_connected(daemon: &AkortDaemon, profile_id: &str) {
    ensure_ready(daemon).await;
    let hub = hub_for(daemon.database_path());
    let mut changed = hub.changed.subscribe();
    let _ = changed
        .wait_for(|_| hub.sessions.lock().contains_key(profile_id))
        .await;
}

/// The local-IPC endpoint the host dials: `<state_dir>/browser-bridge.sock` or `<daemon pipe>-browser-bridge`.
pub fn bridge_endpoint(state_dir: &Path) -> Result<String, crate::error::DaemonError> {
    #[cfg(windows)]
    {
        let _ = state_dir;
        let sid = crate::ipc::current_user_sid()?;
        Ok(format!(
            "{}-browser-bridge",
            crate::ipc::windows_pipe_name_for_sid(&sid)?
        ))
    }
    #[cfg(not(windows))]
    {
        Ok(state_dir.join(BRIDGE_SOCKET_FILE).display().to_string())
    }
}

async fn listen(hub: Arc<Hub>, ready: watch::Sender<Option<bool>>) {
    let state_dir = hub.db_path.parent().unwrap_or(&hub.db_path).to_path_buf();
    if let Err(error) = accept_loop(hub, &state_dir, &ready).await {
        tracing::warn!(%error, "browser bridge hub listener stopped");
    }
    ready.send_if_modified(|state| state.is_none() && state.replace(false).is_none());
}

#[cfg(unix)]
async fn accept_loop(
    hub: Arc<Hub>,
    state_dir: &Path,
    ready: &watch::Sender<Option<bool>>,
) -> Result<(), crate::error::DaemonError> {
    let listener = crate::ipc::bind_local_uds(&state_dir.join(BRIDGE_SOCKET_FILE)).await?;
    ready.send_replace(Some(true));
    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(serve(hub.clone(), stream));
    }
}

#[cfg(windows)]
async fn accept_loop(
    hub: Arc<Hub>,
    state_dir: &Path,
    ready: &watch::Sender<Option<bool>>,
) -> Result<(), crate::error::DaemonError> {
    let sid = crate::ipc::current_user_sid()?;
    let name = bridge_endpoint(state_dir)?;
    let sddl = crate::ipc::windows_pipe_sddl_for_sid(&sid)?;
    let mut next = crate::ipc::create_pipe_instance(&name, &sddl, true)?;
    ready.send_replace(Some(true));
    loop {
        let connected = next.connect().await;
        let current = std::mem::replace(
            &mut next,
            crate::ipc::create_pipe_instance(&name, &sddl, false)?,
        );
        if connected.is_ok() {
            tokio::spawn(serve(hub.clone(), current));
        }
    }
}

#[cfg(not(any(unix, windows)))]
async fn accept_loop(
    _hub: Arc<Hub>,
    _state_dir: &Path,
    _ready: &watch::Sender<Option<bool>>,
) -> Result<(), crate::error::DaemonError> {
    Err(crate::error::DaemonError::Unsupported(
        "browser bridge hub needs a Unix socket or Windows named pipe".into(),
    ))
}

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> std::io::Result<Option<Value>> {
    let mut header = [0u8; 4];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "browser bridge frame exceeds 1 MiB",
        ));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    serde_json::from_slice::<Value>(&payload)
        .ok()
        .filter(Value::is_object)
        .map(Some)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "browser bridge frame is not a JSON object",
            )
        })
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Value) -> std::io::Result<()> {
    let payload = serde_json::to_vec(frame)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "browser bridge frame exceeds 1 MiB",
        ));
    }
    writer
        .write_all(&(payload.len() as u32).to_le_bytes())
        .await?;
    writer.write_all(&payload).await?;
    writer.flush().await
}

/// Verifies a presented `akort-bridge:<id>:<hex>` bearer: digest compared in constant time, then liveness.
fn verify_bearer(
    sql: &rusqlite::Connection,
    bearer: &str,
    now_ms: i64,
) -> Result<BridgeTokenRecord, Status> {
    let (token_id, _) = crate::authz::parse_bridge_bearer(bearer)
        .ok_or_else(|| Status::unauthenticated("malformed bridge bearer token"))?;
    let record = super::live_bridge_record(sql, token_id, now_ms)?;
    if !crate::authz::constant_time_str_eq(
        &crate::authz::token_digest_hex(bearer),
        &record.digest_hex,
    ) {
        return Err(Status::unauthenticated("bridge token rejected"));
    }
    Ok(record)
}

async fn authenticate(hub: &Hub, frame: Value) -> Result<BridgeTokenRecord, Status> {
    let Value::Object(fields) = frame else {
        return Err(Status::unauthenticated("expected bridge_auth"));
    };
    let token = match (fields.get("type"), fields.get("token"), fields.len()) {
        (Some(Value::String(kind)), Some(Value::String(token)), 2) if kind == "bridge_auth" => {
            zeroize::Zeroizing::new(token.clone())
        }
        _ => return Err(Status::unauthenticated("expected bridge_auth")),
    };
    let db_path = hub.db_path.clone();
    let now_ms = hub.clock.lock().now().timestamp_millis();
    tokio::task::spawn_blocking(move || {
        let sql = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|_| Status::unavailable("browser bridge ledger unavailable"))?;
        verify_bearer(&sql, &token, now_ms)
    })
    .await
    .map_err(|_| Status::internal("browser bridge auth task failed"))?
}

async fn serve<S: AsyncRead + AsyncWrite + Send + 'static>(hub: Arc<Hub>, stream: S) {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let first = match tokio::time::timeout(AUTH_TIMEOUT, read_frame(&mut reader)).await {
        Ok(Ok(Some(frame))) => frame,
        _ => return,
    };
    let record = match authenticate(&hub, first).await {
        Ok(record) => record,
        Err(status) => {
            let _ = write_frame(
                &mut writer,
                &json!({ "type": "bridge_auth_err", "code": "unauthorized", "message": status.message() }),
            )
            .await;
            let _ = writer.shutdown().await;
            return;
        }
    };
    let ok = json!({ "type": "bridge_auth_ok", "profile_id": record.profile_id, "token_id": record.token_id });
    if write_frame(&mut writer, &ok).await.is_err() {
        return;
    }
    let (outbound, mut queue) = mpsc::channel::<Value>(OUTBOUND_QUEUE);
    let session = Arc::new(Session {
        token_id: record.token_id,
        generation: GENERATION.fetch_add(1, Ordering::Relaxed),
        outbound,
        pending: Mutex::new(HashMap::new()),
    });
    let profile_id = record.profile_id;
    hub.sessions
        .lock()
        .insert(profile_id.clone(), session.clone());
    hub.changed.send_modify(|version| *version += 1);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = queue.recv().await {
            if write_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });
    while let Ok(Some(frame)) = read_frame(&mut reader).await {
        let reply_to = frame
            .get("id")
            .and_then(Value::as_str)
            .and_then(|id| session.pending.lock().remove(id));
        match reply_to {
            Some(waiter) => {
                let _ = waiter.send(frame);
            }
            None => tracing::debug!("browser bridge host sent an uncorrelated frame"),
        }
    }
    drop_session(&hub, &profile_id, session.generation);
    writer_task.abort();
}

fn drop_session(hub: &Hub, profile_id: &str, generation: u64) {
    let mut sessions = hub.sessions.lock();
    if sessions
        .get(profile_id)
        .is_some_and(|session| session.generation == generation)
    {
        sessions.remove(profile_id);
    }
}

/// The `PROTOCOL.md` identity tuple for a stored binding.
fn binding_frame(binding: &v1::BrowserTabBinding) -> Value {
    super::binding_json(binding)
}

fn unavailable(message: impl Into<String>) -> v1::BrowserToolError {
    v1::BrowserToolError {
        code: "tool_unavailable".into(),
        message: message.into(),
    }
}

/// A page-side result the host returned for one dispatched call.
pub(super) struct HostReply {
    pub result: Value,
    pub attachments: Vec<v1::Attachment>,
}

/// Sends one cleared call to the connected host for `profile_id`; `None` when no host is connected.
pub(super) async fn dispatch(
    daemon: &AkortDaemon,
    profile_id: &str,
    call: &super::BrowserToolCall,
) -> Option<Result<HostReply, v1::BrowserToolError>> {
    let hub = existing_hub(daemon.database_path())?;
    let session = hub.sessions.lock().get(profile_id).cloned()?;
    let token_id = session.token_id.clone();
    let now_ms = daemon.now().timestamp_millis();
    let live = daemon
        .store
        .read_sql(move |sql| Ok(super::live_bridge_record(sql, &token_id, now_ms)))
        .await;
    if !matches!(live, Ok(Ok(_))) {
        drop_session(&hub, profile_id, session.generation);
        return Some(Err(unavailable(
            "the connected browser extension host's bridge token is no longer live",
        )));
    }
    let request_id = uuid::Uuid::now_v7().to_string();
    let (waiter, reply) = oneshot::channel();
    session.pending.lock().insert(request_id.clone(), waiter);
    let frame = json!({
        "v": 1,
        "id": request_id,
        "type": "invoke",
        "call_id": call.call_id,
        "tool": super::tool_wire_name(call.tool),
        "arguments": Value::Object(call.arguments.clone()),
        "binding": binding_frame(&call.binding),
    });
    if session.outbound.send(frame).await.is_err() {
        drop_session(&hub, profile_id, session.generation);
        return Some(Err(unavailable("browser extension host disconnected")));
    }
    let answered = tokio::time::timeout(INVOKE_TIMEOUT, reply).await;
    session.pending.lock().remove(&request_id);
    Some(match answered {
        Ok(Ok(frame)) => parse_reply(frame, &call.call_id),
        Ok(Err(_)) => Err(unavailable(
            "browser extension host disconnected before answering",
        )),
        Err(_) => {
            send_stop_to(&session, &call.binding);
            Err(unavailable(format!(
                "browser extension host did not answer within {}s",
                INVOKE_TIMEOUT.as_secs()
            )))
        }
    })
}

fn parse_reply(frame: Value, call_id: &str) -> Result<HostReply, v1::BrowserToolError> {
    let internal = |message: &str| v1::BrowserToolError {
        code: "internal".into(),
        message: message.into(),
    };
    let Value::Object(mut fields) = frame else {
        return Err(internal("browser host reply is not an object"));
    };
    let text = |fields: &Map<String, Value>, key: &str| {
        fields
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    match fields.get("type").and_then(Value::as_str) {
        Some("error") => {
            return Err(v1::BrowserToolError {
                code: Some(text(&fields, "code"))
                    .filter(|c| !c.is_empty())
                    .unwrap_or_else(|| "internal".into()),
                message: text(&fields, "message"),
            });
        }
        Some("result") => {}
        _ => return Err(internal("browser host reply is neither result nor error")),
    }
    if fields.get("call_id").and_then(Value::as_str) != Some(call_id) {
        return Err(internal("browser host reply names another call_id"));
    }
    match fields.get("outcome").and_then(Value::as_str) {
        Some("ok") => {}
        Some("error") => {
            let error = fields.remove("error").unwrap_or_default();
            return Err(v1::BrowserToolError {
                code: error
                    .get("code")
                    .and_then(Value::as_str)
                    .unwrap_or("internal")
                    .into(),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
            });
        }
        _ => return Err(internal("browser host reply has an unexpected outcome")),
    }
    let attachments = match fields.remove("attachments") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(parse_attachment)
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| internal("browser host reply carries a malformed attachment"))?,
        Some(_) => return Err(internal("browser host attachments must be an array")),
    };
    Ok(HostReply {
        result: fields.remove("result").unwrap_or(Value::Null),
        attachments,
    })
}

fn parse_attachment(value: &Value) -> Option<v1::Attachment> {
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    let dimension = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    Some(v1::Attachment {
        id: text("id")?,
        media_type: text("media_type")?,
        byte_size: value.get("byte_size")?.as_u64()?,
        sha256: text("sha256").unwrap_or_default(),
        name: text("name").unwrap_or_default(),
        width: dimension("width"),
        height: dimension("height"),
        artifact: None,
    })
}

fn send_stop_to(session: &Session, binding: &v1::BrowserTabBinding) {
    let frame = json!({
        "v": 1,
        "id": uuid::Uuid::now_v7().to_string(),
        "type": "stop",
        "binding": binding_frame(binding),
    });
    if session.outbound.try_send(frame).is_err() {
        tracing::debug!("browser bridge stop frame dropped");
    }
}

/// Best-effort `stop` to the connected host for the binding's profile; never blocks.
pub(super) fn send_stop(db_path: &Path, binding: &v1::BrowserTabBinding) {
    let Some(hub) = existing_hub(db_path) else {
        return;
    };
    let session = hub.sessions.lock().get(&binding.profile_id).cloned();
    if let Some(session) = session {
        send_stop_to(&session, binding);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_map_ok_error_and_reject_foreign_call_ids() {
        let Ok(ok) = parse_reply(
            json!({"v":1,"id":"r","type":"result","call_id":"c","outcome":"ok","result":{"text":"hi"},
                   "attachments":[{"id":"a","media_type":"image/png","byte_size":3,"sha256":"00","name":"s.png","width":2}]}),
            "c",
        ) else {
            panic!("ok reply");
        };
        assert_eq!(ok.result, json!({"text":"hi"}));
        assert_eq!(ok.attachments.len(), 1);
        assert_eq!(ok.attachments[0].width, Some(2));
        let err = parse_reply(
            json!({"v":1,"id":"r","type":"error","code":"stopped","message":"user stop"}),
            "c",
        )
        .err()
        .expect("error reply");
        assert_eq!(
            (err.code.as_str(), err.message.as_str()),
            ("stopped", "user stop")
        );
        let foreign = parse_reply(
            json!({"v":1,"id":"r","type":"result","call_id":"other","outcome":"ok","result":{}}),
            "c",
        )
        .err()
        .expect("foreign call");
        assert_eq!(foreign.code, "internal");
    }

    #[tokio::test]
    async fn frames_are_length_prefixed_and_capped() {
        let (mut a, mut b) = tokio::io::duplex(64);
        let writer = tokio::spawn(async move {
            write_frame(&mut a, &json!({"type":"bridge_auth","token":"x"}))
                .await
                .expect("write");
            a.write_all(&((MAX_FRAME_BYTES as u32) + 1).to_le_bytes())
                .await
                .expect("oversized header");
        });
        let frame = read_frame(&mut b).await.expect("read").expect("frame");
        assert_eq!(frame["type"], "bridge_auth");
        assert!(read_frame(&mut b).await.is_err(), "oversized frame refused");
        writer.await.expect("writer");
    }
}
