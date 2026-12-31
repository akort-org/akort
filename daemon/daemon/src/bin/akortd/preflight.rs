use std::path::PathBuf;
use std::sync::Arc;

use akort_daemon_mesh::coord_tunnel::CoordConfig;

use super::StartupError;
use super::args::Args;

/// Resolves `path` as the OS would once it exists: the deepest existing ancestor canonicalized, the rest appended; creates nothing.
fn resolve_without_creating(path: &std::path::Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut missing = Vec::new();
    let mut existing = path.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            return missing
                .iter()
                .rev()
                .fold(real, |resolved, part| resolved.join(part));
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                existing = parent;
            }
            _ => return path,
        }
    }
}

/// Contained git refuses sandbox paths overlapping the state dir, so neither may contain the other.
pub(super) fn paths_overlap(state_dir: &std::path::Path, root: &std::path::Path) -> bool {
    let (state, root) = (
        resolve_without_creating(state_dir),
        resolve_without_creating(root),
    );
    state.starts_with(&root) || root.starts_with(&state)
}

/// Every config check that needs no state, run before any directory, lock, key, token or socket exists.
pub(super) fn validate_startup_config(args: &Args) -> Result<CoordConfig, StartupError> {
    if args.mesh_work_root.is_some() && !args.mesh_lanes {
        return Err(StartupError::Usage(
            "--mesh-work-root needs --mesh-lanes".into(),
        ));
    }
    if let Some(root) = &args.mesh_work_root
        && paths_overlap(&args.state_dir, root)
    {
        return Err(StartupError::Usage(format!(
            "--mesh-work-root {} overlaps --state-dir {}",
            root.display(),
            args.state_dir.display()
        )));
    }
    let coord = args
        .coord
        .config()
        .map_err(|error| StartupError::Failed(format!("akortd: cannot start Mode 2: {error}")))?;
    #[cfg(feature = "dev-insecure-plaintext")]
    let allow_plaintext = args.allow_insecure_plaintext_remote;
    #[cfg(not(feature = "dev-insecure-plaintext"))]
    let allow_plaintext = false;
    if let Some(addr) = args.listen {
        akort_daemon_runtime::daemon::validate_plaintext_listener(addr, allow_plaintext)
            .map_err(|error| StartupError::Failed(format!("akortd: {error}")))?;
    }
    Ok(coord)
}

/// The candidate's write-free barrier under `akortd.lock`; with an update id it runs only while that live supervisor awaits it.
pub(super) fn run_update_preflight(
    args: &Args,
    supervisor_alive: &dyn Fn() -> bool,
) -> Result<(), StartupError> {
    validate_startup_config(args)?;
    let failed = |error: &dyn std::fmt::Display| {
        StartupError::Failed(format!(
            "akortd: update preflight of {} failed: {error}",
            args.state_dir.display()
        ))
    };
    let fence = || -> Result<(), StartupError> {
        let Some(update_id) = args.preflight_update_id.as_deref() else {
            return Ok(());
        };
        if !supervisor_alive() {
            return Err(failed(&"the update supervisor exited"));
        }
        akort_daemon_updater::updater::activate::verify_preflight_fence(&args.state_dir, update_id)
            .map_err(|error| failed(&error))
    };
    let _state_lock = akort_daemon_runtime::daemon::acquire_preflight_state_lock(&args.state_dir)
        .map_err(|error| failed(&error))?;
    fence()?;
    let report = akort_daemon_kernel::storage::preflight_state_dir(
        &args.state_dir,
        args.environment_id.as_deref(),
    )
    .map_err(|error| failed(&error))?;
    akort_daemon_updater::updater::control::check_saved_state(&args.state_dir)
        .map_err(|error| failed(&error))?;
    fence()?;
    tracing::info!(
        schema_version = report.schema_version,
        head = report.head,
        "update preflight passed"
    );
    Ok(())
}

/// Flags the supervisor gone once stdin, the pipe it holds open for the preflight's lifetime, reaches EOF.
pub(super) fn watch_supervisor_stdin() -> Arc<std::sync::atomic::AtomicBool> {
    let alive = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let flag = alive.clone();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = [0u8; 64];
        let mut stdin = std::io::stdin();
        loop {
            match stdin.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        flag.store(false, std::sync::atomic::Ordering::Release);
    });
    alive
}
