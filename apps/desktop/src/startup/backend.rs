//! Opens the chosen backend: device storage, connection, first snapshot, outbox and drafts.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_client::{
    AkortStore, BackendMode, ClientError, ConnectedClient, DeviceScope, DeviceStorage,
    MemoryDeviceStorage, ShadowControls, v1,
};
use akort_gpui::session::bootstrap_store;

use crate::cli;
use crate::storage::FileDeviceStorage;
use crate::supervisor::{self, DEFAULT_DEVICE_ID, DEFAULT_OWNER_PRINCIPAL};

const CONNECT_DEADLINE: Duration = Duration::from_secs(15);

pub struct Backend {
    pub store: AkortStore,
    pub shadow: Option<ShadowControls>,
    pub label: String,
    pub mission_id: String,
}

fn backend_label(mode: &BackendMode, dev: bool) -> String {
    if dev {
        return match mode {
            BackendMode::Shadow => "Shadow".to_owned(),
            BackendMode::Grpc { endpoint } => format!("gRPC · {endpoint}"),
            BackendMode::Unix { path } => format!("Unix · {}", path.display()),
            BackendMode::NamedPipe { name } => format!("Pipe · {name}"),
            BackendMode::GrpcTls { authority, .. } => format!("gRPC TLS · {authority}"),
            BackendMode::Coord { tunnel_url, .. } => format!("Coord · {tunnel_url}"),
        };
    }
    match mode {
        BackendMode::Shadow | BackendMode::Unix { .. } | BackendMode::NamedPipe { .. } => {
            "Local".to_owned()
        }
        BackendMode::Grpc { endpoint } => host_label(endpoint),
        BackendMode::GrpcTls { authority, .. } => host_label(authority),
        BackendMode::Coord { tunnel_url, .. } => format!("Relay · {}", host_label(tunnel_url)),
    }
}

fn host_label(endpoint: &str) -> String {
    let trimmed = endpoint
        .split_once("://")
        .map_or(endpoint, |(_, rest)| rest)
        .split('/')
        .next()
        .unwrap_or_default();
    let host = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']').map(|(h, _)| h))
        .unwrap_or_else(|| trimmed.split(':').next().unwrap_or(trimmed));
    if host.is_empty() || matches!(host, "127.0.0.1" | "localhost" | "::1") {
        "Local".to_owned()
    } else {
        host.to_owned()
    }
}

/// Uses isolated in-memory storage for ephemeral Shadow peers and atomic file-backed storage for real daemons.
pub fn build_device_storage(
    mode: &BackendMode,
    state_dir: &Path,
) -> Result<Arc<dyn DeviceStorage>, String> {
    if matches!(mode, BackendMode::Shadow) {
        return Ok(Arc::new(MemoryDeviceStorage::new()));
    }
    let storage = FileDeviceStorage::in_state_dir(state_dir)?;
    Ok(Arc::new(storage))
}

pub async fn connect_scoped(
    mode: BackendMode,
    token_file: Option<PathBuf>,
) -> Result<(ConnectedClient, DeviceScope), String> {
    let connected = mode
        .connect_with_token_file(
            token_file.as_deref(),
            DEFAULT_OWNER_PRINCIPAL,
            DEFAULT_DEVICE_ID,
        )
        .await
        .map_err(|e| e.to_string())?;
    let probe = connected
        .client
        .list_environments(v1::ListEnvironmentsRequest::default());
    let response = tokio::time::timeout(CONNECT_DEADLINE, probe)
        .await
        .map_err(|_| "timed out reaching the daemon".to_owned())?
        .map_err(|e| e.to_string())?;
    let environment_id = supervisor::serving_environment_id(&response)
        .ok_or_else(|| "daemon reported no serving environment".to_owned())?;
    let scope = DeviceScope {
        environment_id,
        principal_id: DEFAULT_OWNER_PRINCIPAL.to_owned(),
        device_id: DEFAULT_DEVICE_ID.to_owned(),
    };
    Ok((connected, scope))
}

/// Connects the chosen backend, restores persisted outbox intents on `storage`, and bootstraps `bridge.token`.
pub async fn open_backend(
    args: &cli::Args,
    token_file: Option<PathBuf>,
    storage: Arc<dyn DeviceStorage>,
    may_mint_bridge_token: bool,
) -> Result<Backend, String> {
    let (connected, scope) = connect_scoped(args.backend.clone(), token_file).await?;
    let store = AkortStore::with_storage(connected.client.clone(), scope, storage);
    let mission_id = tokio::time::timeout(CONNECT_DEADLINE, bootstrap_store(&store))
        .await
        .map_err(|_| "timed out loading the initial snapshot".to_owned())?
        .map_err(|e| e.to_string())?;
    match tokio::time::timeout(CONNECT_DEADLINE, store.restore_outbox()).await {
        Ok(Ok(_)) => {}
        Ok(Err(error @ ClientError::DeviceStorage(_))) => return Err(error.to_string()),
        Ok(Err(error)) => {
            tracing::warn!(%error, "some persisted outbox intents remain unresolved");
        }
        Err(_) => {
            tracing::warn!("timed out reconciling persisted outbox intents");
        }
    }
    // Restoring the outbox can still move messages, so drafts are read after it, and always.
    store.load_drafts().await.map_err(|e| e.to_string())?;
    if may_mint_bridge_token
        && let Err(error) =
            supervisor::bootstrap_bridge_token_if_missing(&args.backend, &args.state_dir, &store)
                .await
    {
        tracing::warn!(%error, "could not bootstrap browser bridge.token");
    }
    Ok(Backend {
        store,
        shadow: connected.shadow,
        label: backend_label(&args.backend, args.dev),
        mission_id,
    })
}

#[cfg(test)]
mod tests {
    use akort_client::{LocalBatch, PendingIntent};

    use super::*;
    use crate::storage::DEVICE_STORAGE_FILE;
    use crate::test_support::TempDir;

    #[test]
    fn build_device_storage_uses_file_storage_for_real_backends_and_memory_for_shadow() {
        let dir = TempDir::new("main-storage-select");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let scope = DeviceScope {
            environment_id: "env-1".to_owned(),
            principal_id: DEFAULT_OWNER_PRINCIPAL.to_owned(),
            device_id: DEFAULT_DEVICE_ID.to_owned(),
        };

        let shadow_storage = build_device_storage(&BackendMode::Shadow, dir.path()).unwrap();
        let mut batch = LocalBatch::new(scope.clone());
        batch.put_intents.push(PendingIntent {
            client_request_id: "shadow-req".to_owned(),
            method: "send".to_owned(),
            payload: vec![1, 2],
        });
        rt.block_on(shadow_storage.commit(batch.clone())).unwrap();
        assert!(
            !dir.path().join(DEVICE_STORAGE_FILE).exists(),
            "Shadow storage must remain isolated in memory"
        );

        let local_mode = BackendMode::local_ipc(dir.path()).unwrap();
        let real_storage = build_device_storage(&local_mode, dir.path()).unwrap();
        rt.block_on(real_storage.commit(batch)).unwrap();
        assert!(
            dir.path().join(DEVICE_STORAGE_FILE).is_file(),
            "real backend must persist desktop-device.json"
        );
        let reloaded = FileDeviceStorage::in_state_dir(dir.path()).unwrap();
        let loaded = rt.block_on(reloaded.load(scope)).unwrap();
        assert!(loaded.intents.contains_key("shadow-req"));
    }

    #[test]
    fn backend_label_hides_internal_jargon_unless_dev_mode() {
        assert_eq!(backend_label(&BackendMode::Shadow, false), "Local");
        assert_eq!(backend_label(&BackendMode::Shadow, true), "Shadow");
        assert_eq!(
            backend_label(
                &BackendMode::Grpc {
                    endpoint: "grpc://127.0.0.1:50051".to_owned()
                },
                false
            ),
            "Local"
        );
        assert_eq!(
            backend_label(
                &BackendMode::Grpc {
                    endpoint: "grpc://mac-studio.tailnet:50051".to_owned()
                },
                false
            ),
            "mac-studio.tailnet"
        );
        assert_eq!(
            backend_label(
                &BackendMode::Grpc {
                    endpoint: "grpc://127.0.0.1:50051".to_owned()
                },
                true
            ),
            "gRPC · grpc://127.0.0.1:50051"
        );
        let tls = BackendMode::GrpcTls {
            authority: "studio.tailnet:7443".to_owned(),
            pins: None,
            device: None,
        };
        assert_eq!(backend_label(&tls, false), "studio.tailnet");
        assert_eq!(backend_label(&tls, true), "gRPC TLS · studio.tailnet:7443");
        let coord = BackendMode::Coord {
            tunnel_url: "coord+wss://relay.example.org/v3/tunnel".to_owned(),
            peer: None,
            tls: None,
        };
        assert_eq!(backend_label(&coord, false), "Relay · relay.example.org");
        assert_eq!(
            backend_label(
                &BackendMode::Unix {
                    path: PathBuf::from("/tmp/akort/akortd.sock"),
                },
                false
            ),
            "Local"
        );
        assert_eq!(
            backend_label(
                &BackendMode::Unix {
                    path: PathBuf::from("/tmp/akort/akortd.sock"),
                },
                true
            ),
            "Unix · /tmp/akort/akortd.sock"
        );
    }
}
