use std::cell::OnceCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize};

use akort_daemon_mission::remote;
use akort_daemon_workspace::artifacts::canonical_sha256;
use akort_daemon_workspace::artifacts::staged::{ClaimReport, settle_claims};
use akort_design_host::DesignJobs;
use akort_proto::v1;
use tokio::sync::{Notify, watch};
use zeroize::Zeroizing;

use super::{
    AkortDaemon, DaemonConfig, DaemonInstance, RequestTurns, SESSION_TOKEN_FILE,
    acquire_state_lock, lock_state_dir_for_open, reconcile_bridge_files_at, record_store_owner,
};
use crate::bound::account_fence::RoutingAccountFence;
use crate::bound::title;
use crate::design::preview::DesignPreviewer;
use crate::error::DaemonError;
use crate::storage::{self, OpenOptions, Store};
use crate::{fixture, mesh};

#[cfg(test)]
mod tests;

/// Contained git refuses sandbox paths that overlap the state dir, so the work root never may.
fn check_mesh_work_root(state_dir: &Path, root: &Path) -> Result<PathBuf, DaemonError> {
    std::fs::create_dir_all(root)?;
    let root = std::fs::canonicalize(root)?;
    let state = std::fs::canonicalize(state_dir)?;
    if root.starts_with(&state) || state.starts_with(&root) {
        return Err(DaemonError::Containment(format!(
            "mesh work root {} overlaps the state dir {}",
            root.display(),
            state.display()
        )));
    }
    Ok(root)
}

fn mint_session_token() -> Result<Zeroizing<String>, DaemonError> {
    use rand::TryRngCore;
    let mut bytes = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng
        .try_fill_bytes(bytes.as_mut())
        .map_err(|error| DaemonError::Invalid(format!("os csprng failed: {error}")))?;
    Ok(Zeroizing::new(hex::encode(*bytes)))
}

/// Decides, by the committed rows, about blobs whose transaction ended unseen; nothing may stage before this.
fn settle_artifact_claims(state_dir: &Path, store: &Store) {
    let digests: OnceCell<HashSet<String>> = OnceCell::new();
    let has_row = |digest: &str| {
        let named = digests.get_or_init(|| {
            let state = store.state.read();
            let rows = state.tables.artifacts.values();
            rows.filter_map(|row| canonical_sha256(&row.digest))
                .collect()
        });
        named.contains(digest)
    };
    match settle_claims(state_dir, has_row) {
        Ok(report) if report == ClaimReport::default() => {}
        Ok(report) => tracing::info!(?report, "settled what an earlier run left of its blobs"),
        Err(error) => tracing::warn!(
            code = "artifact_claims_unsettled",
            %error,
            "could not settle the blob claims; the next start tries again"
        ),
    }
}

impl AkortDaemon {
    pub fn open(config: DaemonConfig) -> Result<Arc<Self>, DaemonError> {
        if config.design_preview.slots == 0 {
            return Err(DaemonError::Invalid(
                "design_preview.slots must be at least 1".into(),
            ));
        }
        let owner_session_token = match config.owner_session_token {
            Some(token) => {
                let trimmed = token.trim();
                if trimmed.is_empty() {
                    return Err(DaemonError::Invalid(
                        "owner_session_token cannot be empty".into(),
                    ));
                }
                Zeroizing::new(trimmed.to_owned())
            }
            None => mint_session_token()?,
        };
        let state_dir = config.state_dir.clone();
        let name = config.environment_name.clone();
        let seed = config.seed_atlas;
        let allow_uncontained = config.allow_uncontained_local_workers;
        let outbox_notify = Arc::new(Notify::new());
        let (shutdown_tx, _) = watch::channel(false);
        let mesh =
            mesh::MeshHost::with_peer_daemons(config.mesh_clock.clone(), config.peer_daemons);
        let mesh_boot = mesh.clone();
        let (state_dir_pin, state_lock) = if !state_dir.as_os_str().is_empty() {
            let pin = akort_daemon_kernel::ipc::open_verified_state_dir(&state_dir)?;
            let lock = lock_state_dir_for_open(&state_dir, acquire_state_lock)?;
            // Before the owner record, host keys and credentials, so a refused directory gains nothing of ours.
            storage::refuse_foreign_database(&state_dir)?;
            (Some(pin), Some(lock))
        } else {
            (None, None)
        };
        let process = config.process.clone().or_else(DaemonInstance::current);
        let predecessors = match &state_lock {
            Some(file) => record_store_owner(file, process.as_ref())?,
            None => Vec::new(),
        };
        let instance = process
            .as_ref()
            .map_or_else(|| uuid::Uuid::now_v7().to_string(), DaemonInstance::encode);
        let mesh_work_root = config
            .mesh_work_root
            .as_deref()
            .map(|root| check_mesh_work_root(&state_dir, root))
            .transpose()?;
        let (boot_state_dir, boot_work_root) = (state_dir.clone(), mesh_work_root.clone());
        let boot_workspaces = config.workspaces.clone();
        let catalog = Arc::clone(config.account_providers.catalog());
        mesh::host_keys::load_or_create_and_install(&state_dir, &mesh)?;
        mesh::credentials::install_at_boot(&state_dir, &mesh, &config.credentials)?;
        let store = Store::open(
            OpenOptions {
                state_dir: &state_dir,
                environment_id: config.environment_id.as_deref(),
                clock: config.clock.clone(),
                outbox_notify: outbox_notify.clone(),
                mesh: mesh.runtime().clone(),
            },
            move |writer| {
                writer
                    .internal(|tx| {
                        tx.install_providers(catalog);
                        remote::register_self(tx, &name)?;
                        let report = mesh::boot_reconcile(tx)?;
                        mesh::host_keys::converge_rotation(tx, &mesh_boot)?;
                        // Sync local/fence phase; the async CLIProxy probe + transactional settle runs in akortd boot before Mode 2 / live refreshes.
                        crate::routing::accounts::recover_moves_at_boot(tx)?;
                        mesh::credentials::settle_interrupted_refreshes(tx)?;
                        mesh::dispatch::record_roots(tx, &boot_state_dir, boot_work_root.as_deref())?;
                        crate::design::gate::record_workspace_roots(tx.sql, boot_workspaces.as_deref())?;
                        tracing::info!(device_grants = report.device_grants, reserved_promotions = ?report.reserved_promotions, "mesh boot reconcile");
                        if allow_uncontained {
                            storage::set_meta(
                                tx.sql,
                                "audit.uncontained_local_workers_enabled_at",
                                &tx.now.to_rfc3339(),
                            )
                            .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
                        }
                        Ok(())
                    })?
                    .map_err(|issue| DaemonError::Invalid(format!("boot rejected: {issue:?}")))?;
                if seed {
                    writer.internal(fixture::seed)?.map_err(|issue| {
                        DaemonError::Invalid(format!("seed rejected: {issue:?}"))
                    })?;
                }
                Ok(())
            },
        )?;
        settle_artifact_claims(&state_dir, &store);
        if let Some(hook) = config.writer_failure_hook {
            store.on_writer_failure(hook);
        }
        if !state_dir.as_os_str().is_empty() {
            akort_daemon_kernel::ipc::write_private_file(
                &state_dir,
                SESSION_TOKEN_FILE,
                owner_session_token.as_bytes(),
            )?;
            // A crash between the mint commit and its rename strands the active secret in a pending file.
            reconcile_bridge_files_at(&state_dir, &store.path)?;
        }
        if allow_uncontained {
            tracing::warn!(
                audit = true,
                environment = %store.env,
                "allow_uncontained_local_workers is enabled; local harness and MCP child processes bypass OS containment"
            );
        }
        tracing::info!(environment = %store.env, path = %store.path.display(), "akortd state opened");
        let store = Arc::new(store);
        let daemon = Arc::new(Self {
            store: Arc::clone(&store),
            clock: Arc::clone(&config.clock),
            outbox_notify,
            outbox_parked: Arc::new(Notify::new()),
            active_outbox_workers: Arc::new(AtomicUsize::new(0)),
            agent_runner: config.agent_runner,
            title_generator: config.title_generator,
            account_providers: config.account_providers,
            user_home: config.user_home,
            active_title_jobs: Arc::new(parking_lot::Mutex::new(std::collections::HashSet::new())),
            self_weak: std::sync::OnceLock::new(),
            instance,
            predecessors,
            trusted_local_device: config.trusted_local_device,
            owner_session_token,
            allow_uncontained_local_workers: allow_uncontained,
            ram_high_watermark_pct: config.ram_high_watermark_pct,
            ram_low_watermark_pct: config.ram_low_watermark_pct,
            idle_hibernate_secs: config.idle_hibernate_secs,
            #[cfg(any(test, feature = "dev-insecure-plaintext"))]
            allow_insecure_plaintext_remote: config.allow_insecure_plaintext_remote,
            workspaces: config.workspaces,
            verify: config.verify,
            design_previewer: DesignPreviewer::new(config.design_preview.cache_capacity),
            design_jobs: DesignJobs::new(
                config.design_preview.slots,
                config.design_preview.timeout,
            ),
            resources: config.resources,
            bridge_mint: Arc::new(tokio::sync::Mutex::new(())),
            activation_notify: Arc::new(Notify::new()),
            schedule_notify: Arc::new(Notify::new()),
            desktop: Arc::default(),
            draining_for_update: Arc::new(AtomicBool::new(false)),
            import_scans: Arc::default(),
            import_turns: RequestTurns::default(),
            #[cfg(test)]
            enqueue_probe: parking_lot::Mutex::new(None),
            core: Arc::new(mesh::DaemonCore::new(mesh::CoreParts {
                store,
                clock: config.clock,
                shutdown_tx,
                state_dir,
                mesh,
                mesh_work_root,
                account_fence: Arc::new(RoutingAccountFence),
                state_lock,
                state_dir_pin,
            })),
        });
        let _ = daemon.self_weak.set(Arc::downgrade(&daemon));
        title::recover_pending_auto_titles(&daemon);
        Ok(daemon)
    }

    /// Tells every worker to stop; the writer and the state lock stay held so that they can finish what they began.
    pub fn signal_shutdown(&self) {
        self.core.signal_shutdown();
        self.outbox_notify.notify_waiters();
        self.schedule_notify.notify_waiters();
    }

    /// Closes the writer and lets a successor in; join whatever may still move a worktree first.
    pub fn shutdown(&self) {
        self.signal_shutdown();
        self.core.shutdown();
    }
}
