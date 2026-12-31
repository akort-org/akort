use std::future::Future;
use std::pin::Pin;

use tokio_stream::wrappers::ReceiverStream;
use zeroize::{Zeroize, Zeroizing};

use crate::ClientError;
use crate::v1;

/// An owned, sendable RPC future; each call clones the handles it awaits.
pub type Rpc<T> = Pin<Box<dyn Future<Output = Result<T, ClientError>> + Send + 'static>>;

/// Inbound half of `EventStreamService.SyncEvents`.
pub type Inbound = Pin<
    Box<dyn tokio_stream::Stream<Item = Result<v1::ServerFrame, ClientError>> + Send + 'static>,
>;

/// Inbound server stream of `ArtifactService.FetchArtifact`.
pub type ArtifactStream = Pin<
    Box<dyn tokio_stream::Stream<Item = Result<v1::ArtifactChunk, ClientError>> + Send + 'static>,
>;

/// What a joiner holds when it starts pairing. `Debug` redacts the QR secret and typed code, and both
/// are zeroized on drop.
#[derive(Clone, PartialEq)]
pub enum PairingInput {
    Qr(v1::PairingQr),
    /// `LLLLLLLL-SSSSSSSSSS`: a public locator and a secret.
    TypedCode {
        address: String,
        code: String,
    },
}

impl std::fmt::Debug for PairingInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Qr(qr) => f
                .debug_struct("Qr")
                .field("offer_id", &qr.offer_id)
                .field("origin_env_id", &qr.origin_env_id)
                .field("coordination_url", &qr.coordination_url)
                .field("secret", &"[REDACTED]")
                .finish_non_exhaustive(),
            Self::TypedCode { address, .. } => f
                .debug_struct("TypedCode")
                .field("address", address)
                .field("code", &"[REDACTED]")
                .finish(),
        }
    }
}

impl Drop for PairingInput {
    fn drop(&mut self) {
        match self {
            Self::Qr(qr) => qr.secret.zeroize(),
            Self::TypedCode { code, .. } => code.zeroize(),
        }
    }
}

impl PairingInput {
    /// Parses a scanned `akort-pair-v1:` QR; the Mode 2 locator it carries (iff Mode 2 is on) is kept.
    pub fn from_qr_text(text: &str) -> Result<Self, ClientError> {
        let text = text.trim();
        if text.len() > akort_mesh::pake::MAX_QR_TEXT_LEN {
            return Err(ClientError::Pairing(crate::PairingFailure::Invalid));
        }
        let qr = akort_mesh::pake::parse_qr_payload(text)
            .map_err(|error| ClientError::InvalidArgument(error.to_string()))?;
        let (coordination_url, origin_node_pub, locator) = match qr.coordination {
            Some(c) => (
                Some(c.coordination_url),
                Some(c.origin_node_pub),
                Some(c.locator),
            ),
            None => (None, None, None),
        };
        Ok(Self::Qr(v1::PairingQr {
            offer_id: qr.offer_id,
            origin_env_id: qr.origin_env_id,
            origin_ed25519_pub: qr.origin_ed25519_pub.to_vec(),
            origin_noise_x25519_pub: qr.origin_noise_x25519_pub.to_vec(),
            origin_sealing_x25519_pub: qr.origin_sealing_x25519_pub.to_vec(),
            tls_spki_sha256: qr.tls_spki_sha256.to_vec(),
            coordination_url,
            origin_node_pub,
            secret: qr.secret.to_vec(),
            locator,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    DirectTls,
    MeshNoise,
    Coord,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteHop {
    pub kind: RouteKind,
    pub endpoint: String,
}

/// An environment's routes in the operator's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRoute {
    pub env_id: String,
    pub hops: Vec<RouteHop>,
}

fn unsupported<T: Send + 'static>(method: &'static str) -> Rpc<T> {
    Box::pin(async move {
        Err(ClientError::IncompatibleProtocol(format!(
            "{method} unsupported by this backend"
        )))
    })
}

mod rpc_table;
pub use rpc_table::{MAX_UPLOAD_ARTIFACT_BYTES, for_each_extended_unary_rpc, for_each_unary_rpc};
use rpc_table::{
    MAX_UPLOAD_FILENAME_BYTES, MAX_UPLOAD_MEDIA_TYPE_BYTES, MAX_UPLOAD_SCOPE_ID_BYTES,
    bounded_text, invalid_argument,
};

fn upload_scope(
    field: &str,
    request: Option<&String>,
    target: Option<&String>,
) -> Result<(), ClientError> {
    let Some(id) = request else {
        return Ok(());
    };
    bounded_text(field, id, MAX_UPLOAD_SCOPE_ID_BYTES)?;
    if !id.is_empty() && target.is_some_and(|scoped| !scoped.is_empty() && scoped != id) {
        return Err(invalid_argument(format!(
            "{field} conflicts with target.{field}"
        )));
    }
    Ok(())
}

/// Mirrors the daemon's `validate_upload` so a bad upload fails before the bytes cross the wire.
pub fn upload_artifact_request(
    target: v1::Target,
    media_type: impl Into<String>,
    filename: impl Into<String>,
    data: Vec<u8>,
    thread_id: Option<String>,
    mission_id: Option<String>,
) -> Result<v1::UploadArtifactRequest, ClientError> {
    if data.len() > MAX_UPLOAD_ARTIFACT_BYTES {
        return Err(invalid_argument(format!(
            "artifact exceeds the {MAX_UPLOAD_ARTIFACT_BYTES} byte upload cap"
        )));
    }
    let media_type = media_type.into();
    let token =
        |part: &str| !part.is_empty() && !part.chars().any(|c| c.is_whitespace() || c.is_control());
    let well_formed = media_type.len() <= MAX_UPLOAD_MEDIA_TYPE_BYTES
        && media_type
            .split_once('/')
            .is_some_and(|(ty, sub)| token(ty) && token(sub) && !sub.contains('/'));
    if !well_formed {
        return Err(invalid_argument(
            "media_type must be a 1..=256 byte type/subtype",
        ));
    }
    let filename = filename.into();
    if bounded_text("filename", &filename, MAX_UPLOAD_FILENAME_BYTES).is_err()
        || filename.contains(['/', '\\'])
        || filename.contains("..")
    {
        return Err(invalid_argument("filename must be a <=512 byte bare name"));
    }
    upload_scope("thread_id", thread_id.as_ref(), target.thread_id.as_ref())?;
    upload_scope(
        "mission_id",
        mission_id.as_ref(),
        target.mission_id.as_ref(),
    )?;
    Ok(v1::UploadArtifactRequest {
        target: Some(target),
        media_type,
        filename,
        data,
        thread_id,
        mission_id,
    })
}

pub fn docs_index_request(window: v1::Window, kind: Option<v1::DocKind>) -> v1::DocsIndexRequest {
    v1::DocsIndexRequest {
        window: Some(window),
        kind: kind.map(|value| value as i32),
    }
}

pub fn docs_for_files_request(
    target: v1::Target,
    paths: Vec<String>,
) -> Result<v1::DocsForFilesRequest, ClientError> {
    if paths.iter().any(|path| path.trim().is_empty()) {
        return Err(invalid_argument("paths must not contain a blank path"));
    }
    Ok(v1::DocsForFilesRequest {
        target: Some(target),
        paths,
    })
}

pub fn docs_search_request(
    window: v1::Window,
    query: impl Into<String>,
    kind: Option<v1::DocKind>,
) -> Result<v1::DocsSearchRequest, ClientError> {
    Ok(v1::DocsSearchRequest {
        window: Some(window),
        query: crate::command::require_nonempty("query", query)?,
        kind: kind.map(|value| value as i32),
    })
}

pub fn docs_read_request(
    target: v1::Target,
    doc_id: impl Into<String>,
    toc_only: bool,
    section: Option<String>,
) -> Result<v1::DocsReadRequest, ClientError> {
    let doc_id = crate::command::require_nonempty("doc_id", doc_id)?;
    if let Some(section) = section.as_deref() {
        if toc_only {
            return Err(invalid_argument("section cannot be combined with toc_only"));
        }
        if section.trim().is_empty() {
            return Err(invalid_argument("section must not be blank"));
        }
    }
    Ok(v1::DocsReadRequest {
        target: Some(target),
        doc_id,
        toc_only,
        section,
    })
}

pub fn docs_list_stale_request(window: v1::Window) -> v1::DocsListStaleRequest {
    v1::DocsListStaleRequest {
        window: Some(window),
    }
}

pub fn list_pr_checks_request(
    window: v1::Window,
    pr_id: impl Into<String>,
) -> Result<v1::ListPrChecksRequest, ClientError> {
    Ok(v1::ListPrChecksRequest {
        window: Some(window),
        pr_id: crate::command::require_nonempty("pr_id", pr_id)?,
    })
}

pub fn list_threads_request(
    window: v1::Window,
    pr_id: impl Into<String>,
) -> Result<v1::ListThreadsRequest, ClientError> {
    Ok(v1::ListThreadsRequest {
        window: Some(window),
        pr_id: crate::command::require_nonempty("pr_id", pr_id)?,
    })
}

pub fn list_changes_request(
    window: v1::Window,
    pr_id: impl Into<String>,
) -> Result<v1::ListChangesRequest, ClientError> {
    Ok(v1::ListChangesRequest {
        window: Some(window),
        pr_id: crate::command::require_nonempty("pr_id", pr_id)?,
    })
}

pub fn list_hunks_request(
    window: v1::Window,
    file_id: impl Into<String>,
) -> Result<v1::ListHunksRequest, ClientError> {
    Ok(v1::ListHunksRequest {
        window: Some(window),
        file_id: crate::command::require_nonempty("file_id", file_id)?,
    })
}

pub fn list_markers_request(window: v1::Window) -> v1::ListMarkersRequest {
    v1::ListMarkersRequest {
        window: Some(window),
    }
}

pub fn fetch_artifact_request(
    target: v1::Target,
    artifact_id: impl Into<String>,
    expected_sha256: impl Into<String>,
    offset: u64,
) -> Result<v1::FetchArtifactRequest, ClientError> {
    if offset > 0 {
        return Err(ClientError::InvalidArgument(
            "fetch_artifact requires offset == 0; resumed fetches require retained prefix verification"
                .into(),
        ));
    }
    let artifact_id = crate::command::require_nonempty("artifact_id", artifact_id)?;
    let expected_sha256 = expected_sha256.into();
    akort_proto::validate_sha256("expected_sha256", &expected_sha256)?;
    Ok(v1::FetchArtifactRequest {
        target: Some(target),
        artifact_id,
        expected_sha256,
        offset,
    })
}

pub fn list_transcript_bounded_request(
    window: v1::Window,
    bounds: v1::TranscriptReadBounds,
) -> Result<v1::ListTranscriptRequest, ClientError> {
    let target = window.target.as_ref();
    let thread_id = target
        .and_then(|t| t.thread_id.as_deref())
        .filter(|id| !id.trim().is_empty());
    let entity_id = target
        .and_then(|t| t.entity_id.as_deref())
        .filter(|id| !id.trim().is_empty());
    if thread_id.is_some() == entity_id.is_some() {
        return Err(ClientError::InvalidArgument(
            "exactly one non-empty window.target.thread_id or window.target.entity_id is required"
                .into(),
        ));
    }
    akort_proto::validate_transcript_read(&bounds)?;
    Ok(v1::ListTranscriptRequest {
        window: Some(window),
        bounds: Some(bounds),
    })
}

/// `client_request_id` is the one that launched the login; without a `code` the call only reports.
pub fn continue_account_login_request(
    target: v1::Target,
    client_request_id: impl Into<String>,
    mut code: Option<Zeroizing<String>>,
) -> Result<v1::ContinueAccountLoginRequest, ClientError> {
    let mut request = v1::ContinueAccountLoginRequest {
        target: Some(target),
        client_request_id: client_request_id.into(),
        code: code.as_mut().map(|code| std::mem::take(&mut **code)),
    };
    if let Err(refused) = akort_proto::validate_continue_account_login(&request) {
        request.code.zeroize();
        return Err(refused.into());
    }
    Ok(request)
}

pub fn mint_bridge_token_request(
    meta: Option<v1::CommandMeta>,
    profile_id: impl Into<String>,
    ttl_secs: Option<u32>,
) -> Result<v1::MintBridgeTokenRequest, ClientError> {
    if ttl_secs == Some(0) {
        return Err(ClientError::InvalidArgument(
            "ttl_secs must be at least 1".into(),
        ));
    }
    let profile_id = crate::command::require_nonempty("profile_id", profile_id)?;
    if profile_id.contains([':', '\0']) {
        return Err(invalid_argument("profile_id must not contain ':' or NUL"));
    }
    Ok(v1::MintBridgeTokenRequest {
        meta,
        profile_id,
        ttl_secs,
    })
}

pub fn get_update_status_request(target: v1::Target) -> v1::GetUpdateStatusRequest {
    v1::GetUpdateStatusRequest {
        target: Some(target),
    }
}

pub fn get_resource_usage_request() -> v1::GetResourceUsageRequest {
    v1::GetResourceUsageRequest {}
}

pub fn get_model_approval_policy_request(
    target: v1::Target,
    role_key: impl Into<String>,
    model_key: impl Into<String>,
) -> Result<v1::GetModelApprovalPolicyRequest, ClientError> {
    Ok(v1::GetModelApprovalPolicyRequest {
        target: Some(target),
        role_key: crate::command::require_nonempty("role_key", role_key)?,
        model_key: crate::command::require_nonempty("model_key", model_key)?,
    })
}

pub fn list_review_guide_request(
    window: v1::Window,
    pr_id: impl Into<String>,
) -> Result<v1::ListReviewGuideRequest, ClientError> {
    Ok(v1::ListReviewGuideRequest {
        window: Some(window),
        pr_id: crate::command::require_nonempty("pr_id", pr_id)?,
    })
}

pub fn list_import_items_request(
    window: v1::Window,
    manifest_ref: v1::Ref,
) -> Result<v1::ListImportItemsRequest, ClientError> {
    Ok(v1::ListImportItemsRequest {
        window: Some(window),
        manifest_ref: Some(crate::command::require_ref_kind(
            "manifest_ref",
            manifest_ref,
            &["imports"],
        )?),
    })
}

pub fn list_account_sources_request(window: v1::Window) -> v1::ListAccountSourcesRequest {
    v1::ListAccountSourcesRequest {
        window: Some(window),
        ..Default::default()
    }
}

pub fn list_thread_read_grants_request(window: v1::Window) -> v1::ListThreadReadGrantsRequest {
    v1::ListThreadReadGrantsRequest {
        window: Some(window),
    }
}

pub fn list_tab_bindings_request(window: v1::Window) -> v1::ListTabBindingsRequest {
    v1::ListTabBindingsRequest {
        window: Some(window),
    }
}

pub fn list_scheduled_tasks_request(
    window: v1::Window,
    project_id: Option<String>,
    scheduled_task_id: Option<String>,
    enabled_only: Option<bool>,
) -> v1::ListScheduledTasksRequest {
    v1::ListScheduledTasksRequest {
        window: Some(window),
        project_id,
        scheduled_task_id,
        enabled_only,
    }
}

pub fn get_project_request(target: v1::Target) -> Result<v1::GetProjectRequest, ClientError> {
    let project_id = target
        .project_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| invalid_argument("target.project_id is required"))?;
    bounded_text("target.project_id", project_id, MAX_UPLOAD_SCOPE_ID_BYTES)?;
    Ok(v1::GetProjectRequest {
        target: Some(target),
    })
}

pub fn list_project_records_request(
    window: v1::Window,
    archive_filter: Option<v1::ProjectArchiveFilter>,
) -> v1::ListProjectRecordsRequest {
    v1::ListProjectRecordsRequest {
        window: Some(window),
        archive_filter: archive_filter.map(|value| value as i32),
    }
}

pub fn get_project_favicon_request(
    target: v1::Target,
) -> Result<v1::GetProjectFaviconRequest, ClientError> {
    let project_id = target
        .project_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| invalid_argument("target.project_id is required"))?;
    bounded_text("target.project_id", project_id, MAX_UPLOAD_SCOPE_ID_BYTES)?;
    Ok(v1::GetProjectFaviconRequest {
        target: Some(target),
    })
}
fn pascal_case(snake: &str) -> String {
    snake
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_ascii_uppercase().to_string() + chars.as_str()
            })
        })
        .collect()
}

macro_rules! define_grpc_path {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        /// The full gRPC path (`/akort.v1.<Service>/<Rpc>`) of a snake_case unary RPC, derived from the
        /// generated clients. Signed envelopes and read proofs carry exactly this string.
        pub fn grpc_path(rpc: &str) -> Option<String> {
            match rpc {
                $($( stringify!($method) => Some(format!(
                    "/{}.{}/{}",
                    akort_proto::PACKAGE,
                    stringify!($client).trim_end_matches("Client"),
                    pascal_case(stringify!($method)),
                )), )*)*
                _ => extended_grpc_path(rpc),
            }
        }
    };
}
for_each_unary_rpc!(define_grpc_path);

macro_rules! define_extended_grpc_path {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        /// The full gRPC path of an extended unary RPC by its trait method name.
        fn extended_grpc_path(rpc: &str) -> Option<String> {
            match rpc {
                $($( stringify!($method) => Some(format!(
                    "/{}.{}/{}",
                    akort_proto::PACKAGE,
                    stringify!($client).trim_end_matches("Client"),
                    pascal_case(stringify!($rpc)),
                )), )*)*
                _ => None,
            }
        }
    };
}
for_each_extended_unary_rpc!(define_extended_grpc_path);

macro_rules! define_extended_trait_methods {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, _request: v1::$req) -> Rpc<v1::$resp> {
                unsupported(stringify!($method))
            }
        )*)*
    };
}

macro_rules! define_client_trait {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        /// One method per generated unary RPC plus `sync_events`; `BackendMode` picks the implementation once.
        pub trait AkortClient: Send + Sync + 'static {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp>;
            )*)*

            for_each_extended_unary_rpc!(define_extended_trait_methods);

            /// Bidirectional SyncEvents; dropping the outbound sender closes only this stream, never an agent.
            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound>;

            /// Authenticated server-streaming fetch of out-of-band artifact bytes with strict byte caps.
            fn fetch_artifact(&self, _request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                unsupported("fetch_artifact")
            }

            /// Owner-side offer creation (`CreatePairingOffer`).
            fn create_pairing_offer(
                &self,
                _request: v1::CreatePairingOfferRequest,
            ) -> Rpc<v1::CreatePairingOfferResponse> {
                unsupported("create_pairing_offer")
            }

            /// Joiner-side SPAKE2 pairing (`PairStart` then `PairFinish`) from a QR payload or typed code, in one
            /// shot: it enrols without showing the origin's context. Interactive UIs must use the two-step
            /// `GrpcTransport::pair_start_at` / `pair_via_coordination_start` and confirm before `finish`.
            fn pair_with_offer(&self, _offer: PairingInput) -> Rpc<v1::PairingResult> {
                unsupported("pair_with_offer")
            }

            fn get_host_pins(&self, _request: v1::GetHostPinsRequest) -> Rpc<v1::GetHostPinsResponse> {
                unsupported("get_host_pins")
            }

            /// Relays a device-signed command through a gateway (`ForwardSignedCommand`).
            fn forward_signed_command(&self, _envelope: v1::ForwardedCommandEnvelope) -> Rpc<v1::Receipt> {
                unsupported("forward_signed_command")
            }

            fn issue_read_challenge(
                &self,
                _request: v1::IssueReadChallengeRequest,
            ) -> Rpc<v1::IssueReadChallengeResponse> {
                unsupported("issue_read_challenge")
            }

            /// Sets the operator's ordered route list for a remote environment; the dialer never reorders it.
            fn set_remote_route(&self, _route: RemoteRoute) -> Rpc<()> {
                unsupported("set_remote_route")
            }

            /// Tears the connection down for good: live calls and streams fail and nothing redials. Backends
            /// that hold no network connection keep the no-op.
            fn shutdown(&self) {}
        }
    };
}
for_each_unary_rpc!(define_client_trait);

/// Wraps a client and counts `shutdown` calls; lets hosts' tests prove a closed session reached the transport.
#[cfg(feature = "test-support")]
pub struct ShutdownProbe {
    inner: std::sync::Arc<dyn AkortClient>,
    shutdowns: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    notify: Option<std::sync::mpsc::Sender<()>>,
}

#[cfg(feature = "test-support")]
impl ShutdownProbe {
    pub fn new(
        inner: std::sync::Arc<dyn AkortClient>,
        shutdowns: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Self {
        Self {
            inner,
            shutdowns,
            notify: None,
        }
    }

    /// Also sends `()` on `notify` at every `shutdown`, for tests that wait on it instead of polling.
    pub fn notifying(mut self, notify: std::sync::mpsc::Sender<()>) -> Self {
        self.notify = Some(notify);
        self
    }
}

#[cfg(feature = "test-support")]
macro_rules! forward_extended_to_inner {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.inner.$method(request)
            }
        )*)*
    };
}

#[cfg(feature = "test-support")]
macro_rules! impl_shutdown_probe {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for ShutdownProbe {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.inner.$method(request)
                }
            )*)*

            for_each_extended_unary_rpc!(forward_extended_to_inner);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.inner.fetch_artifact(request)
            }

            fn create_pairing_offer(
                &self,
                request: v1::CreatePairingOfferRequest,
            ) -> Rpc<v1::CreatePairingOfferResponse> {
                self.inner.create_pairing_offer(request)
            }

            fn pair_with_offer(&self, offer: PairingInput) -> Rpc<v1::PairingResult> {
                self.inner.pair_with_offer(offer)
            }

            fn get_host_pins(&self, request: v1::GetHostPinsRequest) -> Rpc<v1::GetHostPinsResponse> {
                self.inner.get_host_pins(request)
            }

            fn forward_signed_command(&self, envelope: v1::ForwardedCommandEnvelope) -> Rpc<v1::Receipt> {
                self.inner.forward_signed_command(envelope)
            }

            fn issue_read_challenge(
                &self,
                request: v1::IssueReadChallengeRequest,
            ) -> Rpc<v1::IssueReadChallengeResponse> {
                self.inner.issue_read_challenge(request)
            }

            fn set_remote_route(&self, route: RemoteRoute) -> Rpc<()> {
                self.inner.set_remote_route(route)
            }

            fn shutdown(&self) {
                self.shutdowns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if let Some(notify) = &self.notify {
                    let _ = notify.send(());
                }
                self.inner.shutdown();
            }
        }
    };
}
#[cfg(feature = "test-support")]
for_each_unary_rpc!(impl_shutdown_probe);

#[cfg(test)]
pub(crate) mod idle;

#[cfg(test)]
mod tests;
