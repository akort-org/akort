use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::resources::Resources;
use akort_daemon_harness::provider_wiring::production;
#[cfg(test)]
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_updater::updater::activate::{
    IMAGE_ID_ARG, IMAGE_REEXEC_ENV, installed_path, own_image_id,
};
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
use self::update_runtime::{InstallStart, Installed, enter_installation};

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
#[path = "akortd/resources.rs"]
mod resources;
#[path = "akortd/run.rs"]
mod run;
#[path = "akortd/shims.rs"]
mod shims;
#[path = "akortd/tray_host.rs"]
mod tray_host;
#[path = "akortd/update_runtime.rs"]
mod update_runtime;
#[path = "akortd/writer_exit.rs"]
mod writer_exit;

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
    // First: another akortd asks this before it knows whether this image can do anything else.
    if std::env::args_os().nth(1).as_deref() == Some(OsStr::new(IMAGE_ID_ARG)) {
        println!("{}", own_image_id());
        return ExitCode::SUCCESS;
    }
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
    writer_exit::arm();
    match start() {
        Ok(code) => code,
        Err(StartupError::Usage(message)) => {
            eprintln!("{message}");
            ExitCode::from(2)
        }
        Err(StartupError::Failed(message)) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
        Err(StartupError::WriterFailed(message)) => {
            eprintln!("{message}");
            writer_exit::exit_now(writer_exit::WRITER_FAILED_EXIT)
        }
    }
}

/// Runs the update preflight or the daemon that the command line asks for.
fn start() -> Result<ExitCode, StartupError> {
    // Read once, before any update can swap the binary: afterwards Linux reports the unlinked inode as "<path> (deleted)".
    let install_path = std::env::current_exe()
        .map(installed_path)
        .map_err(|error| {
            StartupError::Failed(format!("akortd: cannot locate the akortd binary: {error}"))
        })?;
    let args = parse(std::env::args().skip(1), |name| std::env::var_os(name))
        .map_err(StartupError::Usage)?;
    // It takes no install lock, because the akortd that runs it holds them all.
    if args.update_preflight {
        // Refused here too, so an update to an akortd that could not start is never committed.
        #[cfg(unix)]
        let args = require_shim(args, &install_path, cfg!(debug_assertions))
            .map_err(StartupError::Usage)?;
        return preflight_update(&args).map(|()| ExitCode::SUCCESS);
    }
    let reexecs = std::env::var_os(IMAGE_REEXEC_ENV);
    // Before the shim is looked up, which settling an interrupted update may put back.
    let entered = enter_installation(install_path.clone(), &own_image_id(), reexecs.as_deref())
        .map_err(|error| StartupError::Failed(format!("akortd: {error}")))?;
    let installed = match entered {
        InstallStart::Continue(installed) => installed,
        InstallStart::Reexecute { count } => {
            let desktops = std::env::var_os(HANDOVER_ENV);
            return Ok(reexec(&install_path, desktops, Some(count)));
        }
    };
    #[cfg(unix)]
    let args =
        require_shim(args, &install_path, cfg!(debug_assertions)).map_err(StartupError::Usage)?;
    // Here, because it blocks and the providers need its result.
    let resources = resources::probe(&args)?;
    let (args, providers) =
        with_providers(args, &install_path, &resources).map_err(StartupError::Usage)?;
    let (outcome, desktops) = if args.tray {
        serve_with_tray(args, providers, resources, installed, akort_tray::host)
    } else {
        let daemon = run(args, providers, resources, installed, None);
        (on_runtime(daemon), None)
    };
    Ok(match outcome? {
        None => ExitCode::SUCCESS,
        Some(binary) => reexec(&binary, desktops, None),
    })
}

fn preflight_update(args: &Args) -> Result<(), StartupError> {
    let supervisor = args
        .preflight_update_id
        .is_some()
        .then(watch_supervisor_stdin);
    let alive = || {
        supervisor
            .as_ref()
            .is_none_or(|alive| alive.load(std::sync::atomic::Ordering::Acquire))
    };
    run_update_preflight(args, &alive)
}

/// Completes the arguments from this machine and builds the providers from them.
fn with_providers(
    mut args: Args,
    install_path: &std::path::Path,
    resources: &Resources,
) -> Result<(Args, Arc<ProviderRegistry>), String> {
    if args.mcp_bridge.is_none() {
        args.mcp_bridge = sibling_bridge(install_path);
    }
    args.mcp_bridge = args.mcp_bridge.take().map(normalize_bridge).transpose()?;
    args.user_home = absolute_user_home(akort_daemon_routing::routing::accounts::env_user_home());
    let mut settings = provider_settings(&args);
    settings.containment = settings.containment.with_placements(resources.placements());
    let providers = production(&settings).map_err(|error| format!("akortd: {error}"))?;
    if args.mcp_bridge.is_none() {
        tracing::warn!(
            "no --mcp-bridge / {MCP_BRIDGE_ENV} and no {BRIDGE_BINARY} next to akortd: claude sessions refuse to launch"
        );
    }
    Ok((args, providers))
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
    // Neither a restart nor a failed writer waits for a stuck blocking task; the process ends or is replaced.
    if matches!(outcome, Ok(Some(_)) | Err(StartupError::WriterFailed(_))) {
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
    resources: Arc<Resources>,
    installed: Installed,
    host: impl FnOnce(akort_tray::TrayPort, Box<dyn FnOnce() -> Hosted + Send>) -> Hosted,
) -> (RunOutcome, Option<OsString>) {
    let (port, mut tray) = TrayHost::new(TrayOptions {
        state_dir: args.state_dir.clone(),
        install_path: installed.path.clone(),
        desktop_bin: args.desktop_bin.clone(),
        managed: args.desktop_managed,
    });
    #[cfg(unix)]
    if let Some(handed) = std::env::var_os(HANDOVER_ENV) {
        tray.adopt_desktops(&handed);
    }
    let worker = move || {
        let handle = tray.handle();
        let daemon = run(args, providers, resources, installed, Some(handle));
        let outcome = on_runtime(tray.drive(Box::pin(daemon)));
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

/// `image_reexecs` is set only when the installed image differs from this one; any other successor counts from 0 again.
fn successor(
    binary: &std::path::Path,
    desktops: Option<OsString>,
    image_reexecs: Option<u32>,
) -> std::process::Command {
    let mut command = std::process::Command::new(binary);
    command.args(std::env::args_os().skip(1));
    match desktops {
        Some(desktops) => command.env(HANDOVER_ENV, desktops),
        None => command.env_remove(HANDOVER_ENV),
    };
    match image_reexecs {
        Some(count) => command.env(IMAGE_REEXEC_ENV, count.to_string()),
        None => command.env_remove(IMAGE_REEXEC_ENV),
    };
    command
}

/// Replaces this process with `binary` under the same arguments; the state dir must be released, and the exec frees the install locks.
fn reexec(
    binary: &std::path::Path,
    desktops: Option<OsString>,
    image_reexecs: Option<u32>,
) -> ExitCode {
    let mut command = successor(binary, desktops, image_reexecs);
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
    /// The writer panicked while the store opened: only `exit_now` may end the process.
    WriterFailed(String),
}

#[cfg(all(test, unix))]
#[path = "akortd/quit_during_update.rs"]
mod quit_during_update;

#[cfg(test)]
#[path = "akortd/tests/mod.rs"]
mod tests;
