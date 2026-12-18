use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use parking_lot::RwLock;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use tonic::metadata::MetadataValue;
use tonic::transport::{Channel, Endpoint};
use zeroize::Zeroizing;

use crate::client::{
    AkortClient, ArtifactStream, Inbound, PairingInput, RemoteRoute, Rpc, for_each_unary_rpc,
};
use crate::mesh::{
    MeshLink, Mode2Pairing, connect_pairing, relay_tls, require_loopback, status_error,
};
use crate::pairing::{
    FinishSender, Joiner, PairingPath, PendingPair, pair_mode2, pair_mode2_start, pairing_status,
    qr_rendezvous, verify_host_pins,
};
use crate::sync::DeviceSigner;
use crate::v1::client_frame::Frame as ClientFrameKind;
use crate::{ClientError, v1};

const PROVED_OUTBOUND_CAPACITY: usize = 1024;
pub const DEFAULT_MAX_ARTIFACT_CHUNK_BYTES: usize = akort_proto::MAX_ARTIFACT_CHUNK_BYTES;
pub const DEFAULT_MAX_ARTIFACT_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const ARTIFACT_CHUNK_PROTO_OVERHEAD_BYTES: usize = 1024;

pub const ACTOR_HEADER: &str = "x-akort-actor";
pub const DEVICE_HEADER: &str = "x-akort-device";
pub const CREDENTIAL_HEADER: &str = "x-akort-credential";
pub const DEFAULT_OWNER_ACTOR: &str = "owner";
pub const DEFAULT_DESKTOP_DEVICE_ID: &str = "desktop-local";
pub const SESSION_TOKEN_FILE: &str = "session.token";
pub const UNIX_SOCKET_FILE: &str = "akortd.sock";

struct CredentialState {
    value: Zeroizing<String>,
    generation: u64,
}

/// Per-request gRPC authentication metadata attached to every unary and streaming RPC.
#[derive(Clone)]
pub struct GrpcAuth {
    pub actor: String,
    pub device_id: String,
    credential: Arc<RwLock<CredentialState>>,
    token_path: Option<PathBuf>,
}

impl fmt::Debug for GrpcAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrpcAuth")
            .field("actor", &self.actor)
            .field("device_id", &self.device_id)
            .field("credential", &"[REDACTED]")
            .field("token_path", &self.token_path)
            .finish()
    }
}

impl PartialEq for GrpcAuth {
    fn eq(&self, other: &Self) -> bool {
        if self.actor != other.actor
            || self.device_id != other.device_id
            || self.token_path != other.token_path
        {
            return false;
        }
        if Arc::ptr_eq(&self.credential, &other.credential) {
            return true;
        }
        let lhs = self.credential.read().value.clone();
        let rhs = other.credential.read().value.clone();
        lhs.as_str() == rhs.as_str()
    }
}

impl Eq for GrpcAuth {}

fn read_token_file(path: &Path) -> Result<Zeroizing<String>, ClientError> {
    let raw = Zeroizing::new(std::fs::read_to_string(path).map_err(|error| {
        ClientError::Unauthorized(format!(
            "cannot read token file {}: {error}",
            path.display()
        ))
    })?);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ClientError::Unauthorized(format!(
            "token file {} is empty",
            path.display()
        )));
    }
    Ok(Zeroizing::new(trimmed.to_owned()))
}

impl GrpcAuth {
    pub fn new(
        actor: impl Into<String>,
        device_id: impl Into<String>,
        credential: impl Into<String>,
    ) -> Self {
        Self {
            actor: actor.into(),
            device_id: device_id.into(),
            credential: Arc::new(RwLock::new(CredentialState {
                value: Zeroizing::new(credential.into()),
                generation: 0,
            })),
            token_path: None,
        }
    }

    pub fn owner(device_id: impl Into<String>, credential: impl Into<String>) -> Self {
        Self::new(DEFAULT_OWNER_ACTOR, device_id, credential)
    }

    pub fn from_token_file(
        path: &Path,
        actor: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        let credential = read_token_file(path)?;
        Ok(Self {
            actor: actor.into(),
            device_id: device_id.into(),
            credential: Arc::new(RwLock::new(CredentialState {
                value: credential,
                generation: 0,
            })),
            token_path: Some(path.to_path_buf()),
        })
    }

    pub fn from_state_dir(state_dir: &Path) -> Result<Self, ClientError> {
        Self::from_token_file(
            &state_dir.join(SESSION_TOKEN_FILE),
            DEFAULT_OWNER_ACTOR,
            DEFAULT_DESKTOP_DEVICE_ID,
        )
    }

    pub fn for_unix_socket(socket_path: &Path) -> Result<Self, ClientError> {
        let token_path = sibling_token_path(socket_path).ok_or_else(|| {
            ClientError::Unauthorized(format!(
                "cannot resolve sibling {SESSION_TOKEN_FILE} for {}",
                socket_path.display()
            ))
        })?;
        Self::from_token_file(&token_path, DEFAULT_OWNER_ACTOR, DEFAULT_DESKTOP_DEVICE_ID)
    }

    pub fn credential(&self) -> Zeroizing<String> {
        self.credential.read().value.clone()
    }

    pub fn token_path(&self) -> Option<&Path> {
        self.token_path.as_deref()
    }

    fn snapshot(&self) -> (Zeroizing<String>, u64) {
        let guard = self.credential.read();
        (guard.value.clone(), guard.generation)
    }

    fn generation(&self) -> u64 {
        self.credential.read().generation
    }

    pub fn reload_from_disk(&self) -> Result<bool, ClientError> {
        let Some(path) = self.token_path.as_deref() else {
            return Ok(false);
        };
        let fresh = read_token_file(path)?;
        let mut guard = self.credential.write();
        if guard.value.as_str() == fresh.as_str() {
            return Ok(false);
        }
        guard.value = fresh;
        guard.generation = guard.generation.saturating_add(1);
        Ok(true)
    }
}

pub fn sibling_token_path(socket_path: &Path) -> Option<PathBuf> {
    socket_path.parent().map(|dir| dir.join(SESSION_TOKEN_FILE))
}

/// The only tonic-aware type: forwards generated payloads unchanged, with no retries on mutation stubs.
#[derive(Clone, Debug)]
pub struct GrpcTransport {
    channel: Channel,
    endpoint: String,
    auth: Option<GrpcAuth>,
    mesh: Option<MeshLink>,
    device: Option<DeviceSigner>,
    routes: Arc<RwLock<Vec<RemoteRoute>>>,
    pairing_only: bool,
}

impl GrpcTransport {
    fn new(
        channel: Channel,
        endpoint: String,
        auth: Option<GrpcAuth>,
        mesh: Option<MeshLink>,
    ) -> Self {
        Self {
            channel,
            endpoint,
            auth,
            mesh,
            device: None,
            routes: Arc::default(),
            pairing_only: false,
        }
    }

    /// Lazily connecting transport: a down daemon surfaces per call as a transport error, never a fallback.
    pub fn lazy(endpoint: &str) -> Result<Self, ClientError> {
        Self::lazy_with_auth(endpoint, None)
    }

    pub fn lazy_with_auth(endpoint: &str, auth: Option<GrpcAuth>) -> Result<Self, ClientError> {
        if let Some(path) = unix_socket_path(endpoint)? {
            let channel = connect_unix_lazy(path)?;
            return Ok(Self::new(channel, endpoint.trim().to_owned(), auth, None));
        }
        if let Some(pipe) = named_pipe_name(endpoint)? {
            let channel = connect_named_pipe_lazy(pipe.clone())?;
            return Ok(Self::new(channel, pipe, auth, None));
        }
        let uri = plaintext_uri(endpoint)?;
        let channel = Endpoint::from_shared(uri.clone())
            .map_err(|error| ClientError::InvalidArgument(format!("{endpoint}: {error}")))?
            .connect_lazy();
        Ok(Self::new(channel, uri, auth, None))
    }

    /// Builds a transport and fails unless the endpoint accepts an HTTP/2 connection now.
    pub async fn connect(endpoint: &str) -> Result<Self, ClientError> {
        Self::connect_with_auth(endpoint, None).await
    }

    pub async fn connect_with_auth(
        endpoint: &str,
        auth: Option<GrpcAuth>,
    ) -> Result<Self, ClientError> {
        if let Some(path) = unix_socket_path(endpoint)? {
            let channel = connect_unix(path).await?;
            return Ok(Self::new(channel, endpoint.trim().to_owned(), auth, None));
        }
        if let Some(pipe) = named_pipe_name(endpoint)? {
            let channel = connect_named_pipe(pipe.clone()).await?;
            return Ok(Self::new(channel, pipe, auth, None));
        }
        let uri = plaintext_uri(endpoint)?;
        let channel = Endpoint::from_shared(uri.clone())
            .map_err(|error| ClientError::InvalidArgument(format!("{endpoint}: {error}")))?
            .connect()
            .await
            .map_err(|error| ClientError::Transport(format!("{uri}: {error}")))?;
        Ok(Self::new(channel, uri, auth, None))
    }

    pub(crate) fn from_channel(
        channel: Channel,
        endpoint: String,
        auth: Option<GrpcAuth>,
        mesh: MeshLink,
    ) -> Self {
        Self::new(channel, endpoint, auth, Some(mesh))
    }

    /// The dedicated S2 channel: a QR pins its SPKI, a typed code observes the leaf and binds it into the
    /// PAKE. It carries no auth metadata, serves `PairStart`/`PairFinish` only, and never leaves this module.
    async fn pairing_channel(
        authority: &str,
        input: &PairingInput,
        device: DeviceSigner,
    ) -> Result<Self, ClientError> {
        let authority = authority.trim();
        let expected_spki = match input {
            PairingInput::Qr(qr) => {
                let spki = <[u8; 32]>::try_from(qr.tls_spki_sha256.as_slice()).map_err(|_| {
                    ClientError::InvalidArgument("pairing QR carries no 32-byte TLS pin".into())
                })?;
                if qr_rendezvous(qr)?.is_some() && spki == [0; 32] {
                    return Err(ClientError::InvalidArgument(
                        "this QR has no direct listener; pair with GrpcTransport::pair_via_coordination"
                            .into(),
                    ));
                }
                Some(spki)
            }
            PairingInput::TypedCode { address, .. } => {
                if address.trim() != authority {
                    return Err(ClientError::InvalidArgument(
                        "typed pairing address differs from the dialed authority".into(),
                    ));
                }
                None
            }
        };
        let (channel, link) = connect_pairing(authority, expected_spki).await?;
        let mut transport = Self::new(channel, format!("grpcs://{authority}"), None, Some(link));
        transport.device = Some(device);
        transport.pairing_only = true;
        Ok(transport)
    }

    /// S2 Mode 2 pairing through the coordination relay named by a Mode 2 QR, or by a typed code whose
    /// `address` is the `https://` coordination URL. A one-shot convenience that enrols without a confirm
    /// step; UIs use [`Self::pair_via_coordination_start`]. Connect afterwards with [`Mode2Pairing::backend`].
    pub async fn pair_via_coordination(
        input: &PairingInput,
        device: &DeviceSigner,
    ) -> Result<Mode2Pairing, ClientError> {
        pair_mode2(input, device, None, now_ms).await
    }

    /// Mode 2 up to a verified `cB`; the user confirms [`PendingPair::context`] before `finish` enrols.
    pub async fn pair_via_coordination_start(
        input: &PairingInput,
        device: &DeviceSigner,
    ) -> Result<PendingPair, ClientError> {
        pair_mode2_start(input, device, None, now_ms).await
    }

    /// [`Self::pair_via_coordination`] against a self-hosted relay whose certificate chains to a private CA
    /// trusted by `tls`; both the rendezvous fetch and the tunnel use it, with ALPN set to HTTP/1.1.
    pub async fn pair_via_coordination_with_tls(
        input: &PairingInput,
        device: &DeviceSigner,
        tls: Arc<rustls::ClientConfig>,
    ) -> Result<Mode2Pairing, ClientError> {
        pair_mode2(input, device, Some(relay_tls(&tls)), now_ms).await
    }

    /// [`Self::pair_via_coordination_start`] with a private-CA `tls`, as in [`Self::pair_via_coordination_with_tls`].
    pub async fn pair_via_coordination_start_with_tls(
        input: &PairingInput,
        device: &DeviceSigner,
        tls: Arc<rustls::ClientConfig>,
    ) -> Result<PendingPair, ClientError> {
        pair_mode2_start(input, device, Some(relay_tls(&tls)), now_ms).await
    }

    /// Direct S2 to `authority` (`host:port`) up to a verified `cB`, over a dedicated pairing channel.
    /// UIs show [`PendingPair::context`] and call [`PendingPair::finish`] only on confirm; dropping the
    /// pending pair sends nothing, so a rejected offer never enrols the device.
    pub async fn pair_start_at(
        authority: &str,
        input: PairingInput,
        device: DeviceSigner,
    ) -> Result<PendingPair, ClientError> {
        Self::pairing_channel(authority, &input, device)
            .await?
            .pair_start(input)
            .await
    }

    async fn pair_start(&self, input: PairingInput) -> Result<PendingPair, ClientError> {
        let (Some(link), Some(device), true) = (&self.mesh, &self.device, self.pairing_only) else {
            return Err(ClientError::InvalidArgument(
                "pairing runs only on a dedicated pairing channel".into(),
            ));
        };
        let (link, device) = (link.clone(), device.clone());
        let (joiner, start_request) = Joiner::start(&input)?;
        let before = link.connection();
        let started = self
            .call(true, start_request, |channel, request| async move {
                v1::environment_service_client::EnvironmentServiceClient::new(channel)
                    .pair_start(request)
                    .await
            })
            .await?;
        let seen = link
            .connection()
            .filter(|seen| Some(*seen) == before)
            .ok_or_else(|| {
                ClientError::Unauthorized("pairing channel changed during PairStart".into())
            })?;
        let started =
            joiner.finish_start(&started, PairingPath::Direct(seen), &device, now_ms())?;
        let this = self.clone();
        let send: FinishSender = Box::new(move |request| {
            let (this, link) = (this.clone(), link.clone());
            Box::pin(async move {
                let finished = this
                    .call(true, request, |channel, request| async move {
                        v1::environment_service_client::EnvironmentServiceClient::new(channel)
                            .pair_finish(request)
                            .await
                    })
                    .await?;
                if link.connection() != Some(seen) {
                    return Err(ClientError::Unauthorized(
                        "pairing channel changed during PairFinish".into(),
                    ));
                }
                Ok(finished)
            })
        });
        Ok(PendingPair::new(started, device, send, now_ms))
    }

    /// Fetches the host's signed pins over this connection and installs a newer rotation record (S1).
    /// Bounded like recovery, so a pinned host that completes TLS but never answers cannot stall a connect.
    pub(crate) async fn refresh_host_pins(&self) -> Result<Option<v1::HostPins>, ClientError> {
        tokio::time::timeout(
            crate::mesh::RECOVERY_TIMEOUT,
            self.get_host_pins_rpc(v1::GetHostPinsRequest::default()),
        )
        .await
        .map_err(|_| ClientError::Transport("host did not answer GetHostPins in time".into()))?
        .map(|response| response.pins)
    }

    /// Channel binding and SPKI rollover state of a `GrpcTls`/`Coord` connection.
    pub fn mesh(&self) -> Option<&MeshLink> {
        self.mesh.as_ref()
    }

    /// The device identity this transport signs read proofs and pairing joins with.
    pub fn with_device(mut self, device: DeviceSigner) -> Self {
        self.device = Some(device);
        self
    }

    /// The operator's route order for `env_id`, exactly as `set_remote_route` stored it.
    pub fn remote_route(&self, env_id: &str) -> Option<RemoteRoute> {
        self.routes
            .read()
            .iter()
            .find(|r| r.env_id == env_id)
            .cloned()
    }

    pub fn with_auth(mut self, auth: GrpcAuth) -> Self {
        self.auth = Some(auth);
        self
    }

    pub fn with_auth_parts(
        mut self,
        actor: impl Into<String>,
        device_id: impl Into<String>,
        credential: impl Into<String>,
    ) -> Self {
        self.auth = Some(GrpcAuth::new(actor, device_id, credential));
        self
    }

    pub fn with_token_file(
        mut self,
        path: &Path,
        actor: impl Into<String>,
        device_id: impl Into<String>,
    ) -> Result<Self, ClientError> {
        self.auth = Some(GrpcAuth::from_token_file(path, actor, device_id)?);
        Ok(self)
    }

    pub fn auth(&self) -> Option<&GrpcAuth> {
        self.auth.as_ref()
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

pub fn unix_socket_path(endpoint: &str) -> Result<Option<PathBuf>, ClientError> {
    let trimmed = endpoint.trim();
    let Some(raw) = trimmed.strip_prefix("unix://") else {
        return Ok(None);
    };
    if raw.is_empty() || raw.starts_with('@') || raw.contains('\0') {
        return Err(ClientError::InvalidArgument(format!(
            "invalid unix socket endpoint: {endpoint}"
        )));
    }
    Ok(Some(PathBuf::from(raw)))
}

#[cfg(unix)]
fn connect_unix_lazy(socket_path: PathBuf) -> Result<Channel, ClientError> {
    let endpoint = Endpoint::try_from("http://[::]:50051")
        .map_err(|error| ClientError::InvalidArgument(format!("unix endpoint: {error}")))?;
    Ok(endpoint.connect_with_connector_lazy(tower::service_fn(
        move |_uri: tonic::transport::Uri| {
            let path = socket_path.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        },
    )))
}

#[cfg(not(unix))]
fn connect_unix_lazy(_socket_path: PathBuf) -> Result<Channel, ClientError> {
    Err(ClientError::InvalidArgument(
        "unix domain sockets are only supported on unix targets".into(),
    ))
}

#[cfg(unix)]
async fn connect_unix(socket_path: PathBuf) -> Result<Channel, ClientError> {
    let display = socket_path.display().to_string();
    let endpoint = Endpoint::try_from("http://[::]:50051")
        .map_err(|error| ClientError::InvalidArgument(format!("unix endpoint: {error}")))?;
    endpoint
        .connect_with_connector(tower::service_fn(move |_uri: tonic::transport::Uri| {
            let path = socket_path.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(path).await?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }))
        .await
        .map_err(|error| ClientError::Transport(format!("unix://{display}: {error}")))
}

#[cfg(not(unix))]
async fn connect_unix(_socket_path: PathBuf) -> Result<Channel, ClientError> {
    Err(ClientError::InvalidArgument(
        "unix domain sockets are only supported on unix targets".into(),
    ))
}

const LOCAL_PIPE_PREFIX: &str = r"\\.\pipe\";
const MAX_PIPE_NAME_LEN: usize = 256;

/// Parses `npipe://<name>`, `pipe://<name>` or `\\.\pipe\<name>` into `\\.\pipe\<name>`; `None` for other schemes.
/// Fails closed on remote (`\\host\pipe\…`) or malformed names.
pub(crate) fn named_pipe_name(endpoint: &str) -> Result<Option<String>, ClientError> {
    let trimmed = endpoint.trim();
    let invalid =
        || ClientError::InvalidArgument(format!("invalid named pipe endpoint: {trimmed}"));
    let raw = if let Some(rest) = strip_prefix_ascii_ci(trimmed, "npipe://")
        .or_else(|| strip_prefix_ascii_ci(trimmed, "pipe://"))
    {
        match local_pipe_suffix(rest) {
            Some(suffix) => suffix,
            None if rest.starts_with(r"\\") || rest.starts_with("//") => return Err(invalid()),
            None => rest.strip_prefix('/').unwrap_or(rest),
        }
    } else if trimmed.starts_with(r"\\") {
        local_pipe_suffix(trimmed).ok_or_else(invalid)?
    } else {
        return Ok(None);
    };
    let valid = !raw.is_empty()
        && !raw.contains("..")
        && !raw
            .chars()
            .any(|c| c == '\\' || c == '/' || c.is_control() || c.is_whitespace())
        && LOCAL_PIPE_PREFIX.len() + raw.len() <= MAX_PIPE_NAME_LEN;
    if !valid {
        return Err(invalid());
    }
    if let Some(sid) = strip_prefix_ascii_ci(raw, "akortd-") {
        validate_windows_sid(sid).map_err(|_| invalid())?;
    }
    Ok(Some(format!("{LOCAL_PIPE_PREFIX}{raw}")))
}

fn local_pipe_suffix(name: &str) -> Option<&str> {
    strip_prefix_ascii_ci(name, LOCAL_PIPE_PREFIX)
        .or_else(|| strip_prefix_ascii_ci(name, "//./pipe/"))
}

fn strip_prefix_ascii_ci<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

/// MS-DTYP §2.4.2.1 SID `S-1-<authority>-<sub>{1,15}`: authority is a canonical `u32` or `0x` + 12 hex digits >= 2^32.
pub fn validate_windows_sid(sid: &str) -> Result<&str, ClientError> {
    fn canonical_u32(part: &str) -> bool {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'))
            && part.parse::<u32>().is_ok()
    }
    let valid = sid.strip_prefix("S-1-").is_some_and(|rest| {
        let mut parts = rest.split('-');
        let authority = parts.next().unwrap_or_default();
        let authority_ok = match authority.strip_prefix("0x") {
            Some(hex) => {
                hex.len() == 12
                    && hex.bytes().all(|b| b.is_ascii_hexdigit())
                    && u64::from_str_radix(hex, 16).is_ok_and(|value| value > u64::from(u32::MAX))
            }
            None => canonical_u32(authority),
        };
        let subs: Vec<&str> = parts.collect();
        authority_ok && (1..=15).contains(&subs.len()) && subs.iter().all(|sub| canonical_u32(sub))
    });
    if valid {
        Ok(sid)
    } else {
        Err(ClientError::InvalidArgument(format!(
            "invalid Windows SID: {sid}"
        )))
    }
}

/// The per-user daemon pipe `\\.\pipe\akortd-<SID>` for a string SID such as `S-1-5-21-…`.
pub fn windows_pipe_name_for_sid(sid: &str) -> Result<String, ClientError> {
    Ok(format!(
        r"{LOCAL_PIPE_PREFIX}akortd-{}",
        validate_windows_sid(sid)?
    ))
}

/// Owner credentials only ever go to the current user's pipe: an `akortd-<SID>` name must name `current_sid`.
#[cfg(any(windows, test))]
fn check_pipe_names_current_user(pipe_name: &str, current_sid: &str) -> Result<(), ClientError> {
    let Some(name) = strip_prefix_ascii_ci(pipe_name, LOCAL_PIPE_PREFIX) else {
        return Err(ClientError::InvalidArgument(format!(
            "invalid named pipe endpoint: {pipe_name}"
        )));
    };
    if let Some(sid) = strip_prefix_ascii_ci(name, "akortd-") {
        validate_windows_sid(sid)?;
        if sid != current_sid {
            return Err(ClientError::InvalidArgument(format!(
                "named pipe {pipe_name} belongs to {sid}, not the current user {current_sid}"
            )));
        }
    }
    Ok(())
}

/// The current user's daemon pipe, from the process token's user SID.
#[cfg(windows)]
pub fn default_named_pipe_name() -> Result<String, ClientError> {
    windows_pipe_name_for_sid(&current_user_sid()?)
}

#[cfg(windows)]
fn current_user_sid() -> Result<String, ClientError> {
    win32::current_user_sid().map_err(|error| ClientError::Transport(error.to_string()))
}

/// The only unsafe in akort-client: minimal Win32 token, SID and pipe-server queries with no safe std equivalent.
#[cfg(windows)]
mod win32 {
    use std::io;

    use tokio::net::windows::named_pipe::NamedPipeClient;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: `self.0` came from a successful open call and is closed only here.
            unsafe { CloseHandle(self.0) };
        }
    }

    struct LocalString(*mut u16);

    impl Drop for LocalString {
        #[allow(unsafe_code)]
        fn drop(&mut self) {
            // SAFETY: `self.0` was allocated by `ConvertSidToStringSidW` and is freed only here.
            unsafe { LocalFree(self.0.cast()) };
        }
    }

    fn failed(call: &str) -> io::Error {
        let error = io::Error::last_os_error();
        io::Error::new(error.kind(), format!("{call}: {error}"))
    }

    pub(super) fn current_user_sid() -> io::Result<String> {
        token_user_sid(&current_process_token()?)
    }

    /// Rejects the pipe unless the process serving it runs as `expected_sid`.
    pub(super) fn verify_pipe_server_owner(
        client: &NamedPipeClient,
        expected_sid: &str,
    ) -> io::Result<()> {
        let owner = pipe_server_pid(client)
            .and_then(|pid| token_user_sid(&process_token(pid)?))
            .map_err(|error| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("cannot verify the named pipe server owner: {error}"),
                )
            })?;
        if owner != expected_sid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("named pipe server runs as {owner}, expected {expected_sid}"),
            ));
        }
        Ok(())
    }

    #[allow(unsafe_code)]
    fn pipe_server_pid(client: &NamedPipeClient) -> io::Result<u32> {
        use std::os::windows::io::AsRawHandle;
        let mut pid = 0u32;
        // SAFETY: the handle is a live pipe client handle borrowed for this call; `pid` is a valid out pointer.
        if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut pid) } == 0 {
            return Err(failed("GetNamedPipeServerProcessId"));
        }
        Ok(pid)
    }

    #[allow(unsafe_code)]
    fn current_process_token() -> io::Result<HandleGuard> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `token` is a valid out pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(failed("OpenProcessToken"));
        }
        Ok(HandleGuard(token))
    }

    #[allow(unsafe_code)]
    fn process_token(pid: u32) -> io::Result<HandleGuard> {
        // SAFETY: plain Win32 call; a null return is checked below.
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return Err(failed("OpenProcess"));
        }
        let process = HandleGuard(process);
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: `process` is a live process handle; `token` is a valid out pointer.
        if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut token) } == 0 {
            return Err(failed("OpenProcessToken"));
        }
        Ok(HandleGuard(token))
    }

    #[allow(unsafe_code)]
    fn token_user_sid(token: &HandleGuard) -> io::Result<String> {
        let mut needed = 0u32;
        // SAFETY: a null buffer of length 0 only queries the required size into `needed`.
        unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
        if needed == 0 {
            return Err(failed("GetTokenInformation"));
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(size_of::<u64>())];
        // SAFETY: `buffer` is 8-byte aligned and at least `needed` bytes long.
        if unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        } == 0
        {
            return Err(failed("GetTokenInformation"));
        }
        // SAFETY: the call succeeded, so `buffer` starts with an initialized `TOKEN_USER` whose SID points into it.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        let mut wide: *mut u16 = std::ptr::null_mut();
        // SAFETY: `sid` is valid while `buffer` lives; `wide` is a valid out pointer.
        if unsafe { ConvertSidToStringSidW(sid, &mut wide) } == 0 {
            return Err(failed("ConvertSidToStringSidW"));
        }
        let wide = LocalString(wide);
        // SAFETY: `ConvertSidToStringSidW` returns a NUL-terminated UTF-16 string.
        let len = (0..)
            .take_while(|&i| unsafe { *wide.0.add(i) } != 0)
            .count();
        // SAFETY: `len` code units before the terminator are initialized.
        let units = unsafe { std::slice::from_raw_parts(wide.0, len) };
        String::from_utf16(units).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "ConvertSidToStringSidW: non-UTF-16 SID",
            )
        })
    }
}

#[cfg(windows)]
async fn open_named_pipe(
    name: &str,
) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    const BUSY_RETRIES: u32 = 20;
    let mut retries = 0;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY) && retries < BUSY_RETRIES =>
            {
                retries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            result => return result,
        }
    }
}

/// Every dial and reconnect verifies the pipe server runs as the current user before tonic sends credentials.
#[cfg(windows)]
fn named_pipe_connector(
    pipe_name: String,
) -> Result<
    impl tower::Service<
        tonic::transport::Uri,
        Response = hyper_util::rt::TokioIo<tokio::net::windows::named_pipe::NamedPipeClient>,
        Error = std::io::Error,
        Future = impl Future<
            Output = std::io::Result<
                hyper_util::rt::TokioIo<tokio::net::windows::named_pipe::NamedPipeClient>,
            >,
        > + Send,
    > + Clone,
    ClientError,
> {
    let expected_sid = current_user_sid()?;
    check_pipe_names_current_user(&pipe_name, &expected_sid)?;
    Ok(tower::service_fn(move |_uri: tonic::transport::Uri| {
        let name = pipe_name.clone();
        let expected_sid = expected_sid.clone();
        async move {
            let client = open_named_pipe(&name).await?;
            win32::verify_pipe_server_owner(&client, &expected_sid)?;
            Ok(hyper_util::rt::TokioIo::new(client))
        }
    }))
}

#[cfg(windows)]
fn connect_named_pipe_lazy(pipe_name: String) -> Result<Channel, ClientError> {
    let endpoint = Endpoint::try_from("http://[::]:50051")
        .map_err(|error| ClientError::InvalidArgument(format!("named pipe endpoint: {error}")))?;
    Ok(endpoint.connect_with_connector_lazy(named_pipe_connector(pipe_name)?))
}

#[cfg(windows)]
async fn connect_named_pipe(pipe_name: String) -> Result<Channel, ClientError> {
    let display = pipe_name.clone();
    let endpoint = Endpoint::try_from("http://[::]:50051")
        .map_err(|error| ClientError::InvalidArgument(format!("named pipe endpoint: {error}")))?;
    endpoint
        .connect_with_connector(named_pipe_connector(pipe_name)?)
        .await
        .map_err(|error| ClientError::Transport(format!("{display}: {error}")))
}

#[cfg(not(windows))]
fn connect_named_pipe_lazy(_pipe_name: String) -> Result<Channel, ClientError> {
    Err(ClientError::InvalidArgument(
        "Windows named pipes are only supported on Windows".into(),
    ))
}

#[cfg(not(windows))]
async fn connect_named_pipe(_pipe_name: String) -> Result<Channel, ClientError> {
    Err(ClientError::InvalidArgument(
        "Windows named pipes are only supported on Windows".into(),
    ))
}

fn attach_auth<T>(
    auth: Option<&GrpcAuth>,
    payload: T,
) -> Result<(tonic::Request<T>, u64), ClientError> {
    let mut request = tonic::Request::new(payload);
    let mut generation = 0u64;
    if let Some(auth) = auth {
        let (credential, cred_gen) = auth.snapshot();
        generation = cred_gen;
        for (name, value) in [
            (ACTOR_HEADER, auth.actor.as_str()),
            (DEVICE_HEADER, auth.device_id.as_str()),
        ] {
            if value.is_empty() {
                continue;
            }
            let parsed = MetadataValue::try_from(value)
                .map_err(|error| ClientError::InvalidArgument(format!("{name}: {error}")))?;
            request.metadata_mut().insert(name, parsed);
        }
        if !credential.is_empty() {
            let mut parsed = MetadataValue::try_from(credential.as_str()).map_err(|error| {
                ClientError::InvalidArgument(format!("{CREDENTIAL_HEADER}: {error}"))
            })?;
            parsed.set_sensitive(true);
            request.metadata_mut().insert(CREDENTIAL_HEADER, parsed);
        }
    }
    Ok((request, generation))
}

fn now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
}

/// Where direct pairing dials, or `None` for Mode 2: a typed code names its host (or an `https://`
/// relay); a QR with a direct listener pairs with the host this transport already dials.
fn direct_authority(input: &PairingInput, own: Option<&str>) -> Option<String> {
    match input {
        PairingInput::TypedCode { address, .. } => {
            let address = address.trim();
            (!address.starts_with("https://")).then(|| address.to_owned())
        }
        PairingInput::Qr(qr) => own
            .filter(|_| qr.tls_spki_sha256.iter().any(|b| *b != 0))
            .map(str::to_owned),
    }
}

fn pairing_only_refusal() -> ClientError {
    ClientError::InvalidArgument("a pairing channel serves only PairStart and PairFinish".into())
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn artifact_protocol_error(message: impl Into<String>) -> ClientError {
    ClientError::IncompatibleProtocol(message.into())
}

fn validate_artifact_chunk(
    chunk: v1::ArtifactChunk,
    expected_sha256: &str,
    max_chunk_bytes: usize,
    max_total_bytes: u64,
    state: &mut ArtifactStreamState,
) -> Result<v1::ArtifactChunk, ClientError> {
    if state.final_seen {
        return Err(artifact_protocol_error(
            "artifact chunk arrived after final_chunk",
        ));
    }
    akort_proto::validate_sha256("chunk.sha256", &chunk.sha256)
        .map_err(|error| artifact_protocol_error(format!("invalid chunk sha256: {error}")))?;
    if !expected_sha256.is_empty() && chunk.sha256 != expected_sha256 {
        return Err(artifact_protocol_error(
            "artifact chunk sha256 differs from expected_sha256",
        ));
    }
    if state
        .sha256
        .as_deref()
        .is_some_and(|sha| sha != chunk.sha256)
    {
        return Err(artifact_protocol_error(
            "artifact chunk sha256 changed mid-stream",
        ));
    }
    if chunk.data.len() > max_chunk_bytes {
        return Err(artifact_protocol_error(format!(
            "artifact chunk of {} bytes exceeds cap {max_chunk_bytes}",
            chunk.data.len()
        )));
    }
    if chunk.total_bytes > max_total_bytes {
        return Err(artifact_protocol_error(format!(
            "artifact total_bytes {} exceeds cap {max_total_bytes}",
            chunk.total_bytes
        )));
    }
    if state
        .total_bytes
        .is_some_and(|total| total != chunk.total_bytes)
    {
        return Err(artifact_protocol_error(
            "artifact total_bytes changed mid-stream",
        ));
    }
    if chunk.offset != state.expected_offset {
        return Err(artifact_protocol_error(format!(
            "artifact chunk offset {} is not contiguous at {}",
            chunk.offset, state.expected_offset
        )));
    }
    if !chunk.final_chunk && chunk.data.is_empty() {
        return Err(artifact_protocol_error("empty non-final artifact chunk"));
    }
    let data_len = chunk.data.len() as u64;
    state.received_bytes = state
        .received_bytes
        .checked_add(data_len)
        .ok_or_else(|| artifact_protocol_error("artifact received byte overflow"))?;
    if state.received_bytes > max_total_bytes {
        return Err(artifact_protocol_error(format!(
            "artifact stream received {} bytes, over cap {max_total_bytes}",
            state.received_bytes
        )));
    }
    let end = chunk
        .offset
        .checked_add(data_len)
        .ok_or_else(|| artifact_protocol_error("artifact chunk offset overflow"))?;
    if (chunk.total_bytes > 0 || data_len > 0) && end > chunk.total_bytes {
        return Err(artifact_protocol_error(format!(
            "artifact chunk ends at {end} beyond total_bytes {}",
            chunk.total_bytes
        )));
    }
    if chunk.final_chunk {
        if end != chunk.total_bytes {
            return Err(artifact_protocol_error(format!(
                "final artifact chunk ended at {end}, declared total_bytes {}",
                chunk.total_bytes
            )));
        }
        state.final_seen = true;
    }
    state.expected_offset = end;
    state.total_bytes = Some(chunk.total_bytes);
    state.sha256 = Some(chunk.sha256.clone());
    Ok(chunk)
}

struct ArtifactStreamState {
    expected_offset: u64,
    total_bytes: Option<u64>,
    sha256: Option<String>,
    received_bytes: u64,
    final_seen: bool,
}

const SHA256_INITIAL_STATE: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

struct Sha256Hasher {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256Hasher {
    fn new() -> Self {
        Self {
            state: SHA256_INITIAL_STATE,
            buffer: [0; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                Self::compress(&mut self.state, &block);
                self.buffer_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0; 64];
            block.copy_from_slice(&data[..64]);
            Self::compress(&mut self.state, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        while self.buffer_len != 56 {
            self.update(&[0]);
        }
        self.update(&bit_len.to_be_bytes());
        let mut digest = [0; 32];
        for (i, word) in self.state.iter().enumerate() {
            digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let base = i * 4;
            *slot = u32::from_be_bytes([
                block[base],
                block[base + 1],
                block[base + 2],
                block[base + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }
}

struct VerifiedArtifactStream {
    inner: Option<tonic::Streaming<v1::ArtifactChunk>>,
    expected_sha256: String,
    max_chunk_bytes: usize,
    max_total_bytes: u64,
    state: ArtifactStreamState,
    hasher: Sha256Hasher,
    pending_final: Option<v1::ArtifactChunk>,
    terminated: bool,
}

impl VerifiedArtifactStream {
    fn terminate(&mut self) {
        self.terminated = true;
        self.inner = None;
        self.pending_final = None;
    }
}

impl Stream for VerifiedArtifactStream {
    type Item = Result<v1::ArtifactChunk, ClientError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.terminated {
            return Poll::Ready(None);
        }
        loop {
            if let Some(final_chunk) = self.pending_final.take() {
                let Some(inner) = self.inner.as_mut() else {
                    self.terminate();
                    return Poll::Ready(None);
                };
                match Pin::new(inner).poll_next(cx) {
                    Poll::Pending => {
                        self.pending_final = Some(final_chunk);
                        return Poll::Pending;
                    }
                    Poll::Ready(Some(Ok(_))) => {
                        self.terminate();
                        return Poll::Ready(Some(Err(artifact_protocol_error(
                            "artifact chunk arrived after final_chunk",
                        ))));
                    }
                    Poll::Ready(Some(Err(status))) => {
                        self.terminate();
                        return Poll::Ready(Some(Err(status_error(status))));
                    }
                    Poll::Ready(None) => {
                        self.terminate();
                        let hasher = std::mem::replace(&mut self.hasher, Sha256Hasher::new());
                        let actual = hex_lower(&hasher.finalize());
                        if actual != final_chunk.sha256
                            || (!self.expected_sha256.is_empty() && actual != self.expected_sha256)
                        {
                            return Poll::Ready(Some(Err(artifact_protocol_error(format!(
                                "artifact sha256 mismatch: declared {}, computed {actual}",
                                final_chunk.sha256
                            )))));
                        }
                        return Poll::Ready(Some(Ok(final_chunk)));
                    }
                }
            }
            let Some(inner) = self.inner.as_mut() else {
                self.terminate();
                return Poll::Ready(None);
            };
            match Pin::new(inner).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    let final_seen = self.state.final_seen;
                    self.terminate();
                    if !final_seen {
                        return Poll::Ready(Some(Err(ClientError::Transport(
                            "artifact stream ended before final_chunk".into(),
                        ))));
                    }
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(Err(status))) => {
                    self.terminate();
                    return Poll::Ready(Some(Err(status_error(status))));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    let expected_sha256 = self.expected_sha256.clone();
                    let verified = validate_artifact_chunk(
                        chunk,
                        &expected_sha256,
                        self.max_chunk_bytes,
                        self.max_total_bytes,
                        &mut self.state,
                    );
                    match verified {
                        Ok(chunk) => {
                            self.hasher.update(&chunk.data);
                            if chunk.final_chunk {
                                self.pending_final = Some(chunk);
                                continue;
                            }
                            return Poll::Ready(Some(Ok(chunk)));
                        }
                        Err(error) => {
                            self.terminate();
                            return Poll::Ready(Some(Err(error)));
                        }
                    }
                }
            }
        }
    }
}

pub(crate) type ChallengeIssuer =
    Arc<dyn Fn(v1::IssueReadChallengeRequest) -> Rpc<v1::IssueReadChallengeResponse> + Send + Sync>;

/// Proves every (re)subscribe on its way out, each on its own fresh proof bound to this stream's connection:
/// a peer subscribe gets a fresh destination challenge plus both proofs; a subscribe to the home host gets
/// its one `read_proof` over the link binding (none on a local transport, which has no link). A proof is
/// only signed while the link still holds `stream_generation`, the connection this stream rides on; a
/// reconnect in between (also across the challenge round trip) ends the stream instead of proving it on the
/// wrong channel. A proving failure ends the outbound half and surfaces on the returned error stream.
pub(crate) fn prove_outbound(
    signer: DeviceSigner,
    link: Option<MeshLink>,
    stream_generation: Option<u64>,
    issue: ChallengeIssuer,
    mut outbound: ReceiverStream<v1::ClientFrame>,
) -> (
    ReceiverStream<v1::ClientFrame>,
    ReceiverStream<Result<v1::ServerFrame, ClientError>>,
) {
    let (proved_tx, proved_rx) = mpsc::channel(PROVED_OUTBOUND_CAPACITY);
    let (error_tx, error_rx) = mpsc::channel(1);
    tokio::spawn(async move {
        while let Some(mut frame) = outbound.next().await {
            if let Some(ClientFrameKind::Subscribe(request)) = frame.frame.as_mut() {
                let proved =
                    prove_subscribe_on(&signer, link.as_ref(), stream_generation, &issue, request)
                        .await;
                if let Err(error) = proved {
                    let _ = error_tx.send(Err(error)).await;
                    return;
                }
            }
            if proved_tx.send(frame).await.is_err() {
                return;
            }
        }
    });
    (
        ReceiverStream::new(proved_rx),
        ReceiverStream::new(error_rx),
    )
}

fn stale_connection() -> ClientError {
    ClientError::Transport(
        "the connection changed under this stream; resubscribe on a new one".into(),
    )
}

async fn prove_subscribe_on(
    signer: &DeviceSigner,
    link: Option<&MeshLink>,
    stream_generation: Option<u64>,
    issue: &ChallengeIssuer,
    request: &mut v1::SubscribeRequest,
) -> Result<(), ClientError> {
    let destination = signer.remote_destination(request).map(str::to_owned);
    let Some(link) = link else {
        return match destination {
            Some(_) => Err(ClientError::Transport("no channel binding yet".into())),
            None => Ok(()),
        };
    };
    let (generation, connection) = link
        .current()
        .ok_or_else(|| ClientError::Transport("no channel binding yet".into()))?;
    if stream_generation.is_some_and(|expected| expected != generation) {
        return Err(stale_connection());
    }
    let Some(destination) = destination else {
        return signer.prove_home_subscribe(request, connection.binding, now_ms());
    };
    let challenge = issue(v1::IssueReadChallengeRequest {
        device_id: signer.device_id().to_owned(),
        destination_env_id: destination,
    })
    .await?
    .challenge
    .ok_or_else(|| ClientError::IncompatibleProtocol("empty read challenge".into()))?;
    if link.current().map(|(current, _)| current) != Some(generation) {
        return Err(stale_connection());
    }
    signer.prove_subscribe(request, &challenge, connection.binding, now_ms())
}

impl GrpcTransport {
    /// One authenticated unary call on a generated stub; pairing channels may only make pairing calls.
    fn call<Req, Resp, Fut>(
        &self,
        pairing_call: bool,
        request: Req,
        call: impl FnOnce(Channel, tonic::Request<Req>) -> Fut + Send + 'static,
    ) -> Rpc<Resp>
    where
        Req: Send + 'static,
        Resp: Send + 'static,
        Fut: Future<Output = Result<tonic::Response<Resp>, tonic::Status>> + Send + 'static,
    {
        let map_status = if pairing_call {
            pairing_status
        } else {
            status_error
        };
        let refused = self.pairing_only && !pairing_call;
        let (channel, auth) = (self.channel.clone(), self.auth.clone());
        Box::pin(async move {
            if refused {
                return Err(pairing_only_refusal());
            }
            let (request, _) = attach_auth(auth.as_ref(), request)?;
            call(channel, request)
                .await
                .map(tonic::Response::into_inner)
                .map_err(map_status)
        })
    }

    fn create_pairing_offer_rpc(
        &self,
        request: v1::CreatePairingOfferRequest,
    ) -> Rpc<v1::CreatePairingOfferResponse> {
        self.call(false, request, |channel, request| async move {
            v1::environment_service_client::EnvironmentServiceClient::new(channel)
                .create_pairing_offer(request)
                .await
        })
    }

    fn issue_read_challenge_rpc(
        &self,
        request: v1::IssueReadChallengeRequest,
    ) -> Rpc<v1::IssueReadChallengeResponse> {
        self.call(false, request, |channel, request| async move {
            v1::environment_service_client::EnvironmentServiceClient::new(channel)
                .issue_read_challenge(request)
                .await
        })
    }

    fn forward_signed_command_rpc(
        &self,
        envelope: v1::ForwardedCommandEnvelope,
    ) -> Rpc<v1::Receipt> {
        self.call(false, envelope, |channel, request| async move {
            v1::peer_mesh_service_client::PeerMeshServiceClient::new(channel)
                .forward_signed_command(request)
                .await
        })
    }

    /// Fetches the host's signed pins, verifies them against the pinned origin, and installs a newer
    /// SPKI rotation record into the link's policy. Unpinned channels refuse: nothing would verify them.
    fn get_host_pins_rpc(&self, request: v1::GetHostPinsRequest) -> Rpc<v1::GetHostPinsResponse> {
        if self.pairing_only {
            return Box::pin(async { Err(pairing_only_refusal()) });
        }
        let pinned = self
            .mesh
            .as_ref()
            .and_then(|link| Some((link.origin()?.clone(), link.clone())));
        let fetch = self.call(false, request, |channel, request| async move {
            v1::environment_service_client::EnvironmentServiceClient::new(channel)
                .get_host_pins(request)
                .await
        });
        Box::pin(async move {
            let (origin, link) = pinned.ok_or_else(|| {
                ClientError::InvalidArgument("host pins need a paired TLS connection".into())
            })?;
            let response = fetch.await?;
            let pins = response
                .pins
                .as_ref()
                .ok_or_else(|| ClientError::IncompatibleProtocol("empty host pins".into()))?;
            let verified = verify_host_pins(pins, &origin.ed25519_pub, &origin.env_id)?;
            link.install_rotation(&verified.rotation_record, &verified.rotation_signature)?;
            Ok(response)
        })
    }

    /// Joiner side of S2 over this dedicated pairing channel. Mode 2 (rendezvous, session `path_binding`)
    /// is not here: `Joiner::finish_start` takes any channel's binding, so it extends at this seam.
    /// The one-shot seam method enrols without showing the origin's context; interactive UIs use
    /// [`Self::pair_start_at`] or [`Self::pair_via_coordination_start`] and confirm before `finish`.
    /// Direct pairing dials this transport's own authority (or a typed code's host); Mode 2 inputs use the relay.
    fn pair_with_offer_rpc(&self, input: PairingInput) -> Rpc<v1::PairingResult> {
        let device = self.device.clone();
        let own = self.endpoint.strip_prefix("grpcs://").map(str::to_owned);
        Box::pin(async move {
            let device = device.ok_or_else(|| {
                ClientError::InvalidArgument(
                    "pairing needs the device identity (with_device)".into(),
                )
            })?;
            let mut pending = match direct_authority(&input, own.as_deref()) {
                Some(authority) => Self::pair_start_at(&authority, input, device).await?,
                None => pair_mode2_start(&input, &device, None, now_ms).await?,
            };
            pending.finish().await
        })
    }

    /// Authenticated server-streaming fetch with strict per-chunk and cumulative byte caps; fails closed.
    pub fn fetch_artifact_with_limits(
        &self,
        request: v1::FetchArtifactRequest,
        max_chunk_bytes: usize,
        max_total_bytes: u64,
    ) -> Rpc<ArtifactStream> {
        if request.offset > 0 {
            return Box::pin(async {
                Err(ClientError::InvalidArgument(
                    "resumed FetchArtifact (offset > 0) requires retained prefix; use fetch_artifact_resumed_with_limits"
                        .into(),
                ))
            });
        }
        self.fetch_artifact_stream_impl(request, &[], max_chunk_bytes, max_total_bytes)
    }

    /// Resumed fetch under caps: verifies the retained prefix plus streamed tail against the full digest.
    pub fn fetch_artifact_resumed_with_limits(
        &self,
        request: v1::FetchArtifactRequest,
        retained_prefix: &[u8],
        max_chunk_bytes: usize,
        max_total_bytes: u64,
    ) -> Rpc<ArtifactStream> {
        if retained_prefix.len() as u64 != request.offset {
            let prefix_len = retained_prefix.len();
            let offset = request.offset;
            return Box::pin(async move {
                Err(ClientError::InvalidArgument(format!(
                    "retained prefix length {prefix_len} does not match request offset {offset}",
                )))
            });
        }
        if request.offset > max_total_bytes {
            let offset = request.offset;
            return Box::pin(async move {
                Err(ClientError::InvalidArgument(format!(
                    "resumed offset {offset} exceeds cap {max_total_bytes}",
                )))
            });
        }
        self.fetch_artifact_stream_impl(request, retained_prefix, max_chunk_bytes, max_total_bytes)
    }

    fn fetch_artifact_stream_impl(
        &self,
        request: v1::FetchArtifactRequest,
        retained_prefix: &[u8],
        max_chunk_bytes: usize,
        max_total_bytes: u64,
    ) -> Rpc<ArtifactStream> {
        let channel = self.channel.clone();
        let auth = self.auth.clone();
        let refused = self.pairing_only;
        let mut hasher = Sha256Hasher::new();
        hasher.update(retained_prefix);
        Box::pin(async move {
            if refused {
                return Err(pairing_only_refusal());
            }
            if max_chunk_bytes == 0 || max_total_bytes == 0 {
                return Err(ClientError::InvalidArgument(
                    "artifact byte caps must be positive".into(),
                ));
            }
            if !request.expected_sha256.is_empty() {
                akort_proto::validate_sha256("expected_sha256", &request.expected_sha256)?;
            }
            let request_offset = request.offset;
            let expected_sha256 = request.expected_sha256.clone();
            let retry_payload = auth
                .as_ref()
                .filter(|a| a.token_path().is_some())
                .map(|_| request.clone());
            let (req, sent_gen) = attach_auth(auth.as_ref(), request)?;
            let mut stub = v1::artifact_service_client::ArtifactServiceClient::new(channel)
                .max_decoding_message_size(
                    max_chunk_bytes.saturating_add(ARTIFACT_CHUNK_PROTO_OVERHEAD_BYTES),
                );
            let response = match stub.fetch_artifact(req).await {
                Ok(response) => response,
                Err(status)
                    if status.code() == tonic::Code::Unauthenticated && retry_payload.is_some() =>
                {
                    let auth_ref = auth.as_ref().expect("retry_payload implies auth");
                    let reloaded = auth_ref.reload_from_disk().unwrap_or(false);
                    if reloaded || auth_ref.generation() != sent_gen {
                        let payload = retry_payload.expect("checked is_some");
                        let (retry_req, _) = attach_auth(Some(auth_ref), payload)?;
                        stub.fetch_artifact(retry_req).await.map_err(status_error)?
                    } else {
                        return Err(status_error(status));
                    }
                }
                Err(status) => return Err(status_error(status)),
            };
            let state = ArtifactStreamState {
                expected_offset: request_offset,
                total_bytes: None,
                sha256: None,
                received_bytes: request_offset,
                final_seen: false,
            };
            Ok(Box::pin(VerifiedArtifactStream {
                inner: Some(response.into_inner()),
                expected_sha256,
                max_chunk_bytes,
                max_total_bytes,
                state,
                hasher,
                pending_final: None,
                terminated: false,
            }) as ArtifactStream)
        })
    }

    /// Collects a full artifact stream under `max_total_bytes`, verifying SHA-256 for whole fetches.
    pub async fn fetch_artifact_bytes(
        &self,
        request: v1::FetchArtifactRequest,
        max_total_bytes: u64,
    ) -> Result<Vec<u8>, ClientError> {
        let mut stream = self
            .fetch_artifact_with_limits(request, DEFAULT_MAX_ARTIFACT_CHUNK_BYTES, max_total_bytes)
            .await?;
        let mut bytes = Vec::new();
        while let Some(item) = stream.next().await {
            bytes.extend_from_slice(&item?.data);
        }
        Ok(bytes)
    }

    /// Resumed fetch collecting the retained prefix and verified tail into one verified buffer.
    pub async fn fetch_artifact_resumed_bytes(
        &self,
        request: v1::FetchArtifactRequest,
        retained_prefix: &[u8],
        max_total_bytes: u64,
    ) -> Result<Vec<u8>, ClientError> {
        let mut stream = self
            .fetch_artifact_resumed_with_limits(
                request,
                retained_prefix,
                DEFAULT_MAX_ARTIFACT_CHUNK_BYTES,
                max_total_bytes,
            )
            .await?;
        let mut bytes = retained_prefix.to_vec();
        while let Some(item) = stream.next().await {
            bytes.extend_from_slice(&item?.data);
        }
        Ok(bytes)
    }

    /// Stores the operator's hop order verbatim, replacing any earlier route for the environment.
    fn set_remote_route_rpc(&self, route: RemoteRoute) -> Rpc<()> {
        let routes = self.routes.clone();
        Box::pin(async move {
            let mut seen = Vec::new();
            for hop in &route.hops {
                if hop.endpoint.trim().is_empty() || seen.contains(&(hop.kind, &hop.endpoint)) {
                    return Err(ClientError::InvalidArgument(
                        "route hops need distinct, non-empty endpoints".into(),
                    ));
                }
                seen.push((hop.kind, &hop.endpoint));
            }
            if route.env_id.is_empty() || route.hops.is_empty() {
                return Err(ClientError::InvalidArgument(
                    "a route names an environment and at least one hop".into(),
                ));
            }
            let mut routes = routes.write();
            match routes.iter_mut().find(|r| r.env_id == route.env_id) {
                Some(slot) => *slot = route,
                None => routes.push(route),
            }
            Ok(())
        })
    }
}

/// Maps the desktop `grpc://host:port` form to tonic's `http://host:port`.
/// TLS never goes through here: tonic's `https` would accept an unpinned (or, without its TLS feature,
/// cleartext) channel, so `grpcs://`/`https://` are refused and pinned TLS is `BackendMode::GrpcTls` only.
pub fn http_uri(endpoint: &str) -> Result<String, ClientError> {
    let trimmed = endpoint.trim();
    if trimmed.starts_with("grpcs://") || trimmed.starts_with("https://") {
        return Err(ClientError::InvalidArgument(format!(
            "{endpoint}: TLS connects only through pinned grpcs:// (BackendMode::GrpcTls)"
        )));
    }
    if let Some(rest) = trimmed.strip_prefix("grpc://") {
        return Ok(format!("http://{rest}"));
    }
    if trimmed.starts_with("http://") {
        return Ok(trimmed.to_owned());
    }
    Err(ClientError::InvalidArgument(format!(
        "unsupported endpoint scheme: {endpoint}"
    )))
}

/// The one gate for every plaintext h2 constructor: no TLS schemes, loopback hosts only (S1 `InsecureListener`).
fn plaintext_uri(endpoint: &str) -> Result<String, ClientError> {
    let uri = http_uri(endpoint)?;
    require_loopback(&uri)?;
    Ok(uri)
}

macro_rules! impl_grpc_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for GrpcTransport {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    let mut stub = v1::$module::$client::new(self.channel.clone());
                    let auth = self.auth.clone();
                    let refused = self.pairing_only;
                    Box::pin(async move {
                        if refused {
                            return Err(pairing_only_refusal());
                        }
                        // The only automatic resend: once, for a generated unary RPC the server refused as
                        // `Unauthenticated` before executing, after the token reloaded. Commands carry the same
                        // `client_request_id`, so the receipt ledger makes it idempotent; streams and the
                        // nonce-consuming RPCs (challenges, pairing, forwarding) never come through here.
                        let retry_payload = auth
                            .as_ref()
                            .filter(|a| a.token_path().is_some())
                            .map(|_| request.clone());
                        let (req, sent_gen) = attach_auth(auth.as_ref(), request)?;
                        match stub.$method(req).await {
                            Ok(response) => Ok(response.into_inner()),
                            Err(status)
                                if status.code() == tonic::Code::Unauthenticated
                                    && retry_payload.is_some() =>
                            {
                                let auth_ref = auth.as_ref().expect("retry_payload implies auth");
                                let reloaded = auth_ref.reload_from_disk().unwrap_or(false);
                                if reloaded || auth_ref.generation() != sent_gen {
                                    let payload = retry_payload.expect("checked is_some");
                                    let (retry_req, _) = attach_auth(Some(auth_ref), payload)?;
                                    stub.$method(retry_req)
                                        .await
                                        .map(tonic::Response::into_inner)
                                        .map_err(status_error)
                                } else {
                                    Err(status_error(status))
                                }
                            }
                            Err(status) => Err(status_error(status)),
                        }
                    })
                }
            )*)*

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                let mut stub =
                    v1::event_stream_service_client::EventStreamServiceClient::new(self.channel.clone());
                let auth = self.auth.clone();
                let refused = self.pairing_only;
                let stream_generation = self.mesh.as_ref().and_then(MeshLink::current).map(|(g, _)| g);
                let proving = self.device.clone().map(|signer| {
                    let issuer = self.clone();
                    let issue: ChallengeIssuer =
                        Arc::new(move |request| issuer.issue_read_challenge_rpc(request));
                    (signer, self.mesh.clone(), issue)
                });
                Box::pin(async move {
                    if refused {
                        return Err(pairing_only_refusal());
                    }
                    if let Some(auth_ref) = auth.as_ref() {
                        let _ = auth_ref.reload_from_disk();
                    }
                    let (outbound, proof_errors) = match proving {
                        Some((signer, link, issue)) => {
                            let (outbound, errors) =
                                prove_outbound(signer, link, stream_generation, issue, outbound);
                            (outbound, Some(errors))
                        }
                        None => (outbound, None),
                    };
                    let (request, _) = attach_auth(auth.as_ref(), outbound)?;
                    let inbound = stub
                        .sync_events(request)
                        .await
                        .map_err(status_error)?
                        .into_inner()
                        .map(|frame| frame.map_err(status_error));
                    Ok(match proof_errors {
                        Some(errors) => Box::pin(inbound.merge(errors)) as Inbound,
                        None => Box::pin(inbound) as Inbound,
                    })
                })
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.fetch_artifact_with_limits(
                    request,
                    DEFAULT_MAX_ARTIFACT_CHUNK_BYTES,
                    DEFAULT_MAX_ARTIFACT_TOTAL_BYTES,
                )
            }

            fn create_pairing_offer(
                &self,
                request: v1::CreatePairingOfferRequest,
            ) -> Rpc<v1::CreatePairingOfferResponse> {
                self.create_pairing_offer_rpc(request)
            }

            fn pair_with_offer(&self, offer: PairingInput) -> Rpc<v1::PairingResult> {
                self.pair_with_offer_rpc(offer)
            }

            fn get_host_pins(&self, request: v1::GetHostPinsRequest) -> Rpc<v1::GetHostPinsResponse> {
                self.get_host_pins_rpc(request)
            }

            fn forward_signed_command(&self, envelope: v1::ForwardedCommandEnvelope) -> Rpc<v1::Receipt> {
                self.forward_signed_command_rpc(envelope)
            }

            fn issue_read_challenge(
                &self,
                request: v1::IssueReadChallengeRequest,
            ) -> Rpc<v1::IssueReadChallengeResponse> {
                self.issue_read_challenge_rpc(request)
            }

            fn set_remote_route(&self, route: RemoteRoute) -> Rpc<()> {
                self.set_remote_route_rpc(route)
            }

            fn shutdown(&self) {
                if let Some(link) = &self.mesh {
                    link.close();
                }
            }
        }
    };
}
for_each_unary_rpc!(impl_grpc_client);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_socket_path_parses_and_rejects_abstract_or_empty() {
        assert_eq!(
            unix_socket_path("unix:///tmp/akort/akortd.sock").unwrap(),
            Some(PathBuf::from("/tmp/akort/akortd.sock"))
        );
        assert_eq!(unix_socket_path("grpc://127.0.0.1:50051").unwrap(), None);
        assert!(unix_socket_path("unix://").is_err());
        assert!(unix_socket_path("unix://@abstract").is_err());
        assert!(unix_socket_path("unix:///tmp/bad\0sock").is_err());
    }

    #[test]
    fn named_pipe_name_normalizes_local_pipes() {
        let expected = Some(r"\\.\pipe\akortd-S-1-5-21-1".to_owned());
        for endpoint in [
            "npipe://akortd-S-1-5-21-1",
            "pipe://akortd-S-1-5-21-1",
            "npipe:///akortd-S-1-5-21-1",
            r"npipe://\\.\pipe\akortd-S-1-5-21-1",
            "npipe:////./pipe/akortd-S-1-5-21-1",
            r"\\.\pipe\akortd-S-1-5-21-1",
            r"  \\.\PIPE\akortd-S-1-5-21-1  ",
            "NPIPE://akortd-S-1-5-21-1",
        ] {
            assert_eq!(named_pipe_name(endpoint).unwrap(), expected, "{endpoint}");
        }
        for other in ["grpc://127.0.0.1:1", "unix:///tmp/a.sock", "shadow", ""] {
            assert_eq!(named_pipe_name(other).unwrap(), None, "{other}");
        }
    }

    #[test]
    fn named_pipe_name_rejects_remote_traversal_and_malformed_names() {
        let long = format!("npipe://{}", "a".repeat(MAX_PIPE_NAME_LEN));
        for endpoint in [
            r"\\server\pipe\akortd",
            r"\\?\pipe\akortd",
            r"npipe://\\server\pipe\akortd",
            "npipe:////server/pipe/akortd",
            "npipe://",
            "pipe:///",
            r"\\.\pipe\",
            "npipe://a/b",
            r"npipe://a\b",
            "npipe://..",
            "npipe://a..b",
            r"\\.\pipe\..\other",
            "npipe://akortd-owner",
            "npipe://AKORTD-not-a-sid",
            r"\\.\pipe\akortd-S-1-0x5-1",
            r"\\.\pipe\akortd-S-2-5-21",
            "npipe://akortd-S-1-05-21",
            "npipe://akortd-S-1-4294967296-1",
            "npipe://a b",
            "npipe://a\0b",
            "npipe://a\nb",
            long.as_str(),
        ] {
            assert!(
                matches!(
                    named_pipe_name(endpoint),
                    Err(ClientError::InvalidArgument(_))
                ),
                "{endpoint:?}"
            );
        }
    }

    #[test]
    fn windows_pipe_name_for_sid_accepts_only_string_sids() {
        assert_eq!(
            windows_pipe_name_for_sid("S-1-5-21-3623811015-3361044348-30300820-1013").unwrap(),
            r"\\.\pipe\akortd-S-1-5-21-3623811015-3361044348-30300820-1013"
        );
        assert_eq!(
            windows_pipe_name_for_sid("S-1-5-18").unwrap(),
            r"\\.\pipe\akortd-S-1-5-18"
        );
        for good in [
            "S-1-5-32-544",
            "S-1-5-21-3623811015-3361044348-30300820-1013",
            "S-1-0x000100000000-1",
            "S-1-0xFFFFFFFFFFFF-0",
            "S-1-0xabcdef012345-1",
            "S-1-4294967295-4294967295",
            "S-1-0-0",
            "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15",
        ] {
            assert_eq!(validate_windows_sid(good).unwrap(), good);
        }
        for bad in [
            "",
            "S-",
            "S-1-",
            "S--1",
            "S-1--5",
            "s-1-5",
            "X-1-5",
            "S-1-5a",
            "S-1-5 ",
            "S-1/5",
            r"S-1\5",
            "S-1-5-..",
            "S-2-5-21",
            "S-1-05-21",
            "S-1-5",
            "S-1-5-4294967296",
            "S-1-4294967296-1",
            "S-1-281474976710655-1",
            "S-1-0x5-21-1",
            "S-1-0x1234-1",
            "S-1-0x0000FFFFFFFF-1",
            "S-1-0x-1",
            "S-1-0x1000000000000-1",
            "S-1-0X000100000000-1",
            "S-1-0x00010000000g-1",
            "S-1-+5-1",
            "S-1-5-021",
            "S-1-5-+1",
            "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15-16",
        ] {
            assert!(
                matches!(
                    windows_pipe_name_for_sid(bad),
                    Err(ClientError::InvalidArgument(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn owner_credentials_only_target_the_current_users_pipe() {
        let me = "S-1-5-21-3623811015-3361044348-30300820-1013";
        let other = "S-1-5-21-3623811015-3361044348-30300820-1014";
        let pipe = |endpoint: &str| named_pipe_name(endpoint).unwrap().unwrap();
        assert!(check_pipe_names_current_user(&windows_pipe_name_for_sid(me).unwrap(), me).is_ok());
        assert!(check_pipe_names_current_user(&pipe("npipe://custom-daemon"), me).is_ok());
        for foreign in [
            pipe(&format!("npipe://akortd-{other}")),
            pipe(&format!("npipe://AKORTD-{other}")),
            pipe("npipe://akortd-S-1-5-18"),
            r"\\.\pipe\akortd-S-1-05-21".to_owned(),
            r"\\.\pipe\akortd-not-a-sid".to_owned(),
        ] {
            assert!(
                matches!(
                    check_pipe_names_current_user(&foreign, me),
                    Err(ClientError::InvalidArgument(_))
                ),
                "{foreign}"
            );
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn named_pipe_endpoints_fail_closed_off_windows() {
        assert!(matches!(
            GrpcTransport::lazy(r"\\.\pipe\akortd-S-1-5-18"),
            Err(ClientError::InvalidArgument(m)) if m.contains("only supported on Windows")
        ));
        assert!(matches!(
            GrpcTransport::connect("npipe://akortd-S-1-5-18").await,
            Err(ClientError::InvalidArgument(m)) if m.contains("only supported on Windows")
        ));
        assert!(matches!(
            GrpcTransport::lazy(r"\\server\pipe\akortd"),
            Err(ClientError::InvalidArgument(m)) if m.contains("invalid named pipe")
        ));
    }

    #[test]
    fn attach_auth_sets_all_three_headers_and_marks_credential_sensitive() {
        let auth = GrpcAuth::owner("desktop-local", "secret-token");
        let (req, _) = attach_auth(Some(&auth), ()).unwrap();
        assert_eq!(
            req.metadata()
                .get(ACTOR_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("owner")
        );
        assert_eq!(
            req.metadata()
                .get(DEVICE_HEADER)
                .and_then(|v| v.to_str().ok()),
            Some("desktop-local")
        );
        let cred = req.metadata().get(CREDENTIAL_HEADER).expect("credential");
        assert_eq!(cred.to_str().ok(), Some("secret-token"));
        assert!(cred.is_sensitive(), "credential metadata must be sensitive");
    }

    #[test]
    fn grpc_auth_debug_redacts_credential() {
        let secret = "super-secret-bearer-token-987654";
        let auth = GrpcAuth::owner("desktop-local", secret);
        let formatted = format!("{auth:?}");
        assert!(
            !formatted.contains(secret),
            "Debug output must never leak credential: {formatted}"
        );
        assert!(
            formatted.contains("[REDACTED]"),
            "Debug output should include [REDACTED]: {formatted}"
        );
    }

    #[test]
    fn grpc_auth_loads_trimmed_session_token_reloads_and_rejects_empty() {
        let dir = std::env::temp_dir().join(format!("akort-auth-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_path = dir.join(SESSION_TOKEN_FILE);
        std::fs::write(&token_path, "  tok-12345 \n").unwrap();

        let from_dir = GrpcAuth::from_state_dir(&dir).unwrap();
        assert_eq!(from_dir.actor, DEFAULT_OWNER_ACTOR);
        assert_eq!(from_dir.device_id, DEFAULT_DESKTOP_DEVICE_ID);
        assert_eq!(from_dir.credential().as_str(), "tok-12345");
        assert_eq!(from_dir.token_path(), Some(token_path.as_path()));

        let from_sock = GrpcAuth::for_unix_socket(&dir.join(UNIX_SOCKET_FILE)).unwrap();
        assert_eq!(from_sock, from_dir);

        assert!(!from_dir.reload_from_disk().unwrap());
        std::fs::write(&token_path, "tok-rotated-999\n").unwrap();
        assert!(from_dir.reload_from_disk().unwrap());
        assert_eq!(from_dir.credential().as_str(), "tok-rotated-999");

        std::fs::write(&token_path, "   \n").unwrap();
        assert!(matches!(
            GrpcAuth::from_state_dir(&dir),
            Err(ClientError::Unauthorized(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    mod artifacts {
        use std::sync::Arc;

        use parking_lot::Mutex;

        use super::*;
        use crate::v1::artifact_service_server::{ArtifactService, ArtifactServiceServer};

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

        #[test]
        fn sha256_hasher_matches_akort_mesh_canon_sha256() {
            for len in [0usize, 1, 55, 56, 63, 64, 65, 128, 2000] {
                let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
                let expected = akort_mesh::canon::sha256(&data);
                let mut hasher = Sha256Hasher::new();
                hasher.update(&data);
                assert_eq!(hasher.finalize(), expected, "single update len {len}");

                let mut split = Sha256Hasher::new();
                let step = len.max(1) / 3 + 1;
                for part in data.chunks(step) {
                    split.update(part);
                }
                assert_eq!(split.finalize(), expected, "split update len {len}");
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
    }

    mod remote {
        use std::sync::atomic::{AtomicU64, Ordering};

        use super::*;
        use crate::client::{RouteHop, RouteKind};
        use crate::mesh::{ChannelBinding, DeviceKeys};
        use crate::sync::test_support::verify_proof;
        use crate::sync::{Collection, InterestSpec, InterestTable};

        fn interest(id: &str, env: &str) -> InterestSpec {
            InterestSpec {
                interest_id: id.into(),
                collection: Collection::Missions,
                target: v1::Target {
                    environment_id: env.into(),
                    ..Default::default()
                },
                filter: String::new(),
                page_size: 0,
            }
        }

        fn subscribe_of(frame: &v1::ClientFrame) -> &v1::SubscribeRequest {
            match frame.frame.as_ref() {
                Some(ClientFrameKind::Subscribe(request)) => request,
                other => panic!("expected a subscribe, got {other:?}"),
            }
        }

        /// A destination that numbers its challenges so every proof can be traced to its own.
        fn counting_issuer(calls: Arc<AtomicU64>) -> ChallengeIssuer {
            Arc::new(move |request: v1::IssueReadChallengeRequest| {
                let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                Box::pin(async move {
                    Ok(v1::IssueReadChallengeResponse {
                        challenge: Some(v1::ReadChallenge {
                            nonce: vec![n as u8; 32],
                            device_id: request.device_id,
                            destination_env_id: request.destination_env_id,
                            expires_at: canon::timestamp_from_ms(now_ms() + 120_000).ok(),
                        }),
                    })
                })
            })
        }

        use akort_mesh::canon;

        #[tokio::test]
        async fn every_remote_subscribe_and_resubscribe_is_proved_against_the_current_binding() {
            let keys = Arc::new(DeviceKeys::generate().unwrap());
            let signer = DeviceSigner::new(keys.clone(), "phone", "owner", "env-gateway");
            let link = MeshLink::default();
            link.set(ChannelBinding::TlsExporter([1; 32]), None);
            let calls = Arc::new(AtomicU64::new(0));
            let (tx, rx) = mpsc::channel(16);
            let (mut out, mut errors) = prove_outbound(
                signer,
                Some(link.clone()),
                None,
                counting_issuer(calls.clone()),
                ReceiverStream::new(rx),
            );

            let mut table = InterestTable::new("env-gateway");
            let remote = table.subscribe(interest("peer", "env-peer"));
            let local = table.subscribe(interest("home", ""));
            for frame in [remote, local] {
                tx.send(frame).await.unwrap();
            }
            let first = out.next().await.unwrap();
            let first = subscribe_of(&first).clone();
            let home = out.next().await.unwrap();
            let home_proof = subscribe_of(&home).read_proof.as_ref().unwrap();
            assert!(verify_proof(home_proof, &keys));
            assert_eq!(home_proof.destination_env_id, "env-gateway");
            assert_eq!(
                home_proof.channel_binding_hash,
                ChannelBinding::TlsExporter([1; 32]).gateway_hash(),
                "a home subscribe proves over its own direct TLS exporter"
            );
            assert!(subscribe_of(&home).gateway_read_proof.is_none());
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "a home subscribe needs no challenge"
            );
            let (dest, gateway) = (
                first.read_proof.as_ref().unwrap(),
                first.gateway_read_proof.as_ref().unwrap(),
            );
            assert!(verify_proof(dest, &keys) && verify_proof(gateway, &keys));
            assert_eq!(
                gateway.channel_binding_hash,
                ChannelBinding::TlsExporter([1; 32]).gateway_hash()
            );

            // A reconnect replaces the binding; the resubscribes must carry new proofs for it.
            link.set(ChannelBinding::TlsExporter([2; 32]), None);
            for frame in table.reconnect() {
                tx.send(frame).await.unwrap();
            }
            let mut resubscribed = Vec::new();
            for _ in 0..2 {
                let frame = out.next().await.unwrap();
                resubscribed.push(subscribe_of(&frame).clone());
            }
            let again = resubscribed
                .iter()
                .find(|r| r.interest_id == "peer")
                .unwrap();
            let (dest2, gateway2) = (
                again.read_proof.as_ref().unwrap(),
                again.gateway_read_proof.as_ref().unwrap(),
            );
            assert!(verify_proof(dest2, &keys) && verify_proof(gateway2, &keys));
            assert_eq!(
                gateway2.channel_binding_hash,
                ChannelBinding::TlsExporter([2; 32]).gateway_hash()
            );
            assert_ne!(gateway2.channel_binding_hash, gateway.channel_binding_hash);
            assert_ne!(dest2.read_nonce, dest.read_nonce);
            assert_eq!(
                gateway2.request_sha256,
                crate::subscribe_request_digest(again)
            );
            let home_again = resubscribed
                .iter()
                .find(|r| r.interest_id == "home")
                .unwrap();
            let home_again_proof = home_again.read_proof.as_ref().unwrap();
            assert!(verify_proof(home_again_proof, &keys));
            assert_eq!(
                home_again_proof.channel_binding_hash,
                ChannelBinding::TlsExporter([2; 32]).gateway_hash()
            );
            assert_ne!(home_again_proof.read_nonce, home_proof.read_nonce);
            assert!(home_again.gateway_read_proof.is_none());
            assert_eq!(calls.load(Ordering::SeqCst), 2);

            drop(tx);
            assert!(out.next().await.is_none());
            assert!(errors.next().await.is_none());
        }

        #[tokio::test]
        async fn failing_to_prove_surfaces_an_error_and_sends_nothing() {
            let keys = Arc::new(DeviceKeys::generate().unwrap());
            let signer = DeviceSigner::new(keys, "phone", "owner", "env-gateway");
            let unavailable: ChallengeIssuer =
                Arc::new(|_| Box::pin(async { Err(ClientError::Transport("relay down".into())) }));
            let bound = MeshLink::default();
            bound.set(ChannelBinding::TlsExporter([1; 32]), None);
            for (link, issuer) in [
                (Some(bound), unavailable),
                (None, counting_issuer(Arc::default())),
                (Some(MeshLink::default()), counting_issuer(Arc::default())),
            ] {
                let (tx, rx) = mpsc::channel(4);
                let (mut out, mut errors) =
                    prove_outbound(signer.clone(), link, None, issuer, ReceiverStream::new(rx));
                let mut table = InterestTable::new("env-gateway");
                tx.send(table.subscribe(interest("peer", "env-peer")))
                    .await
                    .unwrap();
                assert!(matches!(errors.next().await, Some(Err(_))));
                assert!(out.next().await.is_none(), "an unproved subscribe was sent");
            }
        }

        #[tokio::test]
        async fn route_order_is_stored_verbatim_and_replaced_per_environment() {
            let transport = GrpcTransport::lazy("grpc://127.0.0.1:1").unwrap();
            let hop = |kind, endpoint: &str| RouteHop {
                kind,
                endpoint: endpoint.into(),
            };
            let route = RemoteRoute {
                env_id: "env-peer".into(),
                hops: vec![
                    hop(RouteKind::Coord, "wss://relay/v1/tunnel"),
                    hop(RouteKind::DirectTls, "peer:7443"),
                    hop(RouteKind::MeshNoise, "peer:7444"),
                ],
            };
            transport.set_remote_route(route.clone()).await.unwrap();
            assert_eq!(transport.remote_route("env-peer"), Some(route));
            let narrowed = RemoteRoute {
                env_id: "env-peer".into(),
                hops: vec![hop(RouteKind::DirectTls, "peer:7443")],
            };
            transport.set_remote_route(narrowed.clone()).await.unwrap();
            assert_eq!(transport.remote_route("env-peer"), Some(narrowed.clone()));
            assert_eq!(transport.remote_route("env-other"), None);

            for bad in [
                RemoteRoute {
                    env_id: String::new(),
                    hops: narrowed.hops.clone(),
                },
                RemoteRoute {
                    env_id: "env-peer".into(),
                    hops: Vec::new(),
                },
                RemoteRoute {
                    env_id: "env-peer".into(),
                    hops: vec![hop(RouteKind::DirectTls, " ")],
                },
                RemoteRoute {
                    env_id: "env-peer".into(),
                    hops: vec![
                        hop(RouteKind::DirectTls, "peer:1"),
                        hop(RouteKind::DirectTls, "peer:1"),
                    ],
                },
            ] {
                assert!(matches!(
                    transport.set_remote_route(bad).await,
                    Err(ClientError::InvalidArgument(_))
                ));
            }
            assert_eq!(transport.remote_route("env-peer"), Some(narrowed));
        }

        #[tokio::test]
        async fn pairing_needs_its_own_channel_and_that_channel_serves_nothing_else() {
            let transport = GrpcTransport::lazy("grpc://127.0.0.1:1").unwrap();
            assert!(matches!(
                transport
                    .pair_with_offer(PairingInput::TypedCode {
                        address: "127.0.0.1:1".into(),
                        code: "00000000-0000000000".into(),
                    })
                    .await,
                Err(ClientError::InvalidArgument(_))
            ));
            let mut pairing = transport.clone();
            pairing.pairing_only = true;
            let refused = |result: Result<(), ClientError>| {
                assert!(
                    matches!(&result, Err(ClientError::InvalidArgument(m)) if m.contains("pairing channel")),
                    "{result:?}"
                );
            };
            refused(pairing.list_projects(Default::default()).await.map(drop));
            refused(pairing.get_host_pins(Default::default()).await.map(drop));
            refused(
                pairing
                    .create_pairing_offer(Default::default())
                    .await
                    .map(drop),
            );
            refused(
                pairing
                    .issue_read_challenge(Default::default())
                    .await
                    .map(drop),
            );
            let (_tx, rx) = mpsc::channel(1);
            refused(pairing.sync_events(ReceiverStream::new(rx)).await.map(drop));
        }

        #[tokio::test]
        async fn host_pins_on_an_unpinned_channel_fail_closed_without_a_request() {
            let transport = GrpcTransport::lazy("grpc://127.0.0.1:1").unwrap();
            assert!(matches!(
                transport.get_host_pins(Default::default()).await,
                Err(ClientError::InvalidArgument(_))
            ));
        }

        #[tokio::test]
        async fn a_mode_2_only_qr_is_not_dialed_over_direct_tls() {
            let device = DeviceSigner::new(
                Arc::new(DeviceKeys::generate().unwrap()),
                "phone",
                "owner",
                "env",
            );
            let qr = |spki: [u8; 32], locator: Option<&str>| {
                PairingInput::Qr(v1::PairingQr {
                    offer_id: "offer".into(),
                    origin_env_id: "env".into(),
                    origin_ed25519_pub: vec![1; 32],
                    origin_noise_x25519_pub: vec![2; 32],
                    origin_sealing_x25519_pub: vec![3; 32],
                    tls_spki_sha256: spki.to_vec(),
                    coordination_url: locator.map(|_| "wss://relay.example".into()),
                    origin_node_pub: locator.map(|_| vec![4; 32]),
                    secret: vec![5; 32],
                    locator: locator.map(str::to_owned),
                })
            };
            let input = qr([9; 32], Some("ABCDEFGH"));
            let PairingInput::Qr(hybrid) = &input else {
                unreachable!()
            };
            let hybrid = hybrid.clone();
            let partial = PairingInput::Qr(v1::PairingQr {
                locator: None,
                ..hybrid
            });
            for input in [qr([0; 32], Some("ABCDEFGH")), partial] {
                let outcome =
                    GrpcTransport::pairing_channel("127.0.0.1:1", &input, device.clone()).await;
                assert!(matches!(outcome, Err(ClientError::InvalidArgument(_))));
            }
        }

        #[test]
        fn typed_pairing_must_dial_the_address_it_was_given() {
            let input = PairingInput::TypedCode {
                address: "a.example:7443".into(),
                code: "00000000-0000000000".into(),
            };
            let keys = Arc::new(DeviceKeys::generate().unwrap());
            let device = DeviceSigner::new(keys, "phone", "owner", "env");
            let outcome = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(GrpcTransport::pairing_channel(
                    "b.example:7443",
                    &input,
                    device,
                ));
            assert!(matches!(outcome, Err(ClientError::InvalidArgument(_))));
        }

        /// P1-1: every public plaintext constructor is loopback-only and never carries TLS.
        #[tokio::test]
        async fn plaintext_constructors_refuse_tls_schemes_and_remote_hosts() {
            for endpoint in [
                "grpc://10.0.0.5:50051",
                "http://akort.example:50051",
                "grpcs://127.0.0.1:7443",
                "https://127.0.0.1:7443",
            ] {
                assert!(
                    matches!(
                        GrpcTransport::lazy(endpoint),
                        Err(ClientError::InvalidArgument(_))
                    ),
                    "lazy {endpoint}"
                );
                assert!(
                    matches!(
                        GrpcTransport::connect(endpoint).await,
                        Err(ClientError::InvalidArgument(_))
                    ),
                    "connect {endpoint}"
                );
            }
            assert!(http_uri("grpcs://127.0.0.1:1").is_err());
            assert!(GrpcTransport::lazy("grpc://127.0.0.1:50051").is_ok());
            assert!(GrpcTransport::lazy("http://[::1]:50051").is_ok());
        }

        /// P1-2: the home host's direct rule (`read_auth::verify_read_proof`): `h_cg(TlsExporter)` on direct
        /// TLS, `h_cd(Noise h)` over Mode 2, destination = this host, no gateway proof, a fresh nonce each time.
        #[test]
        fn home_subscribe_proof_follows_the_hosts_direct_binding_rule() {
            let keys = Arc::new(DeviceKeys::generate().unwrap());
            let signer = DeviceSigner::new(keys.clone(), "phone", "owner", "env-home");
            let mut table = InterestTable::new("env-home");
            let frame = table.subscribe(interest("home", ""));
            let base = subscribe_of(&frame).clone();
            for (binding, expected) in [
                (
                    ChannelBinding::TlsExporter([3; 32]),
                    akort_mesh::canon::h_cg(akort_mesh::canon::GatewayBinding::TlsExporter(
                        &[3; 32],
                    )),
                ),
                (
                    ChannelBinding::Noise([4; 32]),
                    akort_mesh::canon::h_cd(akort_mesh::canon::DestinationBinding::NoiseHandshake(
                        &[4; 32],
                    )),
                ),
            ] {
                let mut request = base.clone();
                signer
                    .prove_home_subscribe(&mut request, binding, now_ms())
                    .unwrap();
                let proof = request.read_proof.as_ref().unwrap();
                assert!(verify_proof(proof, &keys));
                assert_eq!(proof.channel_binding_hash, expected);
                assert_eq!(proof.destination_env_id, "env-home");
                assert_eq!(proof.subscription_id.as_deref(), Some("home"));
                assert_eq!(
                    proof.interest_scope_digest,
                    crate::subscribe_scope_digest(&request)
                );
                assert_eq!(
                    proof.request_sha256,
                    crate::subscribe_request_digest(&request)
                );
                assert!(request.gateway_read_proof.is_none());
            }
            let peer = table.subscribe(interest("peer", "env-peer"));
            let mut peer = subscribe_of(&peer).clone();
            assert!(
                signer
                    .prove_home_subscribe(&mut peer, ChannelBinding::TlsExporter([3; 32]), now_ms())
                    .is_err()
            );
        }

        /// P2d: neither the QR secret nor the typed code reaches a log line.
        #[test]
        fn pairing_input_debug_redacts_secrets() {
            let typed = PairingInput::TypedCode {
                address: "host:1".into(),
                code: "ABCDEFGH-JKMNPQRSTV".into(),
            };
            let qr = PairingInput::Qr(v1::PairingQr {
                offer_id: "offer-1".into(),
                secret: vec![0xAB; 32],
                ..Default::default()
            });
            let (typed, qr) = (format!("{typed:?}"), format!("{qr:?}"));
            assert!(
                !typed.contains("JKMNPQRSTV") && typed.contains("REDACTED"),
                "{typed}"
            );
            assert!(!qr.contains("171") && qr.contains("REDACTED"), "{qr}");
        }
    }
}
