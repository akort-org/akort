use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_harness::provider_wiring::production;
#[cfg(test)]
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_providers::registry::ProviderRegistry;
#[cfg(test)]
use base64::Engine;

use self::args::{Args, MCP_BRIDGE_ENV, absolute_user_home, parse, provider_settings};
use self::mcp_setup::{normalize_bridge, sibling_bridge};
use self::preflight::{run_update_preflight, watch_supervisor_stdin};
use self::run::run;
#[cfg(unix)]
use self::shims::require_shim;
use self::tray_host::{HANDOVER_ENV, TrayHost, TrayOptions};

#[path = "akortd/args.rs"]
mod args;
#[path = "akortd/boot.rs"]
mod boot;
#[path = "akortd/listeners.rs"]
mod listeners;
#[path = "akortd/mcp_setup.rs"]
mod mcp_setup;
#[path = "akortd/preflight.rs"]
mod preflight;
#[path = "akortd/run.rs"]
mod run;
#[path = "akortd/shims.rs"]
mod shims;
#[path = "akortd/tray_host.rs"]
mod tray_host;
#[path = "akortd/update_runtime.rs"]
mod update_runtime;

const POOL_SHUTDOWN: Duration = Duration::from_secs(5);
const SERVER_DRAIN: Duration = Duration::from_secs(5);
/// Longer than one git child may run (60 s and 5 s to reap it), so a hung git still ends as a recorded refusal.
const LANE_MOVE_DRAIN: Duration = Duration::from_secs(75);
const BRIDGE_BINARY: &str = "akort-mcp-bridge";
const MCP_HMAC_KEY_FILE: &str = "mcp.hmac.key";
#[cfg(unix)]
const SHIM_RPC_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(unix)]
const BOOT_SHIM_REAP_BUDGET: Duration = Duration::from_secs(10);
#[cfg(unix)]
const OPERATOR_STOP_SHIM_BUDGET: Duration = Duration::from_secs(10);
#[cfg(unix)]
const SHIM_SWEEP_CONCURRENCY: usize = 8;

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("__lane-shim") {
        return akort_daemon_lanes::mesh::lane_process::shim_main(std::env::args().skip(2));
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();
    if std::env::args().nth(1).as_deref() == Some(akort_daemon_workspace::design::mcp::SUBCOMMAND) {
        return akort_daemon_workspace::design::mcp::main(std::env::args_os().skip(2));
    }
    // Read once, before any update can swap the binary: afterwards Linux reports the unlinked inode as "<path> (deleted)".
    let install_path = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            eprintln!("akortd: cannot locate the akortd binary: {error}");
            return ExitCode::FAILURE;
        }
    };
    let parsed = parse(std::env::args().skip(1), |name| std::env::var_os(name));
    // Ahead of the preflight, so an update to an akortd that could not start is never committed.
    #[cfg(unix)]
    let parsed = parsed.and_then(|args| require_shim(args, &install_path, cfg!(debug_assertions)));
    if let Ok(args) = &parsed
        && args.update_preflight
    {
        let supervisor = args
            .preflight_update_id
            .is_some()
            .then(watch_supervisor_stdin);
        let alive = || {
            supervisor
                .as_ref()
                .is_none_or(|alive| alive.load(std::sync::atomic::Ordering::Acquire))
        };
        return match run_update_preflight(args, &alive) {
            Ok(()) => ExitCode::SUCCESS,
            Err(StartupError::Usage(message)) => {
                eprintln!("{message}");
                ExitCode::from(2)
            }
            Err(StartupError::Failed(message)) => {
                eprintln!("{message}");
                ExitCode::FAILURE
            }
        };
    }
    let (args, providers) = match parsed
        .and_then(|mut args| {
            if args.mcp_bridge.is_none() {
                args.mcp_bridge = sibling_bridge(&install_path);
            }
            args.mcp_bridge = args.mcp_bridge.take().map(normalize_bridge).transpose()?;
            args.user_home =
                absolute_user_home(akort_daemon_routing::routing::accounts::env_user_home());
            Ok(args)
        })
        .and_then(|args| {
            let providers = production(&provider_settings(&args))
                .map_err(|error| format!("akortd: {error}"))?;
            Ok((args, providers))
        }) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::from(2);
        }
    };
    if args.mcp_bridge.is_none() {
        tracing::warn!(
            "no --mcp-bridge / {MCP_BRIDGE_ENV} and no {BRIDGE_BINARY} next to akortd: claude sessions refuse to launch"
        );
    }
    let (outcome, desktops) = if args.tray {
        serve_with_tray(args, providers, install_path, akort_tray::host)
    } else {
        (on_runtime(run(args, providers, install_path, None)), None)
    };
    match outcome {
        Ok(None) => ExitCode::SUCCESS,
        Ok(Some(binary)) => reexec(&binary, desktops),
        Err(StartupError::Usage(message)) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
        Err(StartupError::Failed(message)) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

type RunOutcome = Result<Option<PathBuf>, StartupError>;

/// Runs the daemon on a multi-thread runtime, as `#[tokio::main]` does.
fn on_runtime(daemon: impl Future<Output = RunOutcome>) -> RunOutcome {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| {
            StartupError::Failed(format!("akortd: cannot start the async runtime: {error}"))
        })?;
    let outcome = runtime.block_on(daemon);
    // A restart never waits for a stuck blocking task; replacing the process ends it.
    if matches!(outcome, Ok(Some(_))) {
        runtime.shutdown_background();
    }
    outcome
}

/// The daemon's outcome with what still reads the clicks.
type Hosted = (RunOutcome, TrayHost);

/// Runs the daemon beside its tray icon; a "Quit Akort" of any moment wins over a restart. The second value is for the successor's `HANDOVER_ENV`.
fn serve_with_tray(
    args: Args,
    providers: Arc<ProviderRegistry>,
    install_path: PathBuf,
    host: impl FnOnce(akort_tray::TrayPort, Box<dyn FnOnce() -> Hosted + Send>) -> Hosted,
) -> (RunOutcome, Option<OsString>) {
    let (port, mut tray) = TrayHost::new(TrayOptions {
        state_dir: args.state_dir.clone(),
        install_path: install_path.clone(),
        desktop_bin: args.desktop_bin.clone(),
        managed: args.desktop_managed,
    });
    #[cfg(unix)]
    if let Some(handed) = std::env::var_os(HANDOVER_ENV) {
        tray.adopt_desktops(&handed);
    }
    let worker = move || {
        let handle = tray.handle();
        let outcome =
            on_runtime(tray.drive(Box::pin(run(args, providers, install_path, Some(handle)))));
        (outcome, tray)
    };
    let (outcome, mut tray) = host(port, Box::new(worker));
    let outcome = match (tray.quit_requested(), outcome) {
        (true, Ok(Some(binary))) => {
            tracing::info!(binary = %binary.display(), "quit requested from the tray icon; not restarting");
            Ok(None)
        }
        (_, outcome) => outcome,
    };
    (outcome, tray.desktops_to_hand_over())
}

fn successor(binary: &std::path::Path, desktops: Option<OsString>) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command.args(std::env::args_os().skip(1));
    match desktops {
        Some(desktops) => command.env(HANDOVER_ENV, desktops),
        None => command.env_remove(HANDOVER_ENV),
    };
    command
}

/// Replaces this process with `binary` under the same arguments, after an update or rollback released the state dir.
fn reexec(binary: &std::path::Path, desktops: Option<OsString>) -> ExitCode {
    let mut command = successor(binary, desktops);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        eprintln!("akortd: cannot restart as {}: {error}", binary.display());
        ExitCode::FAILURE
    }
    #[cfg(not(unix))]
    match command.spawn() {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("akortd: cannot restart as {}: {error}", binary.display());
            ExitCode::FAILURE
        }
    }
}

#[derive(Debug)]
enum StartupError {
    Usage(String),
    Failed(String),
}

#[cfg(all(test, unix))]
#[path = "akortd/quit_during_update.rs"]
mod quit_during_update;

#[cfg(test)]
#[path = "akortd/tests/mod.rs"]
mod tests;
