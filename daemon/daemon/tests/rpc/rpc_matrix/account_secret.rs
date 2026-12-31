#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use akort_accounts::upstream_identity::UpstreamIdentity;
use akort_daemon_kernel::ipc::{UNIX_SOCKET_FILE, bind_uds, bridge_token_path};
use akort_daemon_kernel::login_files::{
    CandidateFolder, LoginConflict, LoginFiles, LoginLayout, LoginStyle, SideFile,
};
use akort_daemon_kernel::mesh::{
    ChannelBinding, ConnCtx, DeviceGrant, Locality, MeshPeer, PeerPin, Scope, ScopeSet,
    SecretVault, Transport, insert_device_key, pin_peer,
};
use akort_daemon_kernel::provider_catalog::{EndpointRules, ProviderCatalog};
use akort_daemon_mesh::credentials::CredentialConfig;
use akort_daemon_routing::routing::provider_port::{AccountProviders, KeylessEntry};
use akort_daemon_runtime::server::{
    AkortService, CREDENTIAL_HEADER, serve_unix_listener_with_shutdown,
};
use akort_rpc::v1::routing_service_server::RoutingService;
use hyper_util::rt::TokioIo;
use tonic::Request;
use tonic::metadata::MetadataValue;
use tonic::service::Interceptor;

use super::*;

const ACCOUNT_ID: &str = "cliproxy-acct";
const PEER_ENV_ID: &str = "env-peer-secret-test";
const OWNER_UDS_KEY: &str = "sk-test-owner-uds-9f2a7c4b1e8d";
const REFUSED_TCP_KEY: &str = "sk-test-owner-tcp-3a1b5c7d9e0f";
const REFUSED_PHONE_TCP_KEY: &str = "sk-test-phone-tcp-4b2c6d8e0f1a";
const REFUSED_PHONE_TLS_KEY: &str = "sk-test-phone-tls-5c3d7e9f1a2b";
const REFUSED_AGENT_KEY: &str = "sk-test-agent-uds-6d4e8f0a2b3c";
const REFUSED_BRIDGE_KEY: &str = "sk-test-bridge-uds-7e5f9a1b3c4d";
const REFUSED_PEER_KEY: &str = "sk-test-peer-mesh-8f6a0b2c4d5e";
const INVALID_KEY: &str = "sk-test-invalid-bad-1a2b3c4d5e6f";

struct ShortDir(PathBuf);

impl ShortDir {
    fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let path = std::env::temp_dir().join(format!("ak-sec-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(&path).expect("create short dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ShortDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct CliproxyPort {
    inner: Arc<dyn AccountProviders>,
    catalog: Arc<ProviderCatalog>,
}

impl CliproxyPort {
    fn new() -> Self {
        let inner = akort_daemon_harness::test_support::account_port();
        let mut entries = inner.catalog().entries().to_vec();
        for entry in &mut entries {
            if entry.meta.account_key == "claude" {
                entry.endpoint = Some(EndpointRules {
                    accepts_stored_key: false,
                    custom: false,
                    cliproxy: true,
                });
            }
        }
        let catalog = Arc::new(ProviderCatalog::new(entries).expect("distinct provider keys"));
        Self { inner, catalog }
    }
}

impl AccountProviders for CliproxyPort {
    fn catalog(&self) -> &Arc<ProviderCatalog> {
        &self.catalog
    }

    fn login_layout(&self, provider: &str) -> Option<&'static LoginLayout> {
        self.inner.login_layout(provider)
    }

    fn login_candidates(&self, provider: &str) -> &'static [CandidateFolder] {
        self.inner.login_candidates(provider)
    }

    fn check_login(&self, provider: &str, files: &LoginFiles) -> Result<(), &'static str> {
        self.inner.check_login(provider, files)
    }

    fn side_files(&self, provider: &str) -> &'static [SideFile] {
        self.inner.side_files(provider)
    }

    fn identify(
        &self,
        provider: &str,
        files: &LoginFiles,
        side: Option<&[u8]>,
    ) -> Result<Vec<UpstreamIdentity>, LoginConflict> {
        self.inner.identify(provider, files, side)
    }

    fn login_style(&self, provider: &str) -> Option<LoginStyle> {
        self.inner.login_style(provider)
    }

    fn login_command(
        &self,
        provider: &str,
        home: &Path,
    ) -> Option<Result<LocalLoginCommand, String>> {
        self.inner.login_command(provider, home)
    }

    fn login_blocker(&self, provider: &str) -> Option<String> {
        self.inner.login_blocker(provider)
    }

    fn keyless(&self, provider: &str) -> Option<KeylessEntry> {
        self.inner.keyless(provider)
    }
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn contains_bytes(haystack: &[u8], needle: &str) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle.as_bytes())
}

fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read state dir") {
        let path = entry.expect("dir entry").path();
        let kind = std::fs::symlink_metadata(&path).expect("stat").file_type();
        if kind.is_dir() {
            collect_files(&path, out);
        } else if kind.is_file() {
            out.push(path);
        }
    }
}

async fn connect_uds(socket: &Path) -> Channel {
    let socket = socket.to_path_buf();
    let endpoint = tonic::transport::Endpoint::try_from("http://[::]:50051").expect("endpoint");
    let connect =
        endpoint.connect_with_connector(tower::service_fn(move |_: tonic::transport::Uri| {
            let socket = socket.clone();
            async move {
                let stream = tokio::net::UnixStream::connect(socket).await?;
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        }));
    tokio::time::timeout(CALL_DEADLINE, connect)
        .await
        .expect("uds connect within deadline")
        .expect("connect uds")
}

fn store_req(kind: Option<v1::AccountSecretKind>, secret: &str) -> v1::StoreAccountSecretRequest {
    v1::StoreAccountSecretRequest {
        provider_key: "claude".into(),
        source_id: ACCOUNT_ID.into(),
        kind: kind.map(|kind| kind as i32),
        secret: secret.as_bytes().to_vec(),
    }
}

#[tokio::test]
async fn store_account_secret_allows_only_owner_on_local_ipc_and_never_leaks_keys() {
    let log = LogBuffer::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _capture = tracing::subscriber::set_default(subscriber);

    let dir = ShortDir::new();
    let vault = common::mesh::MemoryVault::new();
    let config = DaemonConfig::new(dir.path())
        .with_clock(clock())
        .with_account_providers(Arc::new(CliproxyPort::new()))
        .with_credentials(CredentialConfig {
            vault: Some(vault.clone()),
            token_endpoint: None,
        })
        .with_atlas_seed();
    let daemon = AkortDaemon::open(config).expect("open daemon");

    let phone_key = ed25519_dalek::SigningKey::from_bytes(&[3; 32]);
    let phone_grant = DeviceGrant {
        device_id: ids::DEVICE_PHONE.into(),
        principal_id: owner().principal,
        ed25519_pub: phone_key.verifying_key().to_bytes(),
        x25519_pub: [9; 32],
        scopes: ScopeSet::of(&Scope::ALL),
        revoked: false,
    };
    let peer_static = [7; 32];
    let peer_pin = PeerPin {
        env_id: PEER_ENV_ID.into(),
        ed25519_pub: [5; 32],
        noise_x25519_pub: peer_static,
        sealing_x25519_pub: [6; 32],
        revoked: false,
    };
    tokio::time::timeout(
        CALL_DEADLINE,
        daemon.host(move |tx| {
            let mut phone = tx
                .get::<v1::Device>(ids::DEVICE_PHONE)
                .cloned()
                .expect("seeded phone");
            phone.principal_id = phone_grant.principal_id.clone();
            tx.put(phone);
            assert!(insert_device_key(tx, &phone_grant, b"cert", 0)?);
            pin_peer(tx, &peer_pin, 0)?;
            Ok(())
        }),
    )
    .await
    .expect("seed callers within deadline")
    .expect("host")
    .expect("seed phone and peer");

    let live = Live::start(daemon.clone()).await;
    let socket = dir.path().join(UNIX_SOCKET_FILE);
    let uds_listener = bind_uds(&socket).await.expect("bind uds");
    let (uds_stop, uds_stopped) = tokio::sync::oneshot::channel::<()>();
    let uds_server = tokio::spawn(serve_unix_listener_with_shutdown(
        uds_listener,
        daemon.clone(),
        async move {
            let _ = uds_stopped.await;
        },
    ));
    let uds = connect_uds(&socket).await;

    let tcp_owner = tokio::time::timeout(
        CALL_DEADLINE,
        live.routing(&live.owner()).store_account_secret(store_req(
            Some(v1::AccountSecretKind::Management),
            REFUSED_TCP_KEY,
        )),
    )
    .await
    .expect("owner tcp answers within deadline");
    assert_code(tcp_owner, Code::PermissionDenied, "owner over loopback TCP");
    assert_eq!(vault.len(), 0);

    let phone_tcp = tokio::time::timeout(
        CALL_DEADLINE,
        live.routing(&Caller::phone())
            .store_account_secret(store_req(
                Some(v1::AccountSecretKind::Management),
                REFUSED_PHONE_TCP_KEY,
            )),
    )
    .await
    .expect("phone tcp answers within deadline");
    assert_code(phone_tcp, Code::PermissionDenied, "phone over loopback TCP");
    assert_eq!(vault.len(), 0);

    let service = AkortService::new(daemon.clone());
    let mut phone_caller = Caller::phone();
    let signed_phone = phone_caller.call(Request::new(())).expect("phone headers");
    let (metadata, extensions, ()) = signed_phone.into_parts();
    let mut phone_tls_req = Request::from_parts(
        metadata,
        extensions,
        store_req(
            Some(v1::AccountSecretKind::Management),
            REFUSED_PHONE_TLS_KEY,
        ),
    );
    phone_tls_req.extensions_mut().insert(ConnCtx {
        locality: Locality::Remote,
        transport: Transport::Tls,
        binding: ChannelBinding::TlsExporter([1; 32]),
        mesh_peer: None,
        device_static: None,
    });
    let phone_tls = tokio::time::timeout(
        CALL_DEADLINE,
        RoutingService::store_account_secret(&service, phone_tls_req),
    )
    .await
    .expect("phone tls answers within deadline");
    assert_code(
        phone_tls,
        Code::PermissionDenied,
        "paired phone with all scopes over TLS",
    );
    assert_eq!(vault.len(), 0);

    let agent = Agent::mint(&daemon, ids::AGENT_COORDINATOR, "coordinator").await;
    let agent_uds = tokio::time::timeout(
        CALL_DEADLINE,
        RoutingServiceClient::with_interceptor(uds.clone(), agent.caller.clone())
            .store_account_secret(store_req(
                Some(v1::AccountSecretKind::Management),
                REFUSED_AGENT_KEY,
            )),
    )
    .await
    .expect("agent uds answers within deadline");
    assert_code(agent_uds, Code::PermissionDenied, "agent over UDS");
    assert_eq!(vault.len(), 0);

    let mint_req = v1::MintBridgeTokenRequest {
        meta: meta(local(), 0),
        profile_id: "default".into(),
        ttl_secs: None,
    };
    tokio::time::timeout(
        CALL_DEADLINE,
        BrowserServiceClient::with_interceptor(uds.clone(), live.owner())
            .mint_bridge_token(mint_req),
    )
    .await
    .expect("mint bridge token within deadline")
    .expect("owner mints bridge token over UDS");
    let bridge_bearer =
        std::fs::read_to_string(bridge_token_path(dir.path())).expect("read bridge.token");
    let mut bridge_req = Request::new(store_req(
        Some(v1::AccountSecretKind::Management),
        REFUSED_BRIDGE_KEY,
    ));
    bridge_req.metadata_mut().insert(
        CREDENTIAL_HEADER,
        MetadataValue::try_from(bridge_bearer.as_str()).expect("bridge credential header"),
    );
    let bridge_uds = tokio::time::timeout(
        CALL_DEADLINE,
        RoutingServiceClient::new(uds.clone()).store_account_secret(bridge_req),
    )
    .await
    .expect("bridge uds answers within deadline");
    assert_code(bridge_uds, Code::PermissionDenied, "bridge over UDS");
    assert_eq!(vault.len(), 0);

    let mut peer_req = Request::new(store_req(
        Some(v1::AccountSecretKind::Management),
        REFUSED_PEER_KEY,
    ));
    peer_req.extensions_mut().insert(ConnCtx {
        locality: Locality::Remote,
        transport: Transport::MeshNoise,
        binding: ChannelBinding::Noise([4; 32]),
        mesh_peer: Some(MeshPeer {
            env_id: PEER_ENV_ID.into(),
            noise_static: peer_static,
        }),
        device_static: None,
    });
    let peer_res = tokio::time::timeout(
        CALL_DEADLINE,
        RoutingService::store_account_secret(&service, peer_req),
    )
    .await
    .expect("peer answers within deadline");
    assert_code(
        peer_res,
        Code::PermissionDenied,
        "pinned peer over MeshNoise",
    );
    assert_eq!(vault.len(), 0);

    let stored = tokio::time::timeout(
        CALL_DEADLINE,
        RoutingServiceClient::with_interceptor(uds.clone(), live.owner()).store_account_secret(
            store_req(Some(v1::AccountSecretKind::Management), OWNER_UDS_KEY),
        ),
    )
    .await
    .expect("owner uds answers within deadline")
    .expect("owner on UDS stores the key")
    .into_inner();
    let expected_entry = format!("akort/account/claude/{ACCOUNT_ID}/api-key");
    assert_eq!(stored.secret_ref, format!("vault:{expected_entry}"));
    let in_vault = tokio::time::timeout(CALL_DEADLINE, vault.get(&expected_entry))
        .await
        .expect("vault read within deadline")
        .expect("vault read");
    assert_eq!(
        in_vault.as_deref().map(Vec::as_slice),
        Some(OWNER_UDS_KEY.as_bytes())
    );
    assert_eq!(vault.len(), 1);

    // Trigger an account_secret_refused warning to prove the log capture matches real events.
    let invalid = tokio::time::timeout(
        CALL_DEADLINE,
        RoutingServiceClient::with_interceptor(uds.clone(), live.owner())
            .store_account_secret(store_req(None, INVALID_KEY)),
    )
    .await
    .expect("invalid owner uds answers within deadline");
    assert_code(invalid, Code::InvalidArgument, "missing kind");
    assert_eq!(vault.len(), 1);

    let mut live_files = Vec::new();
    collect_files(dir.path(), &mut live_files);
    assert!(
        live_files
            .iter()
            .any(|path| path.to_string_lossy().ends_with("-wal")),
        "expected a live WAL file before shutdown"
    );
    let mut disk_contents: Vec<(PathBuf, Vec<u8>)> = live_files
        .into_iter()
        .map(|path| {
            let bytes = std::fs::read(&path).expect("read live state file");
            (path, bytes)
        })
        .collect();

    let _ = uds_stop.send(());
    tokio::time::timeout(CALL_DEADLINE, uds_server)
        .await
        .expect("uds server stops within deadline")
        .expect("join uds server")
        .expect("uds server exit");
    tokio::time::timeout(CALL_DEADLINE, live.shutdown())
        .await
        .expect("live shutdown within deadline");

    let logged = log.0.lock().unwrap().clone();
    assert!(
        contains_bytes(&logged, "account_secret_refused"),
        "log search must match a known log event"
    );

    let mut final_files = Vec::new();
    collect_files(dir.path(), &mut final_files);
    for path in final_files {
        let bytes = std::fs::read(&path).expect("read state file");
        disk_contents.push((path, bytes));
    }
    assert!(
        disk_contents
            .iter()
            .any(|(_, bytes)| contains_bytes(bytes, PEER_ENV_ID)),
        "state dir search must match a value known to be stored in the database"
    );

    for secret in [
        OWNER_UDS_KEY,
        REFUSED_TCP_KEY,
        REFUSED_PHONE_TCP_KEY,
        REFUSED_PHONE_TLS_KEY,
        REFUSED_AGENT_KEY,
        REFUSED_BRIDGE_KEY,
        REFUSED_PEER_KEY,
        INVALID_KEY,
    ] {
        assert!(
            !contains_bytes(&logged, secret),
            "secret leaked into captured logs"
        );
        for (path, bytes) in &disk_contents {
            assert!(
                !contains_bytes(bytes, secret),
                "secret leaked into state file {}",
                path.display()
            );
        }
    }
}
