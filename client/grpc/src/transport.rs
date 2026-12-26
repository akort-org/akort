use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::grpc::{
    GrpcAuth, UNIX_SOCKET_FILE, named_pipe_name, sibling_token_path, unix_socket_path,
    windows_pipe_name_for_sid,
};
use crate::identity::{DEFAULT_DESKTOP_DEVICE_ID, DEFAULT_OWNER_ACTOR};
use crate::mesh::{
    CoordPeer, MeshError, MeshPins, connect_coord, connect_coord_with_tls, connect_grpc_tls,
    require_loopback,
};
use crate::shadow::{ShadowBackend, ShadowControls};
use crate::{AkortClient, ClientError, DeviceSigner, GrpcTransport};

/// Selects the single `AkortClient` implementation at construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendMode {
    Shadow,
    /// Plaintext h2; only loopback hosts are accepted (S1 `InsecureListener`).
    Grpc {
        endpoint: String,
    },
    Unix {
        path: PathBuf,
    },
    /// A local Windows named pipe, normalized to `\\.\pipe\<name>`; remote pipes are refused at parse.
    NamedPipe {
        name: String,
    },
    /// S1 direct: pinned TLS 1.3 to `authority` (`host:port`). `pins` and the paired `device` (which proves
    /// every subscribe) come from pairing; either `None` fails closed.
    GrpcTls {
        authority: String,
        pins: Option<MeshPins>,
        device: Option<DeviceSigner>,
    },
    /// S1 Mode 2: Noise IK through the coordination relay at `tunnel_url` (`wss://…`).
    Coord {
        tunnel_url: String,
        peer: Option<CoordPeer>,
        /// Trust for a relay behind a private CA; `None` uses the webpki roots.
        tls: Option<RelayTls>,
    },
}

/// A caller-supplied relay TLS config: equal only to itself (pointer identity) and never printed.
#[derive(Clone)]
pub struct RelayTls(pub Arc<rustls::ClientConfig>);

impl PartialEq for RelayTls {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RelayTls {}

impl std::fmt::Debug for RelayTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RelayTls(..)")
    }
}

impl BackendMode {
    /// Builds the local daemon Unix domain socket endpoint inside `state_dir`.
    pub fn local_unix(state_dir: &Path) -> Self {
        Self::Unix {
            path: state_dir.join(UNIX_SOCKET_FILE),
        }
    }

    /// Builds a local Windows named pipe backend from a full `\\.\pipe\<name>` path; validated at connect.
    pub fn local_named_pipe(name: impl Into<String>) -> Self {
        Self::NamedPipe { name: name.into() }
    }

    /// The per-user daemon pipe `\\.\pipe\akortd-<SID>` for a string SID such as `S-1-5-21-…`.
    pub fn local_named_pipe_for_sid(sid: &str) -> Result<Self, ClientError> {
        Ok(Self::NamedPipe {
            name: windows_pipe_name_for_sid(sid)?,
        })
    }

    /// The platform's local daemon IPC: the UDS in `state_dir` on Unix, the per-user SID pipe on Windows.
    pub fn local_ipc(state_dir: &Path) -> Result<Self, ClientError> {
        #[cfg(unix)]
        {
            Ok(Self::local_unix(state_dir))
        }
        #[cfg(windows)]
        {
            let _ = state_dir;
            Ok(Self::NamedPipe {
                name: crate::grpc::default_named_pipe_name()?,
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = state_dir;
            Err(ClientError::InvalidArgument(
                "local IPC unsupported on this platform".into(),
            ))
        }
    }

    /// Parses `--backend shadow|unix:///path|npipe://name|grpc://loopback:port|grpcs://host:port|coord+wss://relay/v1/tunnel`; pins come from pairing.
    pub fn parse(flag: &str) -> Result<Self, ClientError> {
        let flag = flag.trim();
        if flag == "shadow" {
            return Ok(Self::Shadow);
        }
        if let Some(path) = unix_socket_path(flag)? {
            return Ok(Self::Unix { path });
        }
        if let Some(name) = named_pipe_name(flag)? {
            return Ok(Self::NamedPipe { name });
        }
        if flag.starts_with("grpc://") {
            require_loopback(flag)?;
            return Ok(Self::Grpc {
                endpoint: flag.to_owned(),
            });
        }
        if let Some(authority) = flag.strip_prefix("grpcs://") {
            let authority = authority.trim_end_matches('/');
            if authority.is_empty() || authority.contains('/') {
                return Err(MeshError::Endpoint(flag.to_owned()).into());
            }
            return Ok(Self::GrpcTls {
                authority: authority.to_owned(),
                pins: None,
                device: None,
            });
        }
        if let Some(url) = flag.strip_prefix("coord+") {
            if !url.starts_with("wss://") || url.len() == "wss://".len() {
                return Err(MeshError::Endpoint(flag.to_owned()).into());
            }
            return Ok(Self::Coord {
                tunnel_url: url.to_owned(),
                peer: None,
                tls: None,
            });
        }
        Err(ClientError::InvalidArgument(format!(
            "expected `shadow`, `unix:///path/to/akortd.sock`, `npipe://akortd-<SID>`, `grpc://loopback:port`, `grpcs://host:port` or `coord+wss://relay/v1/tunnel`, got `{flag}`"
        )))
    }

    /// Connects this backend, loading `token_file` or a sibling `session.token` for UDS.
    pub async fn connect_with_token_file(
        self,
        token_file: Option<&Path>,
        actor: &str,
        device_id: &str,
    ) -> Result<ConnectedClient, ClientError> {
        let auth = self.load_auth(token_file, actor, device_id)?;
        connect_with_auth(self, auth).await
    }

    pub(crate) fn load_auth(
        &self,
        token_file: Option<&Path>,
        actor: &str,
        device_id: &str,
    ) -> Result<Option<GrpcAuth>, ClientError> {
        Ok(match (self, token_file) {
            (Self::Shadow, _) => Some(GrpcAuth::new(actor, device_id, "")),
            (_, Some(path)) => Some(GrpcAuth::from_token_file(path, actor, device_id)?),
            (Self::Unix { path }, None) => match sibling_token_path(path) {
                Some(sibling) if sibling.exists() => {
                    Some(GrpcAuth::from_token_file(&sibling, actor, device_id)?)
                }
                _ => None,
            },
            (
                Self::Grpc { .. }
                | Self::GrpcTls { .. }
                | Self::Coord { .. }
                | Self::NamedPipe { .. },
                None,
            ) => None,
        })
    }

    /// The transport endpoint of a local IPC backend; `None` for every other backend.
    pub(crate) fn local_ipc_endpoint(&self) -> Result<Option<String>, ClientError> {
        match self {
            Self::Unix { path } => Ok(Some(format!("unix://{}", path.display()))),
            Self::NamedPipe { name } => named_pipe_name(name)?.map(Some).ok_or_else(|| {
                ClientError::InvalidArgument(format!("not a local named pipe: {name}"))
            }),
            Self::Shadow | Self::Grpc { .. } | Self::GrpcTls { .. } | Self::Coord { .. } => {
                Ok(None)
            }
        }
    }
}

/// A connected backend. `shadow` is present only for the in-memory peer and never in production RPCs.
#[derive(Clone)]
pub struct ConnectedClient {
    pub client: Arc<dyn AkortClient>,
    pub shadow: Option<ShadowControls>,
    /// Pinned TLS only: the host's pins from the connect-time refresh, already verified against the
    /// paired origin and installed into the link; `None` when that refresh failed or did not apply.
    pub host_pins: Option<crate::v1::HostPins>,
    /// `GrpcTls` and `Coord` only: the live link behind the client, for its binding.
    pub mesh: Option<crate::mesh::MeshLink>,
}

impl ConnectedClient {
    /// IK handshake hash of the Mode 2 connection in use now; `None` for every other transport.
    pub fn mesh_handshake_hash(&self) -> Option<[u8; 32]> {
        self.mesh
            .as_ref()
            .and_then(crate::mesh::MeshLink::handshake_hash)
    }
}

/// Constructs the backend for `mode` with optional per-request gRPC auth headers.
pub async fn connect_with_auth(
    mode: BackendMode,
    auth: Option<GrpcAuth>,
) -> Result<ConnectedClient, ClientError> {
    match mode {
        BackendMode::Shadow => {
            let (mut backend, controls) = ShadowBackend::atlas();
            if let Some(auth) = auth
                && !auth.device_id.is_empty()
            {
                backend = backend.with_device_id(auth.device_id);
            }
            Ok(ConnectedClient {
                client: Arc::new(backend),
                shadow: Some(controls),
                host_pins: None,
                mesh: None,
            })
        }
        BackendMode::Grpc { endpoint } => Ok(ConnectedClient {
            client: Arc::new(GrpcTransport::lazy_with_auth(&endpoint, auth)?),
            shadow: None,
            host_pins: None,
            mesh: None,
        }),
        BackendMode::GrpcTls {
            authority,
            pins,
            device,
        } => {
            let pins = pins.ok_or(MeshError::NotPaired("no SPKI pins for this host"))?;
            let device = device.ok_or(MeshError::NotPaired("no paired device identity"))?;
            let (channel, link) = connect_grpc_tls(&authority, &pins).await?;
            let transport = GrpcTransport::from_channel(
                channel,
                format!("grpcs://{authority}"),
                auth,
                link.clone(),
            )
            .with_device(device);
            // Best effort: a host that is slow or refuses `GetHostPins` still connects on its valid pins;
            // a covered rotation it serves later is recovered on demand (S1).
            let host_pins = transport.refresh_host_pins().await.ok().flatten();
            Ok(ConnectedClient {
                client: Arc::new(transport),
                shadow: None,
                host_pins,
                mesh: Some(link),
            })
        }
        BackendMode::Coord {
            tunnel_url,
            peer,
            tls,
        } => {
            let peer = peer.ok_or(MeshError::NotPaired("no Mode 2 peer pins"))?;
            let (channel, link) = match tls {
                Some(RelayTls(tls)) => connect_coord_with_tls(&tunnel_url, &peer, tls).await?,
                None => connect_coord(&tunnel_url, &peer).await?,
            };
            let transport = GrpcTransport::from_channel(
                channel,
                format!("coord+{tunnel_url}"),
                auth,
                link.clone(),
            )
            .with_device(peer.device);
            Ok(ConnectedClient {
                client: Arc::new(transport),
                shadow: None,
                host_pins: None,
                mesh: Some(link),
            })
        }
        BackendMode::Unix { .. } | BackendMode::NamedPipe { .. } => {
            let endpoint = mode
                .local_ipc_endpoint()?
                .ok_or_else(|| ClientError::InvalidArgument("not a local IPC backend".into()))?;
            Ok(ConnectedClient {
                client: Arc::new(GrpcTransport::connect_with_auth(&endpoint, auth).await?),
                shadow: None,
                host_pins: None,
                mesh: None,
            })
        }
    }
}

/// Constructs the backend for `mode`. A gRPC endpoint that is down never falls back to Shadow.
pub async fn connect(mode: BackendMode) -> Result<ConnectedClient, ClientError> {
    mode.connect_with_token_file(None, DEFAULT_OWNER_ACTOR, DEFAULT_DESKTOP_DEVICE_ID)
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_mode_parses_shadow_unix_and_grpc() {
        assert_eq!(BackendMode::parse("shadow").unwrap(), BackendMode::Shadow);
        assert_eq!(
            BackendMode::parse("unix:///tmp/akort/akortd.sock").unwrap(),
            BackendMode::Unix {
                path: PathBuf::from("/tmp/akort/akortd.sock"),
            }
        );
        assert_eq!(
            BackendMode::local_unix(Path::new("/var/lib/akort")),
            BackendMode::Unix {
                path: PathBuf::from("/var/lib/akort/akortd.sock"),
            }
        );
        assert_eq!(
            BackendMode::parse("grpc://127.0.0.1:50051").unwrap(),
            BackendMode::Grpc {
                endpoint: "grpc://127.0.0.1:50051".to_owned(),
            }
        );
        assert!(BackendMode::parse("unix://").is_err());
        assert!(BackendMode::parse("unix://@abstract").is_err());
        assert!(BackendMode::parse("http://127.0.0.1:50051").is_err());
    }

    #[test]
    fn backend_mode_parses_tls_and_coord_and_refuses_remote_plaintext() {
        assert_eq!(
            BackendMode::parse("grpcs://akort.example:7443").unwrap(),
            BackendMode::GrpcTls {
                authority: "akort.example:7443".to_owned(),
                pins: None,
                device: None,
            }
        );
        assert_eq!(
            BackendMode::parse("coord+wss://relay.example/v1/tunnel").unwrap(),
            BackendMode::Coord {
                tunnel_url: "wss://relay.example/v1/tunnel".to_owned(),
                peer: None,
                tls: None,
            }
        );
        for ok in ["grpc://localhost:1", "grpc://[::1]:1", "grpc://127.0.0.2:1"] {
            assert!(BackendMode::parse(ok).is_ok(), "{ok}");
        }
        for insecure in ["grpc://10.0.0.5:50051", "grpc://akort.example:50051"] {
            assert!(
                matches!(BackendMode::parse(insecure), Err(ClientError::InvalidArgument(m)) if m.contains("plaintext")),
                "{insecure}"
            );
        }
        assert!(BackendMode::parse("coord+ws://relay.example/v1/tunnel").is_err());
        assert!(BackendMode::parse("grpcs://").is_err());
    }

    #[test]
    fn backend_mode_parses_local_named_pipes() {
        let expected = BackendMode::local_named_pipe(r"\\.\pipe\akortd-S-1-5-21-7");
        for flag in [
            "npipe://akortd-S-1-5-21-7",
            "pipe://akortd-S-1-5-21-7",
            r"\\.\pipe\akortd-S-1-5-21-7",
            " npipe:////./pipe/akortd-S-1-5-21-7 ",
        ] {
            assert_eq!(BackendMode::parse(flag).unwrap(), expected, "{flag}");
        }
        for bad in [
            r"\\server\pipe\akortd",
            "npipe:////server/pipe/akortd",
            "npipe://",
            r"\\.\pipe\",
            "npipe://../akortd",
            r"\\.\pipe\a\..\b",
        ] {
            assert!(
                matches!(
                    BackendMode::parse(bad),
                    Err(ClientError::InvalidArgument(_))
                ),
                "{bad}"
            );
        }
        assert!(matches!(
            BackendMode::parse("tcp://127.0.0.1:1"),
            Err(ClientError::InvalidArgument(m)) if m.contains("npipe://")
        ));
    }

    #[test]
    fn local_named_pipe_for_sid_is_sid_scoped_and_validated() {
        assert_eq!(
            BackendMode::local_named_pipe_for_sid("S-1-5-21-7").unwrap(),
            BackendMode::local_named_pipe(r"\\.\pipe\akortd-S-1-5-21-7")
        );
        assert!(matches!(
            BackendMode::local_named_pipe_for_sid(r"S-1-5\..\x"),
            Err(ClientError::InvalidArgument(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn local_ipc_is_the_state_dir_socket_on_unix() {
        let dir = Path::new("/var/lib/akort");
        assert_eq!(
            BackendMode::local_ipc(dir).unwrap(),
            BackendMode::local_unix(dir)
        );
    }

    #[cfg(windows)]
    #[test]
    fn local_ipc_is_the_current_user_sid_pipe_on_windows() {
        let BackendMode::NamedPipe { name } =
            BackendMode::local_ipc(Path::new("C:/akort")).unwrap()
        else {
            panic!("expected a named pipe");
        };
        assert!(name.starts_with(r"\\.\pipe\akortd-S-1-"), "{name}");
        assert_eq!(
            named_pipe_name(&name).unwrap().as_deref(),
            Some(name.as_str())
        );
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn named_pipe_backend_fails_closed_off_windows() {
        for mode in [
            BackendMode::local_named_pipe(r"\\.\pipe\akortd-S-1-5-18"),
            BackendMode::parse("npipe://akortd-S-1-5-18").unwrap(),
        ] {
            assert!(matches!(
                connect_with_auth(mode.clone(), None).await.err(),
                Some(ClientError::InvalidArgument(m)) if m.contains("only supported on Windows")
            ));
            assert!(matches!(
                mode.connect_with_token_file(None, DEFAULT_OWNER_ACTOR, DEFAULT_DESKTOP_DEVICE_ID)
                    .await
                    .err(),
                Some(ClientError::InvalidArgument(_))
            ));
        }
        for unvalidated in ["akortd", r"\\server\pipe\akortd"] {
            assert!(matches!(
                connect_with_auth(BackendMode::local_named_pipe(unvalidated), None)
                    .await
                    .err(),
                Some(ClientError::InvalidArgument(_))
            ));
        }
    }

    #[tokio::test]
    async fn plaintext_to_non_loopback_and_unpaired_modes_fail_closed() {
        let remote = BackendMode::Grpc {
            endpoint: "grpc://192.0.2.1:50051".to_owned(),
        };
        assert!(matches!(
            connect_with_auth(remote, None).await.err(),
            Some(ClientError::InvalidArgument(_))
        ));
        for unpaired in [
            BackendMode::parse("grpcs://127.0.0.1:1").unwrap(),
            BackendMode::parse("coord+wss://127.0.0.1:1/v1/tunnel").unwrap(),
        ] {
            assert!(matches!(
                connect_with_auth(unpaired, None).await.err(),
                Some(ClientError::Unauthorized(_))
            ));
        }
    }
}
