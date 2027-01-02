use std::sync::Arc;

use akort_daemon_kernel::error::DaemonError;
use akort_daemon_mesh::coord_tunnel::CoordConfig;

use super::args::Args;
use super::{StartupError, in_trial};

/// What `spawn_candidate_preflight` puts around the arguments of the running akortd: one in front, four behind.
const TRIAL_ARGS: usize = 5;
const UNPLACED: &str = "its start arguments or its environment";

/// Ends an update's preflight over the arguments of the running akortd without showing any of them.
fn refused_start(what: &str) -> StartupError {
    StartupError::Usage(format!("akortd: this version refuses {what} (not shown)"))
}

/// The same for the argument that was taken last, by its place among those the running akortd was started with.
pub(super) fn refused_at(taken: usize, all: usize) -> StartupError {
    let given = all.saturating_sub(TRIAL_ARGS);
    match taken.saturating_sub(1).min(given) {
        place if place > 0 && taken < all => {
            refused_start(&format!("start argument {place} of {given}"))
        }
        _ => refused_start(UNPLACED),
    }
}

/// Every config check that needs no state, run before any directory, lock, key, token or socket exists.
pub(super) fn validate_startup_config(args: &Args) -> Result<CoordConfig, StartupError> {
    let refused = |message: String| match in_trial() {
        true => refused_start(UNPLACED),
        false => StartupError::Failed(message),
    };
    let coord = args
        .coord
        .config()
        .map_err(|error| refused(format!("akortd: cannot start Mode 2: {error}")))?;
    #[cfg(feature = "dev-insecure-plaintext")]
    let allow_plaintext = args.allow_insecure_plaintext_remote;
    #[cfg(not(feature = "dev-insecure-plaintext"))]
    let allow_plaintext = false;
    if let Some(addr) = args.listen {
        akort_daemon_runtime::daemon::validate_plaintext_listener(addr, allow_plaintext)
            .map_err(|error| refused(format!("akortd: {error}")))?;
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
    .map_err(|error| match &error {
        DaemonError::IdentityMismatch { .. } if in_trial() => {
            failed(&"the computer's id it was started with does not fit the database (not shown)")
        }
        _ => failed(&error),
    })?;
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
