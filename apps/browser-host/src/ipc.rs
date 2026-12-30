//! Local-IPC-only daemon transport authenticated with the scoped, revocable bridge credential.

use std::fmt;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use akort_client::{AkortClient, BackendMode, ClientError, GrpcAuth, GrpcTransport, v1};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc};
use zeroize::Zeroizing;

use crate::bridge::{BrowserDaemonClient, DaemonError, ReverseChannel, ReverseEvent, ToolCall};
use crate::protocol::{Binding, ErrorCode, encode_frame, encode_message, read_frame};

/// Matches `akort_daemon_kernel::ipc::BRIDGE_TOKEN_FILE`.
pub const BRIDGE_TOKEN_FILE: &str = "bridge.token";
pub const BRIDGE_TOKEN_FILE_ENV: &str = "AKORT_BRIDGE_TOKEN_FILE";
/// Matches `akort_daemon_kernel::identity::BRIDGE_TOKEN_PREFIX`.
pub const BRIDGE_TOKEN_PREFIX: &str = "akort-bridge:";
const OWNER_TOKEN_FILE: &str = "session.token";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcError {
    Endpoint(String),
    Credential(String),
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Endpoint(message) => write!(f, "invalid endpoint: {message}"),
            Self::Credential(message) => write!(f, "bridge credential: {message}"),
        }
    }
}

impl std::error::Error for IpcError {}

/// The daemon state directory, resolved like `apps/desktop/src/cli.rs` `default_state_dir`.
pub fn resolve_state_dir(get_env: impl Fn(&str) -> Option<String>) -> PathBuf {
    let set = |key: &str| get_env(key).filter(|value| !value.trim().is_empty());
    if let Some(dir) = set("AKORT_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if cfg!(windows) {
        if let Some(local) = set("LOCALAPPDATA") {
            return PathBuf::from(local).join("akort");
        }
    } else {
        if let Some(xdg) = set("XDG_STATE_HOME") {
            return PathBuf::from(xdg).join("akort");
        }
        if let Some(home) = set("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("akort");
        }
    }
    std::env::temp_dir().join("akort")
}

/// `--bridge-token-file`, else `$AKORT_BRIDGE_TOKEN_FILE`, else `<state_dir>/bridge.token`; never the owner `session.token`.
pub fn resolve_token_path(
    flag: Option<PathBuf>,
    env: Option<String>,
    state_dir: &Path,
) -> Result<PathBuf, IpcError> {
    let path = flag
        .or_else(|| {
            env.filter(|value| !value.trim().is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| state_dir.join(BRIDGE_TOKEN_FILE));
    validate_token_path(&path)?;
    Ok(path)
}

/// Refuses a token path that names no file or names the owner `session.token`.
pub fn validate_token_path(path: &Path) -> Result<(), IpcError> {
    match path.file_name() {
        None => Err(IpcError::Credential(format!(
            "{}: not a token file path",
            path.display()
        ))),
        Some(name) if name == OWNER_TOKEN_FILE => Err(IpcError::Credential(format!(
            "{} is the owner session token; the browser host only accepts a bridge token",
            path.display()
        ))),
        Some(_) => Ok(()),
    }
}

/// Accepts only a local Unix socket or Windows named pipe; every network scheme is refused.
pub fn parse_endpoint(raw: &str) -> Result<BackendMode, IpcError> {
    let trimmed = raw.trim();
    let refuse = |why: &str| IpcError::Endpoint(format!("{trimmed}: {why}"));
    if trimmed.is_empty() {
        return Err(refuse("empty"));
    }
    let candidate = if cfg!(unix) && trimmed.starts_with('/') {
        format!("unix://{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let mode = BackendMode::parse(&candidate).map_err(|error| refuse(&error.to_string()))?;
    match mode {
        BackendMode::Unix { .. } if cfg!(unix) => Ok(mode),
        BackendMode::NamedPipe { .. } if cfg!(windows) => Ok(mode),
        BackendMode::Unix { .. } | BackendMode::NamedPipe { .. } => Err(refuse(
            "this IPC transport is not available on this platform",
        )),
        _ => Err(refuse(
            "only local IPC (unix:// socket or Windows named pipe) is allowed; network endpoints are refused",
        )),
    }
}

pub fn default_endpoint(state_dir: &Path) -> Result<BackendMode, IpcError> {
    BackendMode::local_ipc(state_dir).map_err(|error| IpcError::Endpoint(error.to_string()))
}

/// Where the daemon serves the reverse-invoke bridge; derived from, and as local as, the daemon endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeAddr {
    Unix(PathBuf),
    Pipe(String),
}

pub const BRIDGE_SOCKET_FILE: &str = "browser-bridge.sock";
const BRIDGE_PIPE_SUFFIX: &str = "-browser-bridge";

/// Re-validates `mode` through [`parse_endpoint`] and returns its canonical gRPC URI and bridge address.
fn validate_endpoint(mode: &BackendMode) -> Result<(String, BridgeAddr), IpcError> {
    let canonical = parse_endpoint(&endpoint_uri(mode)?)?;
    let bridge = match &canonical {
        BackendMode::Unix { path } => {
            let parent = path.parent().filter(|_| path.file_name().is_some());
            let lexical = path
                .components()
                .all(|part| !matches!(part, Component::ParentDir | Component::CurDir));
            match parent {
                Some(dir) if path.is_absolute() && lexical => {
                    BridgeAddr::Unix(dir.join(BRIDGE_SOCKET_FILE))
                }
                _ => {
                    return Err(IpcError::Endpoint(format!(
                        "{}: the daemon socket must be an absolute, normalized path",
                        path.display()
                    )));
                }
            }
        }
        BackendMode::NamedPipe { name } => BridgeAddr::Pipe(format!("{name}{BRIDGE_PIPE_SUFFIX}")),
        other => return Err(IpcError::Endpoint(format!("{other:?} is not local IPC"))),
    };
    Ok((endpoint_uri(&canonical)?, bridge))
}

fn endpoint_uri(mode: &BackendMode) -> Result<String, IpcError> {
    match mode {
        BackendMode::Unix { path } => path
            .to_str()
            .map(|path| format!("unix://{path}"))
            .ok_or_else(|| IpcError::Endpoint(format!("{}: not UTF-8", path.display()))),
        BackendMode::NamedPipe { name } => Ok(name.clone()),
        other => Err(IpcError::Endpoint(format!("{other:?} is not local IPC"))),
    }
}

/// A parsed `akort-bridge:<token_id>:<hex>` bearer; `Debug` never prints the secret.
#[derive(Clone)]
pub struct BridgeCredential {
    bearer: Zeroizing<String>,
    token_id: String,
}

impl fmt::Debug for BridgeCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgeCredential")
            .field("token_id", &self.token_id)
            .field("bearer", &"[REDACTED]")
            .finish()
    }
}

impl PartialEq for BridgeCredential {
    fn eq(&self, other: &Self) -> bool {
        self.bearer.as_str() == other.bearer.as_str()
    }
}

impl BridgeCredential {
    pub fn parse(raw: &str) -> Result<Self, IpcError> {
        let bearer = raw.trim();
        let malformed = || {
            IpcError::Credential(format!(
                "not a bridge token (expected {BRIDGE_TOKEN_PREFIX}<token_id>:<hex>)"
            ))
        };
        let (token_id, secret) = bearer
            .strip_prefix(BRIDGE_TOKEN_PREFIX)
            .and_then(|rest| rest.split_once(':'))
            .ok_or_else(malformed)?;
        let token_id_ok = !token_id.is_empty()
            && !token_id
                .chars()
                .any(|c| c == ':' || c.is_whitespace() || c.is_control());
        let secret_ok = !secret.is_empty() && secret.bytes().all(|b| b.is_ascii_hexdigit());
        if !token_id_ok || !secret_ok {
            return Err(malformed());
        }
        Ok(Self {
            token_id: token_id.to_owned(),
            bearer: Zeroizing::new(bearer.to_owned()),
        })
    }

    pub fn read(path: &Path) -> Result<Self, IpcError> {
        let raw = Zeroizing::new(std::fs::read_to_string(path).map_err(|error| {
            IpcError::Credential(format!("cannot read {}: {error}", path.display()))
        })?);
        Self::parse(&raw).map_err(|error| match error {
            IpcError::Credential(why) => IpcError::Credential(format!("{}: {why}", path.display())),
            other => other,
        })
    }

    pub fn token_id(&self) -> &str {
        &self.token_id
    }

    /// The actor and device the daemon expects for this bridge token (`akort_daemon_kernel::identity::bridge_device_id`).
    pub fn device_id(&self) -> String {
        format!("bridge:{}", self.token_id)
    }

    fn auth(&self) -> GrpcAuth {
        let device = self.device_id();
        GrpcAuth::new(device.clone(), device, self.bearer.as_str())
    }

    /// The reverse-bridge handshake frame payload; zeroized on drop like the bearer itself.
    fn bridge_auth_payload(&self) -> Zeroizing<Vec<u8>> {
        let token = Zeroizing::new(
            serde_json::to_string(self.bearer.as_str()).expect("a string serializes"),
        );
        Zeroizing::new(
            format!(r#"{{"type":"bridge_auth","token":{}}}"#, token.as_str()).into_bytes(),
        )
    }
}

const ROTATION_RETRIES: u32 = 2;
const ROTATION_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Whether `bridge.token` now holds a credential other than `used`, allowing for a rename in progress.
async fn await_rotation(token_path: &Path, used: &BridgeCredential) -> bool {
    for attempt in 0..=ROTATION_RETRIES {
        if BridgeCredential::read(token_path).is_ok_and(|fresh| fresh != *used) {
            return true;
        }
        if attempt < ROTATION_RETRIES {
            tokio::time::sleep(ROTATION_RETRY_DELAY).await;
        }
    }
    false
}

#[derive(Clone)]
struct Connection {
    transport: GrpcTransport,
    credential: BridgeCredential,
    environment_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Connect,
    Command,
    Invoke,
}

/// Maps a daemon/transport failure to the protocol code the extension acts on.
fn map_client_error(op: Op, error: &ClientError) -> DaemonError {
    let code = match error {
        ClientError::Transport(_) | ClientError::Closed => ErrorCode::DaemonUnavailable,
        // A refused bridge token is a host/daemon pairing problem, never a user approval decision.
        ClientError::Unauthorized(_) => ErrorCode::DaemonUnavailable,
        ClientError::InvalidArgument(_) => ErrorCode::InvalidBinding,
        ClientError::NotFound(_) => ErrorCode::NotBound,
        ClientError::Conflict(_) | ClientError::InvalidPageCut(_) => ErrorCode::IdentityMismatch,
        ClientError::IncompatibleProtocol(_) if op == Op::Invoke => ErrorCode::ToolUnavailable,
        ClientError::IncompatibleProtocol(_) => ErrorCode::DaemonUnavailable,
        _ => ErrorCode::Internal,
    };
    DaemonError::new(code, error.to_string())
}

/// Production backend: a lazy gRPC channel over the daemon's UDS or named pipe, never TCP.
pub struct IpcBrowserClient {
    endpoint: String,
    bridge: BridgeAddr,
    token_path: PathBuf,
    connection: Mutex<Option<Connection>>,
}

impl IpcBrowserClient {
    /// Validates the endpoint (local UDS or named pipe on this platform only) and the bridge token path.
    pub fn new(endpoint: &BackendMode, token_path: PathBuf) -> Result<Self, IpcError> {
        let (endpoint, bridge) = validate_endpoint(endpoint)?;
        validate_token_path(&token_path)?;
        Ok(Self {
            endpoint,
            bridge,
            token_path,
            connection: Mutex::new(None),
        })
    }

    pub fn bridge_addr(&self) -> &BridgeAddr {
        &self.bridge
    }

    async fn connection(&self) -> Result<Connection, DaemonError> {
        let mut slot = self.connection.lock().await;
        if let Some(connection) = slot.as_ref() {
            return Ok(connection.clone());
        }
        let credential = BridgeCredential::read(&self.token_path)
            .map_err(|error| DaemonError::new(ErrorCode::DaemonUnavailable, error.to_string()))?;
        let transport = GrpcTransport::lazy_with_auth(&self.endpoint, Some(credential.auth()))
            .map_err(|error| map_client_error(Op::Connect, &error))?;
        let window = v1::Window {
            page: Some(v1::PageRequest {
                page_size: 1,
                page_token: String::new(),
            }),
            ..Default::default()
        };
        let listed = transport
            .list_tab_bindings(akort_client::list_tab_bindings_request(window))
            .await
            .map_err(|error| map_client_error(Op::Connect, &error))?;
        let environment_id = listed
            .at
            .map(|cursor| cursor.environment_id)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                DaemonError::new(
                    ErrorCode::DaemonUnavailable,
                    "daemon reported no environment id",
                )
            })?;
        let connection = Connection {
            transport,
            credential,
            environment_id,
        };
        *slot = Some(connection.clone());
        Ok(connection)
    }

    async fn forget(&self) {
        *self.connection.lock().await = None;
    }

    /// Runs `call`; on an auth refusal after the bridge token was re-minted, reconnects with it and retries once.
    async fn call<T, F, Fut>(&self, op: Op, call: F) -> Result<T, DaemonError>
    where
        F: Fn(Connection) -> Fut,
        Fut: Future<Output = Result<T, ClientError>>,
    {
        let connection = self.connection().await?;
        let used = connection.credential.clone();
        let error = match call(connection).await {
            Ok(value) => return Ok(value),
            Err(ClientError::Unauthorized(why)) => {
                self.forget().await;
                if !await_rotation(&self.token_path, &used).await {
                    return Err(map_client_error(op, &ClientError::Unauthorized(why)));
                }
                match call(self.connection().await?).await {
                    Ok(value) => return Ok(value),
                    Err(error) => error,
                }
            }
            Err(error) => error,
        };
        if error.is_transport() || matches!(error, ClientError::Unauthorized(_)) {
            self.forget().await;
        }
        Err(map_client_error(op, &error))
    }
}

fn command_meta(
    environment_id: &str,
    device_id: String,
    client_request_id: &str,
) -> v1::CommandMeta {
    v1::CommandMeta {
        client_request_id: client_request_id.to_owned(),
        target: Some(v1::Target {
            environment_id: environment_id.to_owned(),
            ..Default::default()
        }),
        expected_revision: 0,
        device_id,
    }
}

/// The `BindTab` request for an extension `bind`; an omitted approval is `NotRequired` (the daemon decides later).
fn bind_tab_request(
    environment_id: &str,
    device_id: String,
    client_request_id: &str,
    binding: &Binding,
) -> v1::BindTabRequest {
    let mut proto = binding.to_proto(environment_id);
    proto
        .external_origin_approval
        .get_or_insert(v1::ExternalOriginApproval::NotRequired as i32);
    v1::BindTabRequest {
        meta: Some(command_meta(environment_id, device_id, client_request_id)),
        binding: Some(proto),
    }
}

impl BrowserDaemonClient for IpcBrowserClient {
    async fn check_connected(&self) -> bool {
        match self.connection().await {
            Ok(_) => true,
            Err(error) => {
                eprintln!(
                    "akort-browser-host: daemon not connected: {}",
                    error.message
                );
                false
            }
        }
    }

    async fn bind_tab(&self, binding: Binding) -> Result<v1::Receipt, DaemonError> {
        let request_id = uuid::Uuid::now_v7().to_string();
        self.call(Op::Command, |connection| {
            let request = bind_tab_request(
                &connection.environment_id,
                connection.credential.device_id(),
                &request_id,
                &binding,
            );
            async move { connection.transport.bind_tab(request).await }
        })
        .await
    }

    async fn unbind_tab(&self, binding_id: String) -> Result<v1::Receipt, DaemonError> {
        let request_id = uuid::Uuid::now_v7().to_string();
        self.call(Op::Command, |connection| {
            let request = v1::UnbindTabRequest {
                meta: Some(command_meta(
                    &connection.environment_id,
                    connection.credential.device_id(),
                    &request_id,
                )),
                binding_id: binding_id.clone(),
            };
            async move { connection.transport.unbind_tab(request).await }
        })
        .await
    }

    async fn invoke_browser_tool(
        &self,
        call: ToolCall,
    ) -> Result<v1::BrowserToolResponse, DaemonError> {
        self.call(Op::Invoke, |connection| {
            let request = v1::BrowserToolRequest {
                target: Some(v1::Target {
                    environment_id: connection.environment_id.clone(),
                    ..Default::default()
                }),
                call_id: call.call_id.clone(),
                tool: Some(call.tool as i32),
                binding: Some(call.binding.to_proto(&connection.environment_id)),
                arguments_json: call.arguments_json.clone(),
            };
            async move { connection.transport.invoke_browser_tool(request).await }
        })
        .await
    }

    fn open_reverse_channel(&self) -> Option<ReverseChannel> {
        let (incoming_tx, incoming) = mpsc::channel(REVERSE_QUEUE);
        let (outgoing, outgoing_rx) = mpsc::unbounded_channel();
        let pump = tokio::spawn(reverse_pump(
            self.bridge.clone(),
            self.token_path.clone(),
            incoming_tx,
            outgoing_rx,
        ));
        Some(ReverseChannel {
            incoming,
            outgoing,
            pump: Some(pump),
        })
    }
}

const REVERSE_QUEUE: usize = 64;
const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(10);
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);

trait BridgeIo: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> BridgeIo for T {}

async fn connect_bridge(addr: &BridgeAddr) -> std::io::Result<Box<dyn BridgeIo>> {
    let unsupported = || {
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "this IPC transport is not available on this platform",
        )
    };
    match addr {
        #[cfg(unix)]
        BridgeAddr::Unix(path) => Ok(Box::new(tokio::net::UnixStream::connect(path).await?)),
        #[cfg(windows)]
        BridgeAddr::Pipe(name) => Ok(Box::new(
            tokio::net::windows::named_pipe::ClientOptions::new().open(name)?,
        )),
        #[allow(unreachable_patterns)]
        _ => Err(unsupported()),
    }
}

/// Connects to the reverse bridge and completes `bridge_auth` with the current bridge token.
async fn open_bridge(addr: &BridgeAddr, token_path: &Path) -> Result<Box<dyn BridgeIo>, String> {
    let credential = BridgeCredential::read(token_path).map_err(|error| error.to_string())?;
    let mut stream = connect_bridge(addr)
        .await
        .map_err(|error| format!("connect {addr:?}: {error}"))?;
    let hello = Zeroizing::new(
        encode_frame(&credential.bridge_auth_payload()).map_err(|error| error.to_string())?,
    );
    let handshake = async {
        stream.write_all(&hello).await.map_err(|e| e.to_string())?;
        stream.flush().await.map_err(|e| e.to_string())?;
        let reply = read_frame(&mut stream)
            .await
            .map_err(|error| format!("{error:?}"))?
            .ok_or("the daemon closed the bridge during auth")?;
        let reply: Value = serde_json::from_slice(&reply).map_err(|e| e.to_string())?;
        match reply.get("type").and_then(Value::as_str) {
            Some("bridge_auth_ok") => Ok(()),
            Some("bridge_auth_err") => Err(format!(
                "bridge auth refused: {} {}",
                reply["code"].as_str().unwrap_or("?"),
                reply["message"].as_str().unwrap_or_default()
            )),
            _ => Err("unexpected bridge auth reply".to_owned()),
        }
    };
    tokio::time::timeout(AUTH_TIMEOUT, handshake)
        .await
        .map_err(|_| "bridge auth timed out".to_owned())??;
    Ok(stream)
}

enum Ended {
    Lost,
    SessionGone,
}

/// Pumps one authenticated bridge connection until it drops or the session ends.
async fn serve_bridge(
    stream: Box<dyn BridgeIo>,
    incoming: &mpsc::Sender<ReverseEvent>,
    outgoing: &mut mpsc::UnboundedReceiver<Value>,
) -> Ended {
    let (mut read, mut write) = tokio::io::split(stream);
    let reader = async {
        loop {
            let payload = match read_frame(&mut read).await {
                Ok(Some(payload)) => payload,
                Ok(None) => return,
                Err(error) => {
                    crate::bridge::log(format_args!("reverse bridge read failed: {error:?}"));
                    return;
                }
            };
            match serde_json::from_slice::<Value>(&payload) {
                Ok(frame) => {
                    if incoming.send(ReverseEvent::Frame(frame)).await.is_err() {
                        return;
                    }
                }
                Err(_) => crate::bridge::log("reverse bridge sent a non-JSON frame"),
            }
        }
    };
    tokio::pin!(reader);
    loop {
        tokio::select! {
            () = &mut reader => return Ended::Lost,
            frame = outgoing.recv() => {
                let Some(frame) = frame else {
                    let _ = write.shutdown().await;
                    return Ended::SessionGone;
                };
                let bytes = encode_message(&frame).unwrap_or_else(|oversized| oversized.error_frame);
                if write.write_all(&bytes).await.is_err() || write.flush().await.is_err() {
                    return Ended::Lost;
                }
            }
        }
    }
}

/// Keeps the reverse bridge connected for the session's lifetime with capped exponential backoff.
async fn reverse_pump(
    addr: BridgeAddr,
    token_path: PathBuf,
    incoming: mpsc::Sender<ReverseEvent>,
    mut outgoing: mpsc::UnboundedReceiver<Value>,
) {
    let mut backoff = BACKOFF_MIN;
    loop {
        match open_bridge(&addr, &token_path).await {
            Ok(stream) => {
                backoff = BACKOFF_MIN;
                if let Ended::SessionGone = serve_bridge(stream, &incoming, &mut outgoing).await {
                    return;
                }
                if incoming.send(ReverseEvent::Reset).await.is_err() {
                    return;
                }
            }
            Err(why) => crate::bridge::log(format_args!("reverse bridge unavailable: {why}")),
        }
        let retry = tokio::time::sleep(backoff);
        tokio::pin!(retry);
        loop {
            tokio::select! {
                () = &mut retry => break,
                () = incoming.closed() => return,
                // Replies for a dropped connection have no caller left; the daemon failed those calls.
                frame = outgoing.recv() => if frame.is_none() { return },
            }
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEX: &str = "c0ffee00c0ffee00c0ffee00c0ffee00";

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn bridge_token_parses_and_derives_device_id() {
        let credential = BridgeCredential::parse(&format!("  akort-bridge:tok-1:{HEX}\n")).unwrap();
        assert_eq!(credential.token_id(), "tok-1");
        assert_eq!(credential.device_id(), "bridge:tok-1");
        let auth = credential.auth();
        assert_eq!(auth.actor, "bridge:tok-1");
        assert_eq!(auth.device_id, "bridge:tok-1");
        assert_eq!(
            auth.credential().as_str(),
            format!("akort-bridge:tok-1:{HEX}")
        );
        assert!(!format!("{credential:?}").contains(HEX));
    }

    #[test]
    fn non_bridge_and_session_tokens_are_rejected() {
        for bad in [
            "",
            HEX,
            "akort-bridge::c0ffee",
            "akort-bridge:tok-1:",
            "akort-bridge:tok-1:aa:bb",
            "akort-bridge:tok 1:c0ffee",
            "akort-bridge:tok-1:c0 ffee",
            "akort-bridge:tok-1:not-hex",
            "akort-bridge:tok-1",
            "akort-agent:tok-1:c0ffee",
            "owner-session-token-abcdef",
        ] {
            assert!(
                matches!(BridgeCredential::parse(bad), Err(IpcError::Credential(_))),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn token_path_resolution_never_uses_session_token() {
        let state = Path::new("/state");
        assert_eq!(
            resolve_token_path(None, None, state).unwrap(),
            state.join("bridge.token")
        );
        assert_eq!(
            resolve_token_path(None, Some("/env/b.token".into()), state).unwrap(),
            PathBuf::from("/env/b.token")
        );
        assert_eq!(
            resolve_token_path(
                Some("/flag/b.token".into()),
                Some("/env/b.token".into()),
                state
            )
            .unwrap(),
            PathBuf::from("/flag/b.token")
        );
        assert!(resolve_token_path(Some("/state/session.token".into()), None, state).is_err());
        assert!(resolve_token_path(None, Some("/state/session.token".into()), state).is_err());
    }

    #[test]
    fn reads_and_rejects_token_files() {
        let dir = std::env::temp_dir().join(format!("akort-bh-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("bridge.token");
        std::fs::write(&good, format!("akort-bridge:abc:{HEX}\n")).unwrap();
        assert_eq!(BridgeCredential::read(&good).unwrap().token_id(), "abc");
        let owner = dir.join("other.token");
        std::fs::write(&owner, "plain-owner-secret").unwrap();
        assert!(BridgeCredential::read(&owner).is_err());
        assert!(BridgeCredential::read(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn state_dir_resolution_matches_desktop() {
        assert_eq!(
            resolve_state_dir(env(&[("AKORT_STATE_DIR", "/a"), ("HOME", "/h")])),
            PathBuf::from("/a")
        );
        if cfg!(unix) {
            assert_eq!(
                resolve_state_dir(env(&[("XDG_STATE_HOME", "/x"), ("HOME", "/h")])),
                PathBuf::from("/x/akort")
            );
            assert_eq!(
                resolve_state_dir(env(&[("HOME", "/h")])),
                PathBuf::from("/h/.local/state/akort")
            );
        }
    }

    #[test]
    fn network_endpoints_are_refused() {
        for bad in [
            "http://127.0.0.1:50051",
            "https://localhost:443",
            "grpc://127.0.0.1:50051",
            "grpc://[::1]:50051",
            "grpcs://example.com:443",
            "tcp://127.0.0.1:1",
            "localhost:50051",
            "127.0.0.1:50051",
            "[::1]:50051",
            "coord+wss://relay.example/v1/tunnel",
            "shadow",
            "",
            r"\\host\pipe\akortd",
        ] {
            assert!(
                matches!(parse_endpoint(bad), Err(IpcError::Endpoint(_))),
                "{bad:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_endpoints_are_accepted() {
        assert_eq!(
            parse_endpoint("unix:///run/akortd.sock").unwrap(),
            BackendMode::Unix {
                path: "/run/akortd.sock".into()
            }
        );
        assert_eq!(
            parse_endpoint("/run/akortd.sock").unwrap(),
            BackendMode::Unix {
                path: "/run/akortd.sock".into()
            }
        );
        assert!(parse_endpoint(r"npipe://akortd-S-1-5-21-7").is_err());
        assert_eq!(
            endpoint_uri(&default_endpoint(Path::new("/s")).unwrap()).unwrap(),
            "unix:///s/akortd.sock"
        );
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_endpoints_are_accepted() {
        assert!(matches!(
            parse_endpoint(r"\\.\pipe\akortd-S-1-5-21-7").unwrap(),
            BackendMode::NamedPipe { .. }
        ));
        assert!(matches!(
            parse_endpoint("npipe://akortd-S-1-5-21-7").unwrap(),
            BackendMode::NamedPipe { .. }
        ));
        assert!(parse_endpoint("unix:///run/akortd.sock").is_err());
    }

    #[test]
    fn client_errors_map_to_protocol_codes() {
        let cases = [
            (
                Op::Invoke,
                ClientError::Transport("x".into()),
                ErrorCode::DaemonUnavailable,
            ),
            (
                Op::Invoke,
                ClientError::Closed,
                ErrorCode::DaemonUnavailable,
            ),
            (
                Op::Connect,
                ClientError::Unauthorized("x".into()),
                ErrorCode::DaemonUnavailable,
            ),
            (
                Op::Invoke,
                ClientError::Unauthorized("x".into()),
                ErrorCode::DaemonUnavailable,
            ),
            (
                Op::Command,
                ClientError::Unauthorized("x".into()),
                ErrorCode::DaemonUnavailable,
            ),
            (
                Op::Command,
                ClientError::InvalidArgument("x".into()),
                ErrorCode::InvalidBinding,
            ),
            (
                Op::Invoke,
                ClientError::NotFound("x".into()),
                ErrorCode::NotBound,
            ),
            (
                Op::Invoke,
                ClientError::Conflict("x".into()),
                ErrorCode::IdentityMismatch,
            ),
            (
                Op::Invoke,
                ClientError::InvalidPageCut("x".into()),
                ErrorCode::IdentityMismatch,
            ),
            (
                Op::Invoke,
                ClientError::IncompatibleProtocol("x".into()),
                ErrorCode::ToolUnavailable,
            ),
            (
                Op::Command,
                ClientError::IncompatibleProtocol("x".into()),
                ErrorCode::DaemonUnavailable,
            ),
            (
                Op::Invoke,
                ClientError::SpkiPinMismatch,
                ErrorCode::Internal,
            ),
        ];
        for (op, error, code) in cases {
            assert_eq!(map_client_error(op, &error).code, code, "{op:?} {error:?}");
        }
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("akort-bh-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn identity() -> Binding {
        Binding::parse(
            &serde_json::json!({"actor_id": "a", "mission_id": "m", "profile_id": "p", "tab_id": "1",
                "frame_id": "0", "document_id": "d", "origin": "https://example.com"}),
            crate::protocol::BindingMode::BindRequest,
        )
        .unwrap()
    }

    #[test]
    fn bind_without_approval_forwards_not_required() {
        let request = bind_tab_request("env-1", "bridge:t".into(), "req-1", &identity());
        let binding = request.binding.unwrap();
        assert_eq!(
            binding.external_origin_approval,
            Some(v1::ExternalOriginApproval::NotRequired as i32)
        );
        assert!(binding.r#ref.is_none());
        let meta = request.meta.unwrap();
        assert_eq!(meta.client_request_id, "req-1");
        assert_eq!(meta.device_id, "bridge:t");
        assert_eq!(meta.target.unwrap().environment_id, "env-1");

        let mut explicit = identity();
        explicit.external_origin_approval = Some(crate::protocol::Approval::NotRequired);
        let request = bind_tab_request("env-1", "bridge:t".into(), "req-2", &explicit);
        assert_eq!(
            request.binding.unwrap().external_origin_approval,
            Some(v1::ExternalOriginApproval::NotRequired as i32)
        );
    }

    #[test]
    fn constructor_refuses_unvalidated_transports_and_owner_tokens() {
        let token = PathBuf::from("/s/bridge.token");
        for bad in [
            BackendMode::Grpc {
                endpoint: "grpc://127.0.0.1:50051".into(),
            },
            BackendMode::Shadow,
            BackendMode::Unix {
                path: "relative/akortd.sock".into(),
            },
            BackendMode::Unix {
                path: "/s/../etc/akortd.sock".into(),
            },
            BackendMode::Unix { path: "/".into() },
            BackendMode::Unix {
                path: "@abstract".into(),
            },
            BackendMode::NamedPipe {
                name: r"\\host\pipe\akortd".into(),
            },
            BackendMode::NamedPipe {
                name: "http://127.0.0.1:1".into(),
            },
        ] {
            assert!(
                matches!(
                    IpcBrowserClient::new(&bad, token.clone()),
                    Err(IpcError::Endpoint(_))
                ),
                "{bad:?}"
            );
        }
        let local = default_endpoint(Path::new("/s")).unwrap();
        for bad in ["/s/session.token", "/"] {
            assert!(
                matches!(
                    IpcBrowserClient::new(&local, bad.into()),
                    Err(IpcError::Credential(_))
                ),
                "{bad}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn bridge_socket_sits_next_to_the_daemon_socket() {
        let client = IpcBrowserClient::new(
            &BackendMode::Unix {
                path: "/run/akort/akortd.sock".into(),
            },
            "/s/bridge.token".into(),
        )
        .unwrap();
        assert_eq!(
            client.bridge_addr(),
            &BridgeAddr::Unix("/run/akort/browser-bridge.sock".into())
        );
    }

    #[cfg(windows)]
    #[test]
    fn bridge_pipe_derives_from_the_daemon_pipe() {
        let client = IpcBrowserClient::new(
            &BackendMode::NamedPipe {
                name: "npipe://akortd-S-1-5-21-7".into(),
            },
            r"C:\s\bridge.token".into(),
        )
        .unwrap();
        assert_eq!(
            client.bridge_addr(),
            &BridgeAddr::Pipe(r"\\.\pipe\akortd-S-1-5-21-7-browser-bridge".into())
        );
    }

    #[tokio::test]
    async fn auth_refusal_waits_briefly_for_a_rotated_token() {
        let dir = temp_dir();
        let path = dir.join("bridge.token");
        std::fs::write(&path, format!("akort-bridge:old:{HEX}")).unwrap();
        let used = BridgeCredential::read(&path).unwrap();
        assert!(!await_rotation(&path, &used).await, "unchanged token");
        std::fs::remove_file(&path).unwrap();
        assert!(!await_rotation(&path, &used).await, "missing token");
        std::fs::write(&path, format!("akort-bridge:new:{HEX}")).unwrap();
        assert!(await_rotation(&path, &used).await, "rotated token");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bridge_auth_payload_is_the_frozen_handshake() {
        let credential = BridgeCredential::parse(&format!("akort-bridge:t:{HEX}")).unwrap();
        let payload: Value = serde_json::from_slice(&credential.bridge_auth_payload()).unwrap();
        assert_eq!(
            payload,
            serde_json::json!({"type": "bridge_auth", "token": format!("akort-bridge:t:{HEX}")})
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reverse_pump_authenticates_and_relays_both_directions() {
        // `$TMPDIR` can exceed the 108-byte `sun_path` limit; sockets need a short directory.
        let dir = PathBuf::from("/tmp").join(format!("akbh-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bridge.token"), format!("akort-bridge:t:{HEX}")).unwrap();
        let listener = tokio::net::UnixListener::bind(dir.join(BRIDGE_SOCKET_FILE)).unwrap();
        let client =
            IpcBrowserClient::new(&default_endpoint(&dir).unwrap(), dir.join("bridge.token"))
                .unwrap();
        let mut channel = client.open_reverse_channel().unwrap();
        let scenario = async {
            let (mut daemon, _) = listener.accept().await.unwrap();
            let auth = read_frame(&mut daemon).await.unwrap().unwrap();
            let auth: Value = serde_json::from_slice(&auth).unwrap();
            assert_eq!(auth["type"], "bridge_auth");
            assert_eq!(auth["token"], format!("akort-bridge:t:{HEX}"));
            let ok =
                serde_json::json!({"type": "bridge_auth_ok", "profile_id": "p", "token_id": "t"});
            daemon
                .write_all(&encode_message(&ok).unwrap())
                .await
                .unwrap();
            let invoke = serde_json::json!({"v": 1, "id": "r1", "type": "invoke"});
            daemon
                .write_all(&encode_message(&invoke).unwrap())
                .await
                .unwrap();
            assert_eq!(
                channel.incoming.recv().await.unwrap(),
                ReverseEvent::Frame(invoke)
            );
            let reply = serde_json::json!({"v": 1, "id": "r1", "type": "result", "outcome": "ok", "result": 1});
            channel.outgoing.send(reply.clone()).unwrap();
            let echoed = read_frame(&mut daemon).await.unwrap().unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&echoed).unwrap(), reply);
            drop(daemon);
            assert_eq!(channel.incoming.recv().await.unwrap(), ReverseEvent::Reset);
            drop(channel.outgoing);
            drop(channel.incoming);
            channel.pump.take().unwrap().await.unwrap();
        };
        tokio::time::timeout(Duration::from_secs(10), scenario)
            .await
            .expect("reverse pump scenario");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_daemon_reports_unavailable_without_tcp() {
        let dir = std::env::temp_dir().join(format!("akort-bh-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("bridge.token"), format!("akort-bridge:t:{HEX}")).unwrap();
        let client =
            IpcBrowserClient::new(&default_endpoint(&dir).unwrap(), dir.join("bridge.token"))
                .unwrap();
        assert!(!client.check_connected().await);
        let error = client.unbind_tab("b".into()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::DaemonUnavailable);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
