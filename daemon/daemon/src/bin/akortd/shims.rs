#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use akort_daemon_runtime::daemon::AkortDaemon;

#[cfg(unix)]
use super::args::Args;
#[cfg(unix)]
use super::mcp_setup::is_executable_file;
#[cfg(unix)]
use super::{BOOT_SHIM_REAP_BUDGET, SHIM_RPC_TIMEOUT, SHIM_SWEEP_CONCURRENCY};

/// Resolves `AKORT_SHIM_BIN` (invalid is an error) or falls back to a sibling `akort-shim` next to `exe`.
#[cfg(unix)]
pub(super) fn resolve_shim_binary(
    explicit: Option<&std::path::Path>,
    exe: &std::path::Path,
) -> Result<Option<PathBuf>, String> {
    if let Some(program) = explicit {
        let invalid =
            |why: &str| format!("{}: {} {why}", akort_shim::ENV_SHIM_BIN, program.display());
        if program.as_os_str().is_empty() {
            return Err(format!(
                "{}: must be the path of an existing, executable {}",
                akort_shim::ENV_SHIM_BIN,
                akort_shim::BINARY_NAME
            ));
        }
        let bare = program.components().count() == 1 && !program.is_absolute();
        let found = if bare {
            std::env::var_os("PATH")
                .and_then(|paths| {
                    std::env::split_paths(&paths)
                        .map(|dir| dir.join(program))
                        .find(|candidate| is_executable_file(candidate))
                })
                .ok_or_else(|| {
                    invalid(&format!(
                        "was not found as an executable {} on PATH",
                        akort_shim::BINARY_NAME
                    ))
                })?
        } else {
            program.to_path_buf()
        };
        let canonical = std::fs::canonicalize(&found).map_err(|err| {
            invalid(&format!(
                "is not a valid {}: {err}",
                akort_shim::BINARY_NAME
            ))
        })?;
        if !is_executable_file(&canonical) {
            return Err(invalid(&format!(
                "must be an existing, executable {}",
                akort_shim::BINARY_NAME
            )));
        }
        return Ok(Some(canonical));
    }
    let Some(sibling) = exe.parent().map(|dir| dir.join(akort_shim::BINARY_NAME)) else {
        return Ok(None);
    };
    let Ok(canonical) = std::fs::canonicalize(&sibling) else {
        return Ok(None);
    };
    Ok(is_executable_file(&canonical).then_some(canonical))
}

/// Refuses a release start without a resolved shim; a debug build gets the warning to log instead.
#[cfg(unix)]
pub(super) fn check_shim_present(
    shim: Option<&std::path::Path>,
    exe: &std::path::Path,
    debug_build: bool,
) -> Result<Option<String>, String> {
    if shim.is_some() {
        return Ok(None);
    }
    let missing = format!(
        "{} is not set and there is no executable {}",
        akort_shim::ENV_SHIM_BIN,
        exe.with_file_name(akort_shim::BINARY_NAME).display()
    );
    if debug_build {
        return Ok(Some(format!(
            "{missing}: this debug build runs workers without daemon-restart continuity; a release build refuses to start"
        )));
    }
    Err(format!(
        "akortd: {missing}: install {} next to akortd or set {} to its path",
        akort_shim::BINARY_NAME,
        akort_shim::ENV_SHIM_BIN
    ))
}

/// Resolves the shim of a start or an update preflight; only a start logs the debug-build warning.
#[cfg(unix)]
pub(super) fn require_shim(
    mut args: Args,
    exe: &std::path::Path,
    debug_build: bool,
) -> Result<Args, String> {
    args.shim_binary = resolve_shim_binary(args.shim_binary.as_deref(), exe)?;
    let warning = check_shim_present(args.shim_binary.as_deref(), exe, debug_build)?;
    if let Some(warning) = warning
        && !args.update_preflight
    {
        tracing::warn!(code = "shim_missing_debug_build", "{warning}");
    }
    Ok(args)
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum ShimCallError {
    Stale,
    Timeout,
    Other(String),
}

#[cfg(unix)]
fn is_stale_shim_io(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
    )
}

#[cfg(unix)]
fn is_shim_socket_file(path: &std::path::Path) -> Option<bool> {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Some(!meta.file_type().is_symlink() && meta.file_type().is_socket()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(false),
    }
}

#[cfg(unix)]
async fn shim_inspect_bounded(
    socket: &std::path::Path,
    timeout: Duration,
) -> Result<akort_shim::StatusInfo, ShimCallError> {
    match tokio::time::timeout(timeout, akort_shim::client::ShimClient::inspect(socket)).await {
        Ok(Ok(status)) => Ok(status),
        Ok(Err(akort_shim::ShimError::Io(err))) if is_stale_shim_io(err.kind()) => {
            Err(ShimCallError::Stale)
        }
        Ok(Err(err)) => Err(ShimCallError::Other(err.to_string())),
        Err(_) => Err(ShimCallError::Timeout),
    }
}

#[cfg(unix)]
async fn shim_admin_shutdown_bounded(
    socket: &std::path::Path,
    timeout: Duration,
) -> Result<(), ShimCallError> {
    use std::io::ErrorKind;
    match tokio::time::timeout(
        timeout,
        akort_shim::client::ShimClient::admin_shutdown(socket),
    )
    .await
    {
        // A shim may exit immediately on AdminShutdown before flushing a complete reply frame.
        Ok(Ok(())) | Ok(Err(akort_shim::ShimError::UnexpectedEof)) => Ok(()),
        Ok(Err(akort_shim::ShimError::Io(err)))
            if matches!(
                err.kind(),
                ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
            ) =>
        {
            Ok(())
        }
        Ok(Err(akort_shim::ShimError::Io(err))) if is_stale_shim_io(err.kind()) => {
            Err(ShimCallError::Stale)
        }
        Ok(Err(err)) => Err(ShimCallError::Other(err.to_string())),
        Err(_) => Err(ShimCallError::Timeout),
    }
}

#[cfg(unix)]
pub(super) fn preserved_shim_ids(
    handles: &[akort_daemon_kernel::session::SessionHandle],
) -> std::collections::BTreeSet<akort_shim::ShimId> {
    use akort_daemon_kernel::session::HandleState;
    handles
        .iter()
        .filter(|handle| {
            matches!(
                handle.state,
                HandleState::Warm
                    | HandleState::Hibernating
                    | HandleState::Resuming
                    | HandleState::RecoveryHold
            )
        })
        .filter_map(|handle| handle.control_channel_uri.as_deref())
        .filter_map(|uri| akort_shim::parse_shim_uri(uri).ok())
        .collect()
}

#[cfg(unix)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ShimReapSummary {
    pub(super) preserved: usize,
    pub(super) skipped_inherit: usize,
    pub(super) reaped: usize,
    pub(super) unlinked_stale: usize,
    pub(super) failed: usize,
    pub(super) timed_out: bool,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
enum ReapOutcome {
    SkippedInherit,
    Reaped,
    UnlinkedStale,
    Failed,
}

#[cfg(unix)]
async fn should_reap_inherit_shim(
    boot_handles: Arc<akort_daemon_harness::shim_reaper::BootHandles>,
    socket: &std::path::Path,
    status: akort_shim::StatusInfo,
    deadline: tokio::time::Instant,
    rpc_timeout: Duration,
) -> bool {
    use akort_daemon_harness::shim_reaper::{Reap, decide};

    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        tracing::warn!(
            code = "boot_shim_reap_decide_timeout",
            socket = %socket.display(),
            "host shim reap decision skipped because boot budget expired; keeping"
        );
        return false;
    }
    let label = status.label.clone();
    match tokio::time::timeout(
        remaining.min(rpc_timeout),
        tokio::task::spawn_blocking(move || decide(&boot_handles, &status)),
    )
    .await
    {
        Ok(Ok(Reap::Reap)) => true,
        Ok(Ok(Reap::Keep { reason })) => {
            tracing::info!(
                code = "boot_shim_reap_keep_inherit",
                socket = %socket.display(),
                %label,
                %reason,
                "keeping host shim during boot reap"
            );
            false
        }
        Ok(Err(error)) => {
            tracing::warn!(
                code = "boot_shim_reap_decide_failed",
                socket = %socket.display(),
                %label,
                %error,
                "host shim reap decision failed; keeping"
            );
            false
        }
        Err(_) => {
            tracing::warn!(
                code = "boot_shim_reap_decide_timeout",
                socket = %socket.display(),
                %label,
                "host shim reap decision timed out; keeping"
            );
            false
        }
    }
}

#[cfg(unix)]
pub(super) async fn reap_orphan_shims_with(
    state_dir: &std::path::Path,
    preserved: &std::collections::BTreeSet<akort_shim::ShimId>,
    boot_handles: &akort_daemon_harness::shim_reaper::BootHandles,
    total_budget: Duration,
    rpc_timeout: Duration,
) -> ShimReapSummary {
    let shims_dir = state_dir.join(akort_shim::SHIMS_DIR);
    let sockets = match akort_shim::client::ShimClient::list(&shims_dir) {
        Ok(sockets) => sockets,
        Err(error) => {
            tracing::warn!(%error, dir = %shims_dir.display(), "cannot list shim sockets during boot reap");
            return ShimReapSummary::default();
        }
    };
    let deadline = tokio::time::Instant::now() + total_budget;
    let mut summary = ShimReapSummary::default();
    let sem = Arc::new(tokio::sync::Semaphore::new(SHIM_SWEEP_CONCURRENCY));
    let boot_handles = Arc::new(boot_handles.clone());
    let mut tasks = tokio::task::JoinSet::new();
    for socket in sockets {
        let shim_id = socket
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| akort_shim::ShimId::parse(stem).ok());
        if shim_id.as_ref().is_some_and(|id| preserved.contains(id)) {
            summary.preserved += 1;
            continue;
        }
        match is_shim_socket_file(&socket) {
            None => continue,
            Some(false) => {
                tracing::warn!(socket = %socket.display(), "skipping non-socket entry in shims dir");
                continue;
            }
            Some(true) => {}
        }
        let permit = match tokio::time::timeout_at(deadline, sem.clone().acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => break,
            Err(_) => {
                summary.timed_out = true;
                break;
            }
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            summary.timed_out = true;
            break;
        }
        let inspect_timeout = remaining.min(rpc_timeout);
        let boot_handles = Arc::clone(&boot_handles);
        tasks.spawn(async move {
            let _permit = permit;
            match shim_inspect_bounded(&socket, inspect_timeout).await {
                Ok(status) => {
                    let mode = status.mode;
                    if mode == akort_shim::StdioMode::Inherit
                        && !should_reap_inherit_shim(
                            boot_handles,
                            &socket,
                            status,
                            deadline,
                            rpc_timeout,
                        )
                        .await
                    {
                        return ReapOutcome::SkippedInherit;
                    }
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return ReapOutcome::Failed;
                    }
                    match shim_admin_shutdown_bounded(&socket, remaining.min(rpc_timeout)).await {
                        Ok(()) => ReapOutcome::Reaped,
                        Err(ShimCallError::Stale) => {
                            let _ = std::fs::remove_file(&socket);
                            ReapOutcome::UnlinkedStale
                        }
                        Err(error) => {
                            tracing::warn!(
                                socket = %socket.display(),
                                ?mode,
                                ?error,
                                "orphan shim shutdown failed"
                            );
                            ReapOutcome::Failed
                        }
                    }
                }
                Err(ShimCallError::Stale) => {
                    let _ = std::fs::remove_file(&socket);
                    ReapOutcome::UnlinkedStale
                }
                Err(error) => {
                    tracing::warn!(socket = %socket.display(), ?error, "shim inspect failed during boot reap");
                    ReapOutcome::Failed
                }
            }
        });
    }
    let drain = async {
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(ReapOutcome::SkippedInherit) => summary.skipped_inherit += 1,
                Ok(ReapOutcome::Reaped) => summary.reaped += 1,
                Ok(ReapOutcome::UnlinkedStale) => summary.unlinked_stale += 1,
                Ok(ReapOutcome::Failed) | Err(_) => summary.failed += 1,
            }
        }
    };
    if tokio::time::timeout_at(deadline, drain).await.is_err() {
        tasks.abort_all();
        summary.timed_out = true;
    }
    if summary.timed_out {
        tracing::warn!(
            preserved = summary.preserved,
            skipped_inherit = summary.skipped_inherit,
            reaped = summary.reaped,
            unlinked_stale = summary.unlinked_stale,
            failed = summary.failed,
            budget_secs = total_budget.as_secs(),
            "boot orphan shim reap exceeded its time budget"
        );
    }
    summary
}

#[cfg(unix)]
pub(super) async fn reap_orphan_shims_on_boot(
    daemon: &AkortDaemon,
    state_dir: &std::path::Path,
) -> Result<ShimReapSummary, String> {
    let handles = daemon
        .query_ledger(|sql| {
            akort_daemon_kernel::session::list(sql, None).map_err(|error| {
                akort_daemon_kernel::error::DaemonError::Invalid(error.to_string())
            })
        })
        .await
        .map_err(|status| {
            format!(
                "orphan shim reap failed to read session handles: {}",
                status.message()
            )
        })?;
    let preserved = preserved_shim_ids(&handles);
    let boot_handles = akort_daemon_harness::shim_reaper::BootHandles::new(state_dir, &handles);
    Ok(reap_orphan_shims_with(
        state_dir,
        &preserved,
        &boot_handles,
        BOOT_SHIM_REAP_BUDGET,
        SHIM_RPC_TIMEOUT,
    )
    .await)
}

#[cfg(unix)]
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ShimSweepSummary {
    pub(super) swept: usize,
    pub(super) unlinked_stale: usize,
    pub(super) failed: usize,
    pub(super) timed_out: bool,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
enum SweepOutcome {
    Swept,
    UnlinkedStale,
    Failed,
}

#[cfg(unix)]
pub(super) async fn sweep_shims_on_operator_stop_with(
    state_dir: &std::path::Path,
    total_budget: Duration,
    rpc_timeout: Duration,
) -> ShimSweepSummary {
    let shims_dir = state_dir.join(akort_shim::SHIMS_DIR);
    let sockets = match akort_shim::client::ShimClient::list(&shims_dir) {
        Ok(sockets) => sockets,
        Err(error) => {
            tracing::warn!(%error, dir = %shims_dir.display(), "cannot list shim sockets during operator stop");
            return ShimSweepSummary::default();
        }
    };
    if sockets.is_empty() {
        return ShimSweepSummary::default();
    }
    let deadline = tokio::time::Instant::now() + total_budget;
    let sem = Arc::new(tokio::sync::Semaphore::new(SHIM_SWEEP_CONCURRENCY));
    let mut tasks = tokio::task::JoinSet::new();
    let mut summary = ShimSweepSummary::default();
    for socket in sockets {
        match is_shim_socket_file(&socket) {
            None => continue,
            Some(false) => {
                tracing::warn!(socket = %socket.display(), "skipping non-socket entry during operator stop");
                continue;
            }
            Some(true) => {}
        }
        let permit = match tokio::time::timeout_at(deadline, sem.clone().acquire_owned()).await {
            Ok(Ok(permit)) => permit,
            Ok(Err(_)) => break,
            Err(_) => {
                summary.timed_out = true;
                break;
            }
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            summary.timed_out = true;
            break;
        }
        let call_timeout = remaining.min(rpc_timeout);
        tasks.spawn(async move {
            let _permit = permit;
            match shim_admin_shutdown_bounded(&socket, call_timeout).await {
                Ok(()) => SweepOutcome::Swept,
                Err(ShimCallError::Stale) => {
                    let _ = std::fs::remove_file(&socket);
                    SweepOutcome::UnlinkedStale
                }
                Err(error) => {
                    tracing::warn!(socket = %socket.display(), ?error, "operator-stop shim shutdown failed");
                    SweepOutcome::Failed
                }
            }
        });
    }
    let drain = async {
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(SweepOutcome::Swept) => summary.swept += 1,
                Ok(SweepOutcome::UnlinkedStale) => summary.unlinked_stale += 1,
                Ok(SweepOutcome::Failed) | Err(_) => summary.failed += 1,
            }
        }
    };
    if tokio::time::timeout_at(deadline, drain).await.is_err() {
        tasks.abort_all();
        summary.timed_out = true;
        tracing::warn!(
            swept = summary.swept,
            unlinked_stale = summary.unlinked_stale,
            failed = summary.failed,
            "operator-stop shim sweep exhausted its budget"
        );
    } else if summary.swept + summary.unlinked_stale + summary.failed > 0 {
        tracing::info!(
            swept = summary.swept,
            unlinked_stale = summary.unlinked_stale,
            failed = summary.failed,
            "operator-stop shim sweep finished"
        );
    }
    summary
}

#[cfg(unix)]
pub(super) async fn sweep_shims_on_operator_stop(
    state_dir: &std::path::Path,
    total_budget: Duration,
) -> ShimSweepSummary {
    sweep_shims_on_operator_stop_with(state_dir, total_budget, SHIM_RPC_TIMEOUT).await
}
