mod artifacts;
mod auth;
mod client_impl;
mod local_ipc;
#[cfg(test)]
mod tests;
mod transcript_guard;

use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use parking_lot::RwLock;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::{Channel, Endpoint};

use artifacts::{ArtifactStreamState, VerifiedArtifactStream};
use auth::{ACTOR_HEADER, CREDENTIAL_HEADER, DEVICE_HEADER};
pub use auth::{GrpcAuth, UNIX_SOCKET_FILE, sibling_token_path};
#[cfg(windows)]
pub(crate) use local_ipc::default_named_pipe_name;
use local_ipc::{connect_named_pipe, connect_named_pipe_lazy, connect_unix, connect_unix_lazy};
pub(crate) use local_ipc::{named_pipe_name, unix_socket_path, windows_pipe_name_for_sid};
use crate::client::{ArtifactStream, PairingInput, RemoteRoute, Rpc};
use crate::identity::DeviceSigner;
use crate::mesh::{
    MeshLink, Mode2Pairing, connect_pairing, relay_tls, require_loopback, status_error,
};
use crate::pairing::{
    FinishSender, Joiner, PairingPath, PendingPair, qr_rendezvous, verify_host_pins,
};
use crate::relay_pairing::{pair_mode2, pair_mode2_start, pairing_status};
use crate::v1::client_frame::Frame as ClientFrameKind;
use crate::{ClientError, v1};

const PROVED_OUTBOUND_CAPACITY: usize = 1024;
pub const DEFAULT_MAX_ARTIFACT_CHUNK_BYTES: usize = akort_proto::MAX_ARTIFACT_CHUNK_BYTES;
pub const DEFAULT_MAX_ARTIFACT_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const ARTIFACT_CHUNK_PROTO_OVERHEAD_BYTES: usize = 1024;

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
                akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(channel)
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
                        akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(
                            channel,
                        )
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
    pub(crate) fn call<Req, Resp, Fut>(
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
            akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(channel)
                .create_pairing_offer(request)
                .await
        })
    }

    fn issue_read_challenge_rpc(
        &self,
        request: v1::IssueReadChallengeRequest,
    ) -> Rpc<v1::IssueReadChallengeResponse> {
        self.call(false, request, |channel, request| async move {
            akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(channel)
                .issue_read_challenge(request)
                .await
        })
    }

    fn forward_signed_command_rpc(
        &self,
        envelope: v1::ForwardedCommandEnvelope,
    ) -> Rpc<v1::Receipt> {
        self.call(false, envelope, |channel, request| async move {
            akort_rpc::v1::peer_mesh_service_client::PeerMeshServiceClient::new(channel)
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
            akort_rpc::v1::environment_service_client::EnvironmentServiceClient::new(channel)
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
        let mut hasher = Sha256::new();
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
            let mut stub =
                akort_rpc::v1::artifact_service_client::ArtifactServiceClient::new(channel)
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
