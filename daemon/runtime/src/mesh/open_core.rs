//! The mesh part of the daemon's boot, for the mesh's own tests.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Notify, watch};

use super::test_host::{CoreConfig, TestHost};
use super::{AccountPoolFence, CoreParts, DaemonCore, MeshHost};
use crate::error::DaemonError;
use crate::file_lock::HeldFileLock;
use crate::ipc::{LOCK_FILE, open_private_lock_file, open_verified_state_dir};
use crate::mesh::credentials::CredentialError;
use crate::storage::{OpenOptions, Store};

/// Right for the empty account pool of a fixture ledger; a pool with rows needs the daemon's own fence.
struct EmptyPoolFence;

impl AccountPoolFence for EmptyPoolFence {
    fn check(&self, sql: &rusqlite::Connection, _: &str) -> Result<(), CredentialError> {
        let rows: i64 = sql
            .query_row(
                "SELECT (SELECT COUNT(*) FROM account_sources) + (SELECT COUNT(*) FROM rotation_attempts)",
                [],
                |row| row.get(0),
            )
            .expect("count the account pool");
        assert_eq!(
            rows, 0,
            "this fixture's fence only answers for an empty account pool"
        );
        Ok(())
    }
}

/// A child that a killed holder forked keeps the lock until it execs, so a reopen waits like the daemon does.
fn lock_state_dir(state_dir: &Path) -> Result<HeldFileLock, DaemonError> {
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut file: File = open_private_lock_file(state_dir, LOCK_FILE)?;
    loop {
        file = match HeldFileLock::try_exclusive(file)? {
            Ok(lock) => return Ok(lock),
            Err(busy) => busy,
        };
        if Instant::now() >= deadline {
            return Err(DaemonError::Invalid("state directory is locked".into()));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Opens a core in the daemon's boot order, without the steps that belong to crates above the mesh.
pub(crate) fn open_core(config: CoreConfig) -> Result<Arc<DaemonCore>, DaemonError> {
    let state_dir = config.state_dir;
    let name = config.environment_name;
    let (shutdown_tx, _) = watch::channel(false);
    let mesh = MeshHost::new(config.mesh_clock);
    let mesh_boot = mesh.clone();
    let state_dir_pin = open_verified_state_dir(&state_dir)?;
    let state_lock = lock_state_dir(&state_dir)?;
    let mesh_work_root = config
        .mesh_work_root
        .map(|root| std::fs::create_dir_all(&root).and_then(|()| std::fs::canonicalize(&root)))
        .transpose()?;
    let (boot_state_dir, boot_work_root) = (state_dir.clone(), mesh_work_root.clone());
    super::host_keys::load_or_create_and_install(&state_dir, &mesh)?;
    super::credentials::install_at_boot(&state_dir, &mesh, &config.credentials)?;
    let store = Store::open(
        OpenOptions {
            state_dir: &state_dir,
            environment_id: config.environment_id.as_deref(),
            clock: config.clock.clone(),
            outbox_notify: Arc::new(Notify::new()),
            mesh: mesh.runtime().clone(),
        },
        move |writer| {
            writer
                .internal(|tx| {
                    akort_daemon_mission::remote::register_self(tx, &name)?;
                    crate::storage::scrub_legacy_pairing_credentials(tx)?;
                    akort_daemon_mission::remote::backfill_reservations(tx)?;
                    super::boot_reconcile(tx)?;
                    super::host_keys::converge_rotation(tx, &mesh_boot)?;
                    super::credentials::settle_interrupted_refreshes(tx)?;
                    super::dispatch::record_roots(tx, &boot_state_dir, boot_work_root.as_deref())
                })?
                .map_err(|issue| DaemonError::Invalid(format!("boot rejected: {issue:?}")))?;
            if writer.credential_scrub_pending()? {
                writer.compact_after_scrub()?;
            }
            Ok(())
        },
    )?;
    Ok(Arc::new(DaemonCore::new(CoreParts {
        store: Arc::new(store),
        clock: config.clock,
        shutdown_tx,
        state_dir,
        mesh,
        mesh_work_root,
        account_fence: Arc::new(EmptyPoolFence),
        state_lock: Some(state_lock),
        state_dir_pin: Some(state_dir_pin),
    })))
}

/// The shared fixtures on a bare core.
pub(crate) fn core_host() -> TestHost {
    TestHost::new(
        |config| open_core(config).expect("open core"),
        crate::SHIM_ENTRY,
    )
}
