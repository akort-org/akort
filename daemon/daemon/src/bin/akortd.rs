#[cfg(test)]
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use akort_daemon_harness::adapters::claude::McpBridge;
#[cfg(all(test, unix))]
use akort_daemon_harness::provider_wiring::AccountPort;
use akort_daemon_harness::provider_wiring::production;
#[cfg(test)]
use akort_daemon_kernel::state::{AccountEndpoint, SecretRef};
#[cfg(test)]
use akort_daemon_mesh::coord_tunnel::{CoordConfig, WakePrivacy};
#[cfg(test)]
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
#[cfg(test)]
use akort_providers::pool::RuntimeAdapter;
use akort_providers::registry::ProviderRegistry;
#[cfg(all(test, unix))]
use akort_providers::registry::RuntimeTable;
#[cfg(test)]
use base64::Engine;

use self::args::{Args, MCP_BRIDGE_ENV, absolute_user_home, parse, provider_settings};
#[cfg(test)]
use self::args::{
    COORD_URL_ENV, USAGE, WORKSPACES_ENV, forge_token_entry, route_endpoint_entry,
    validate_windows_state_dir_arg,
};
#[cfg(all(test, unix))]
use self::boot::probe_cgroup_delegation;
#[cfg(test)]
use self::boot::{
    boot_then_mode2, drain_boot_failure, egress_policy, join_lane_movers,
    wrap_adapters_with_agent_sockets,
};
#[cfg(all(test, unix))]
use self::listeners::{SocketFiles, bind_listeners};
#[cfg(test)]
use self::mcp_setup::load_or_create_mcp_hmac_key;
use self::mcp_setup::{normalize_bridge, sibling_bridge};
#[cfg(test)]
use self::preflight::{paths_overlap, validate_startup_config};
use self::preflight::{run_update_preflight, watch_supervisor_stdin};
use self::run::run;
#[cfg(unix)]
use self::shims::require_shim;
#[cfg(all(test, unix))]
use self::shims::{
    ShimReapSummary, check_shim_present, preserved_shim_ids, reap_orphan_shims_with,
    resolve_shim_binary, sweep_shims_on_operator_stop_with,
};
use self::tray_host::{HANDOVER_ENV, TrayHost, TrayOptions};
#[cfg(test)]
use self::update_runtime::{UpdateRuntime, rolled_back_relaunch};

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
mod tests {
    use super::*;

    /// Absolute on every platform: Windows refuses a root-relative `/s` state dir.
    #[cfg(windows)]
    const S_DIR: &str = r"C:\s";
    #[cfg(not(windows))]
    const S_DIR: &str = "/s";
    #[cfg(windows)]
    const TMP_S_DIR: &str = r"C:\tmp\s";
    #[cfg(not(windows))]
    const TMP_S_DIR: &str = "/tmp/s";
    #[cfg(windows)]
    const CGROUP_DIR: &str = r"C:\cgroup\akort";
    #[cfg(not(windows))]
    const CGROUP_DIR: &str = "/sys/fs/cgroup/akort";

    fn test_install_path() -> PathBuf {
        std::env::current_exe().expect("test binary path")
    }

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |name| {
            vars.iter()
                .find(|(var, _)| var == name)
                .map(|(_, value)| value.clone())
        }
    }

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    fn args(raw: &[&str]) -> impl Iterator<Item = String> {
        raw.iter()
            .map(|arg| (*arg).to_owned())
            .collect::<Vec<_>>()
            .into_iter()
    }

    #[test]
    fn workspaces_merge_env_and_repeated_flags() {
        let joined = std::env::join_paths(["env-a=/srv/a", "", "env-b=/srv/b"]).unwrap();
        let parsed = parse(
            args(&["--state-dir", S_DIR, "--workspace", "cli=/srv/c=d"]),
            env(&[(WORKSPACES_ENV, joined.to_str().unwrap())]),
        )
        .unwrap();
        assert_eq!(
            parsed.workspaces,
            [
                ("env-a".to_owned(), PathBuf::from("/srv/a")),
                ("env-b".to_owned(), PathBuf::from("/srv/b")),
                ("cli".to_owned(), PathBuf::from("/srv/c=d")),
            ]
        );
    }

    #[test]
    fn the_tray_flags_parse_and_need_the_tray() {
        const DESKTOP: &str = if cfg!(windows) {
            r"C:\bin\akort-desktop.exe"
        } else {
            "/bin/akort-desktop"
        };
        let parsed = |flags: &[&str]| {
            let flags = [&["--state-dir", S_DIR], flags].concat();
            parse(args(&flags), no_env)
                .map(|args| (args.tray, args.desktop_bin, args.desktop_managed))
        };
        assert_eq!(parsed(&[]), Ok((false, None, false)));
        assert_eq!(parsed(&["--tray"]), Ok((true, None, false)));
        assert_eq!(
            parsed(&["--desktop-managed", "--desktop-bin", DESKTOP, "--tray"]),
            Ok((true, Some(PathBuf::from(DESKTOP)), true))
        );
        for bad in [
            &["--desktop-managed"][..],
            &["--desktop-bin", DESKTOP],
            &["--tray", "--desktop-bin", "akort-desktop"],
            &["--tray", "--desktop-bin"],
        ] {
            assert!(parsed(bad).is_err(), "{bad:?}");
        }
        for flag in ["--tray", "--desktop-bin", "--desktop-managed"] {
            assert!(USAGE.contains(flag), "{flag}");
        }
    }

    #[test]
    fn a_restart_does_not_wait_for_a_stuck_blocking_task() {
        let (_held, hold) = std::sync::mpsc::channel::<()>();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let outcome = on_runtime(async move {
                tokio::task::spawn_blocking(move || hold.recv());
                Ok(Some(PathBuf::from("next")))
            });
            done.send(outcome.is_ok())
        });
        assert_eq!(finished.recv_timeout(Duration::from_secs(20)), Ok(true));
    }

    #[test]
    fn malformed_workspace_entries_are_startup_errors() {
        for bad in ["nodir", "=/srv/x", " =/srv/x", "id="] {
            assert!(
                parse(args(&["--state-dir", S_DIR, "--workspace", bad]), no_env).is_err(),
                "{bad:?}"
            );
            assert!(
                parse(args(&["--state-dir", S_DIR]), env(&[(WORKSPACES_ENV, bad)])).is_err(),
                "env {bad:?}"
            );
        }
        assert!(parse(args(&["--state-dir", S_DIR, "--workspace"]), no_env).is_err());
    }

    fn providers_of(args: &Args) -> Arc<ProviderRegistry> {
        production(&provider_settings(args)).expect("provider registry")
    }

    #[test]
    fn every_flag_a_provider_needs_reaches_its_settings() {
        for allow in [false, true] {
            let mut flags = vec![
                "--state-dir",
                "/var/akort",
                "--mcp-bridge",
                "/usr/bin/akort-mcp",
                "--mcp-bridge-arg",
                "--stdio",
                "--adapter-bin",
                "antigravity=/opt/ag/bin/antigravity",
                "--adapter-bin",
                "claude=/opt/claude",
            ];
            if allow {
                flags.push("--allow-uncontained-local-workers");
            }
            let mut parsed = parse(args(&flags), env(&[("PATH", "/opt/bin:/usr/bin")])).unwrap();
            assert_eq!(parsed.user_home, None, "only main reads the user's home");
            parsed.user_home = Some(PathBuf::from("/home/someone"));
            let settings = provider_settings(&parsed);
            assert_eq!(settings.state_dir, Some(PathBuf::from("/var/akort")));
            assert_eq!(
                settings.mcp_bridge,
                Some(McpBridge {
                    command: "/usr/bin/akort-mcp".into(),
                    args: vec!["--stdio".into()],
                })
            );
            assert_eq!(
                settings.bridge_path,
                Some(PathBuf::from("/usr/bin/akort-mcp")),
                "the egress forwarder is the same bridge binary"
            );
            assert_eq!(settings.containment.allow_uncontained_local_workers, allow);
            assert!(
                settings.egress_proxy,
                "a CLI reaches its provider through the agent's egress proxy"
            );
            assert_eq!(
                settings.binaries,
                BTreeMap::from([
                    (
                        "antigravity".into(),
                        PathBuf::from("/opt/ag/bin/antigravity")
                    ),
                    ("claude".into(), PathBuf::from("/opt/claude")),
                ])
            );
            assert_eq!(settings.user_home, parsed.user_home);
            assert_eq!(
                settings.search_path,
                Some(OsString::from("/opt/bin:/usr/bin"))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_sign_in_finds_its_cli_on_the_daemon_path_and_names_a_missing_path() {
        use akort_daemon_routing::routing::provider_port::AccountProviders;
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("akortd-path-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("codex");
        std::fs::write(&cli, b"").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let flags = ["--state-dir", S_DIR];
        let parsed = parse(args(&flags), env(&[("PATH", dir.to_str().unwrap())])).unwrap();
        let port = AccountPort(providers_of(&parsed));
        assert_eq!(port.login_blocker("codex"), None);
        let command = port.login_command("codex", &dir).unwrap().unwrap();
        assert_eq!(command.binary, cli);

        let port = AccountPort(providers_of(&parse(args(&flags), no_env).unwrap()));
        let blocker = port.login_blocker("codex").unwrap();
        assert!(blocker.contains("akortd has no PATH"), "{blocker}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn route_endpoints_and_the_delegated_cgroup_parse() {
        let parsed = parse(
            args(&[
                "--state-dir",
                S_DIR,
                "--route-endpoint",
                "acct-a=https://llm.example:8443/v1;secret=env:LLM_KEY",
                "--route-endpoint",
                "acct-b=https://b.example;secret=file:/etc/akort/b.key",
                "--route-endpoint",
                "acct-c=http://127.0.0.1:8080",
                "--cgroup-delegated",
                CGROUP_DIR,
            ]),
            no_env,
        )
        .unwrap();
        assert_eq!(
            parsed.route_endpoints["acct-a"],
            AccountEndpoint {
                url: "https://llm.example:8443/v1".into(),
                secret: Some(SecretRef::Env("LLM_KEY".into())),
            }
        );
        assert_eq!(
            parsed.route_endpoints["acct-b"].secret,
            Some(SecretRef::File("/etc/akort/b.key".into()))
        );
        assert_eq!(parsed.route_endpoints["acct-c"].secret, None);
        assert_eq!(parsed.cgroup_delegated, Some(PathBuf::from(CGROUP_DIR)));
        let bare = parse(args(&["--state-dir", S_DIR]), no_env).unwrap();
        assert!(bare.route_endpoints.is_empty() && bare.cgroup_delegated.is_none());
    }

    #[test]
    fn secret_env_names_refuse_hyphens_assignments_and_blanks_without_echoing_them() {
        let hyphenated =
            route_endpoint_entry("acct=https://example.com;secret=env:ROUTE-API-KEY").unwrap_err();
        assert!(!hyphenated.contains("ROUTE-API-KEY"), "{hyphenated}");

        let assigned =
            route_endpoint_entry("acct=https://example.com;secret=env:KEY=hunter2").unwrap_err();
        assert!(!assigned.contains("hunter2"), "{assigned}");

        assert!(route_endpoint_entry("acct=https://example.com;secret=env:").is_err());

        let forge_err = forge_token_entry("github=env:A-B").unwrap_err();
        assert!(!forge_err.contains("A-B"), "{forge_err}");
    }

    #[test]
    fn forge_token_flag_parses_and_rejects_bad_or_secret_shaped_input_without_echoing() {
        let env_token = parse(
            args(&["--state-dir", S_DIR, "--forge-token", "github=env:GH_TOKEN"]),
            no_env,
        )
        .unwrap();
        assert_eq!(
            env_token.forge_tokens["github"],
            SecretRef::Env("GH_TOKEN".into())
        );
        let file_token = parse(
            args(&[
                "--state-dir",
                S_DIR,
                "--forge-token",
                "github=file:/run/secrets/gh",
            ]),
            no_env,
        )
        .unwrap();
        assert_eq!(
            file_token.forge_tokens["github"],
            SecretRef::File("/run/secrets/gh".into())
        );
        let duplicate = parse(
            args(&[
                "--state-dir",
                S_DIR,
                "--forge-token",
                "github=env:A",
                "--forge-token",
                "github=env:B",
            ]),
            no_env,
        )
        .err()
        .expect("duplicate --forge-token should fail");
        assert!(
            duplicate.contains("duplicate entry for github"),
            "{duplicate}"
        );

        let unknown = parse(
            args(&["--state-dir", S_DIR, "--forge-token", "gitlab=env:GH_TOKEN"]),
            no_env,
        )
        .err()
        .expect("unknown forge should fail");
        assert!(
            !unknown.contains("gitlab") && !unknown.contains("GH_TOKEN"),
            "{unknown}"
        );

        let secret_shaped = parse(
            args(&[
                "--state-dir",
                S_DIR,
                "--forge-token",
                "github=ghp_supersecret123",
            ]),
            no_env,
        )
        .err()
        .expect("secret-shaped --forge-token should fail");
        assert!(
            !secret_shaped.contains("ghp_supersecret123"),
            "{secret_shaped}"
        );

        let equals_env = parse(
            args(&["--state-dir", S_DIR, "--forge-token=github=env:GH_TOKEN"]),
            no_env,
        )
        .unwrap();
        assert_eq!(
            equals_env.forge_tokens["github"],
            SecretRef::Env("GH_TOKEN".into())
        );
        let equals_secret = parse(
            args(&[
                "--state-dir",
                S_DIR,
                "--forge-token=github=ghp_supersecret456",
            ]),
            no_env,
        )
        .err()
        .expect("secret-shaped equals --forge-token should fail");
        assert!(
            !equals_secret.contains("ghp_supersecret456"),
            "{equals_secret}"
        );
        let bad_env_name = parse(
            args(&[
                "--state-dir",
                S_DIR,
                "--forge-token",
                "github=env:GH_TOKEN=supersecret789",
            ]),
            no_env,
        )
        .err()
        .expect("env name containing = should fail");
        assert!(!bad_env_name.contains("supersecret789"), "{bad_env_name}");
    }

    #[test]
    fn malformed_route_endpoints_and_cgroup_dirs_are_startup_errors() {
        for bad in [
            "acct",
            "=https://x",
            "acct=ftp://x",
            "acct=https://x;secret=env:",
            "acct=https://x;secret=file:relative",
            "acct=https://x;secret=vault:k",
            "acct=https://x;token=env:K",
        ] {
            assert!(
                parse(
                    args(&["--state-dir", S_DIR, "--route-endpoint", bad]),
                    no_env
                )
                .is_err(),
                "{bad:?}"
            );
        }
        let twice = args(&[
            "--state-dir",
            S_DIR,
            "--route-endpoint",
            "a=https://x",
            "--route-endpoint",
            "a=https://y",
        ]);
        assert!(parse(twice, no_env).is_err());
        let relative = args(&["--state-dir", S_DIR, "--cgroup-delegated", "cg"]);
        assert!(parse(relative, no_env).is_err());
    }

    fn held_agent(account: &str) -> akort_daemon_kernel::state::AgentMeta {
        let mut meta = akort_daemon_kernel::state::AgentMeta {
            mission_id: "m".into(),
            turn_id: "t".into(),
            turn_generation: 1,
            ..Default::default()
        };
        meta.hold = Some(akort_daemon_kernel::state::AgentHold {
            reason: akort_daemon_kernel::state::HoldReason::Outage {
                account: account.to_owned(),
                class: akort_proto::v1::ErrorClass::TransientNetwork as i32,
                retry_after_until_ms: None,
                resets_at: None,
            },
            since_ms: 1,
        });
        meta
    }

    fn endpoint(url: &str) -> AccountEndpoint {
        AccountEndpoint {
            url: url.to_owned(),
            secret: None,
        }
    }

    fn coord_args(list: &[&str], url: Option<&str>) -> Result<Args, String> {
        let vars: Vec<(&str, &str)> = url.map(|url| (COORD_URL_ENV, url)).into_iter().collect();
        parse(args(list), env(&vars))
    }

    #[test]
    fn without_coord_url_mode2_is_off() {
        let parsed = coord_args(&["--state-dir", TMP_S_DIR], None).expect("parse");
        let config = parsed.coord.config().expect("config");
        assert!(!config.enabled);
        assert!(config.tls.is_none(), "no TLS config, no egress");
        let blank = coord_args(&["--state-dir", TMP_S_DIR], Some(" ")).expect("parse");
        assert!(!blank.coord.config().expect("config").enabled);
    }

    #[tokio::test]
    async fn mode2_never_starts_when_boot_reconciliation_fails() {
        let dir = std::env::temp_dir().join(format!("akortd-mode2-boot-{}", std::process::id()));
        let daemon = Arc::new(AkortDaemon::open(DaemonConfig::new(&dir)).unwrap());
        let config = || {
            coord_args(&["--state-dir", TMP_S_DIR], None)
                .expect("parse")
                .coord
                .config()
                .expect("config")
        };
        let started = std::sync::atomic::AtomicUsize::new(0);
        let start = |_: &Arc<AkortDaemon>, _: CoordConfig| {
            started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        };

        let failed = boot_then_mode2(
            &daemon,
            async { Err("reconcile failed".to_owned()) },
            config(),
            start,
        )
        .await;
        assert_eq!(failed, Err("reconcile failed".to_owned()));
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);

        boot_then_mode2(&daemon, async { Ok(()) }, config(), start)
            .await
            .expect("boot ok");
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 1);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn forge_provisioning_failure_prevents_mode2_and_drains_boot_resources() {
        let dir =
            std::env::temp_dir().join(format!("akortd-forge-boot-fail-{}", std::process::id()));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
        let authority = Arc::new(akort_daemon_mcp::mcp::McpTokenAuthority::new().unwrap());
        let pool = akort_daemon_mcp::mcp::ExternalMcpPool::with_config(
            akort_daemon_mcp::mcp::ExternalPoolConfig::from_daemon(&daemon),
        );
        let gateway = akort_daemon_mcp::mcp::McpGateway::with_seams(
            daemon.clone(),
            authority,
            Arc::new(pool),
            akort_daemon_mcp::mcp::McpGatewayConfig::new(),
            Arc::new(akort_daemon_mcp::mcp::advisories::AdvisoryTracker::new()),
            Arc::new(akort_daemon_harness::doc_hints::DocHints::new(
                daemon.clone(),
            )),
        );
        let agent_sockets = akort_daemon_harness::agent_sockets::AgentSockets::new(
            daemon.state_dir().to_path_buf(),
            gateway.clone(),
            None,
        );
        let hibernator = Arc::new(akort_daemon_harness::hibernation::Hibernator::new(
            daemon.clone(),
            akort_daemon_harness::memory::default_sampler(),
            Arc::new(akort_daemon_kernel::clock::SystemClock),
            Arc::new(akort_daemon_containment::process::ProcfsHost),
        ));
        let drain_consumer = akort_daemon_mcp::mcp::drain::spawn_mcp_drain_consumer(
            daemon.clone(),
            gateway.pool().clone(),
        );
        let mesh_sweep = akort_daemon_mesh::host_keys::start(&daemon);
        let config = || {
            coord_args(&["--state-dir", TMP_S_DIR], None)
                .expect("parse")
                .coord
                .config()
                .expect("config")
        };
        let started = std::sync::atomic::AtomicUsize::new(0);
        let start = |_: &Arc<AkortDaemon>, _: CoordConfig| {
            started.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        };
        let tokens = BTreeMap::from([(
            "github".to_owned(),
            SecretRef::File(dir.join("missing-token").to_string_lossy().into_owned()),
        )]);
        let boot = async {
            akort_daemon_supervisor::pr_poller::provision_forge_tokens(&daemon, &tokens)
                .await
                .map_err(|error| format!("forge token provisioning failed: {error}"))?;
            Ok::<(), String>(())
        };
        let failed = boot_then_mode2(&daemon, boot, config(), start).await;
        assert!(
            failed
                .as_ref()
                .is_err_and(|error| error.contains("forge token provisioning failed")),
            "{failed:?}"
        );
        assert_eq!(started.load(std::sync::atomic::Ordering::SeqCst), 0);

        let turn_ledger = akort_daemon_harness::settle::TurnLedger::new(daemon.clone());
        drain_boot_failure(
            &daemon,
            &hibernator,
            &agent_sockets,
            &gateway,
            drain_consumer,
            &turn_ledger,
            mesh_sweep,
        )
        .await;
        assert!(
            !akort_daemon_mission::dispatch_gate::DispatchGate::admission_open(hibernator.as_ref()),
            "dispatch admission closed on boot failure"
        );
        assert!(
            daemon.host(|_| Ok(())).await.is_err(),
            "daemon store stopped on boot failure"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_state_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "akortd-{label}-{}",
            &uuid::Uuid::now_v7().simple().to_string()[20..]
        ))
    }

    #[test]
    fn an_empty_or_blank_state_dir_is_a_usage_error() {
        for blank in ["", " ", "\t \n"] {
            let error = parse(args(&["--state-dir", blank]), no_env)
                .err()
                .unwrap_or_else(|| panic!("{blank:?} must be refused"));
            assert!(
                error.contains("--state-dir must name a directory") && error.contains(USAGE),
                "{error}"
            );
        }
    }

    #[test]
    fn the_windows_state_dir_validator_refuses_every_ambiguous_form() {
        for bad in [
            "",
            "   ",
            "C:",
            "C:foo",
            r"c:bar\baz",
            r"\foo",
            "/foo",
            r"\\?\C:\akort",
            r"\\.\C:\akort",
            r"\??\C:\akort",
            r"\\server\share\akort",
            "//server/share",
            r"C:\akort\..\other",
            r"..\akort",
            r".\akort",
            r"C:\akort\trailing.",
            r"C:\akort\trailing ",
            r"C:\akort\NUL",
            r"C:\akort\com1.txt",
            r"C:\akort\LPT²",
            r"C:\ak*rt",
            r"C:\akort\a:b",
            "C:\\akort\\ctrl\u{7}",
        ] {
            assert!(validate_windows_state_dir_arg(bad).is_err(), "{bad:?}");
        }
        for good in [
            r"C:\akort",
            "C:/akort/state",
            r"d:\Users\me\AppData\akort\",
            r"rel\state",
            "rel/state",
            "state",
            r"C:\akort\com10",
            r"C:\akort\.hidden",
        ] {
            assert!(
                validate_windows_state_dir_arg(good).is_ok(),
                "{good:?}: {:?}",
                validate_windows_state_dir_arg(good)
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_parse_refuses_drive_relative_and_device_state_dirs() {
        for bad in [
            "C:foo",
            r"\foo",
            r"\\?\C:\akort",
            r"\\server\share",
            r"C:\a\..\b",
        ] {
            assert!(
                parse(args(&["--state-dir", bad]), no_env).is_err(),
                "{bad:?}"
            );
        }
        let parsed = parse(args(&["--state-dir", r"C:\akort"]), no_env).unwrap();
        assert_eq!(parsed.state_dir, PathBuf::from(r"C:\akort"));
    }

    #[test]
    fn update_flags_parse_with_a_six_hour_default_check() {
        let bare = parse(args(&["--state-dir", S_DIR]), no_env).unwrap();
        assert!(!bare.update_preflight);
        assert_eq!(bare.update_check_interval_secs, 21_600);
        let set = parse(
            args(&[
                "--state-dir",
                S_DIR,
                "--update-preflight",
                "--update-check-interval-secs",
                "0",
            ]),
            no_env,
        )
        .unwrap();
        assert!(set.update_preflight);
        assert_eq!(set.update_check_interval_secs, 0);
        for bad in ["-1", "soon", ""] {
            let raw = ["--state-dir", S_DIR, "--update-check-interval-secs", bad];
            assert!(parse(args(&raw), no_env).is_err(), "{bad:?}");
        }
        assert!(
            parse(
                args(&["--state-dir", S_DIR, "--update-check-interval-secs"]),
                no_env
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn bad_config_fails_before_any_state_is_created() {
        let ca = temp_state_dir("bad-ca").with_extension("pem");
        std::fs::write(&ca, b"not a certificate").unwrap();
        let ca = ca.to_string_lossy().into_owned();
        let cases: [(&str, Vec<&str>); 3] = [
            (
                "bad --coord-ca",
                vec!["--coord-url", "https://relay.example", "--coord-ca", &ca],
            ),
            ("non-loopback plaintext", vec!["--listen", "0.0.0.0:0"]),
            (
                "work root without lanes",
                vec!["--mesh-work-root", "/tmp/akortd-wr"],
            ),
        ];
        for (label, extra) in cases {
            let dir = temp_state_dir("precheck");
            let state_dir = dir.to_string_lossy().into_owned();
            let mut raw = vec!["--state-dir", state_dir.as_str()];
            raw.extend(extra);
            let parsed = parse(args(&raw), no_env).expect("parse");
            let providers = providers_of(&parsed);
            assert!(
                run(parsed, providers, test_install_path(), None)
                    .await
                    .is_err(),
                "{label}"
            );
            assert!(
                !dir.exists(),
                "{label} created the state dir (DB, akortd.lock, session.token or sockets)"
            );
        }
        let _ = std::fs::remove_file(&ca);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tcp_binds_before_any_ipc_socket() {
        let dir = temp_state_dir("tcp-first");
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
        // A directory at the socket path makes a UDS-first bind fail with a different error.
        std::fs::create_dir(dir.join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE)).unwrap();
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let failed = bind_listeners(&daemon, &dir, Some(occupied.local_addr().unwrap()), None)
            .await
            .err()
            .expect("the TCP port is taken");
        assert!(failed.contains("cannot listen"), "{failed}");
        assert!(!dir.join(akort_daemon_mcp::mcp::MCP_SOCKET_FILE).exists());
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn socket_files_never_unlink_a_successors_replacement() {
        let dir = temp_state_dir("inode");
        std::fs::create_dir_all(&dir).unwrap();
        let ours = dir.join("ours.sock");
        let replaced = dir.join("replaced.sock");
        std::fs::write(&ours, b"").unwrap();
        std::fs::write(&replaced, b"").unwrap();
        let mut sockets = SocketFiles::default();
        sockets.track(ours.clone()).expect("identity");
        sockets.track(replaced.clone()).expect("identity");
        let successor = dir.join("successor.sock");
        std::fs::write(&successor, b"successor").unwrap();
        std::fs::rename(&successor, &replaced).unwrap();
        drop(sockets);
        assert!(!ours.exists(), "our own socket file is removed");
        assert!(
            replaced.exists(),
            "a successor's file at the same path survives"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn update_preflight_checks_the_database_without_boot_side_effects() {
        let dir = temp_state_dir("preflight");
        let state_dir = dir.to_string_lossy().into_owned();
        let preflight = parse(
            args(&["--state-dir", &state_dir, "--update-preflight"]),
            no_env,
        )
        .expect("parse");
        assert!(
            run_update_preflight(&preflight, &|| true).is_err(),
            "no database is a failed preflight"
        );
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
        daemon.shutdown();
        drop(daemon);
        for file in [
            akort_daemon_kernel::ipc::SESSION_TOKEN_FILE,
            akort_daemon_kernel::ipc::BRIDGE_TOKEN_FILE,
        ] {
            let _ = std::fs::remove_file(dir.join(file));
        }
        run_update_preflight(&preflight, &|| true).expect("a healthy database passes");
        for file in [
            akort_daemon_kernel::ipc::SESSION_TOKEN_FILE,
            akort_daemon_kernel::ipc::BRIDGE_TOKEN_FILE,
            akort_daemon_kernel::ipc::UNIX_SOCKET_FILE,
            akort_daemon_mcp::mcp::MCP_SOCKET_FILE,
        ] {
            assert!(!dir.join(file).exists(), "preflight wrote {file}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn without_listen_the_local_api_is_ipc_only() {
        let parsed = parse(args(&["--state-dir", S_DIR]), no_env).unwrap();
        assert_eq!(parsed.listen, None, "no implicit loopback TCP listener");
        assert_eq!(parsed.listen_tls, None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_listener_failure_starts_nothing_and_leaves_no_socket_files() {
        let dir = PathBuf::from("/tmp").join(format!(
            "akortd-listen-{}",
            &uuid::Uuid::now_v7().simple().to_string()[20..]
        ));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
        let sockets = [
            dir.join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE),
            dir.join(akort_daemon_mcp::mcp::MCP_SOCKET_FILE),
        ];
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = occupied.local_addr().unwrap();
        for (label, listen, listen_tls) in [
            (
                "non-loopback plaintext",
                Some("0.0.0.0:0".parse().unwrap()),
                None,
            ),
            ("TCP bind", Some(taken), None),
            ("TLS bind", None, Some(taken)),
        ] {
            let failed = bind_listeners(&daemon, &dir, listen, listen_tls).await;
            assert!(failed.is_err(), "{label}");
            for path in &sockets {
                assert!(!path.exists(), "{label} left {}", path.display());
            }
        }
        let listeners = bind_listeners(&daemon, &dir, Some("127.0.0.1:0".parse().unwrap()), None)
            .await
            .expect("a failed attempt holds nothing, so a retry binds");
        assert!(sockets.iter().all(|path| path.exists()));
        drop(listeners);
        assert!(sockets.iter().all(|path| !path.exists()));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_fails_on_a_listener_bind_and_leaves_nothing_running() {
        let dir = PathBuf::from("/tmp").join(format!(
            "akortd-run-listen-{}",
            &uuid::Uuid::now_v7().simple().to_string()[20..]
        ));
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = occupied.local_addr().unwrap().to_string();
        let state_dir = dir.to_string_lossy().into_owned();
        let parsed = parse(
            args(&["--state-dir", &state_dir, "--listen", &taken]),
            no_env,
        )
        .expect("parse");
        let providers = providers_of(&parsed);
        let metrics = tokio::runtime::Handle::current().metrics();
        let alive_before = metrics.num_alive_tasks();
        let failed = run(parsed, providers, test_install_path(), None).await;
        assert!(
            matches!(&failed, Err(StartupError::Failed(message)) if message.contains("cannot listen")),
            "{failed:?}"
        );
        assert_eq!(
            metrics.num_alive_tasks(),
            alive_before,
            "a listener failure leaves no pre-boot task alive"
        );
        for file in [
            akort_daemon_kernel::ipc::UNIX_SOCKET_FILE,
            akort_daemon_mcp::mcp::MCP_SOCKET_FILE,
        ] {
            assert!(!dir.join(file).exists(), "run left {file}");
        }
        // Reopening proves the failed run released the state lock with no pre-boot task holding the daemon.
        let reopened = AkortDaemon::open(DaemonConfig::new(&dir)).expect("state released");
        reopened.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct CountingConnector(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl akort_daemon_mesh::coord_tunnel::TunnelConnector for CountingConnector {
        type Link = akort_mesh::tunnel::TunnelClient;

        fn connect(
            &self,
            _: akort_mesh::tunnel::DeliveryCursor,
        ) -> impl Future<Output = Result<Self::Link, akort_mesh::tunnel::TunnelError>> + Send
        {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending()
        }
    }

    struct CountingHttp(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl akort_daemon_mesh::coord_tunnel::CoordHttp for CountingHttp {
        fn send(
            &self,
            _: akort_daemon_mesh::coord_tunnel::HttpRequest,
        ) -> impl Future<
            Output = Result<
                akort_daemon_mesh::coord_tunnel::HttpReply,
                akort_daemon_kernel::error::DaemonError,
            >,
        > + Send {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::pending()
        }
    }

    /// Adds a Local /v1 account whose own row has no endpoint, so only a flag routes it.
    fn register_keyed(
        tx: &mut akort_daemon_kernel::storage::Tx,
        account: &str,
    ) -> Result<(), akort_daemon_kernel::error::Rejection> {
        use akort_daemon_routing::routing::accounts::{
            SourceBinding, register_source, rejection, sync_routable_account_in_tx,
        };
        let own = SourceBinding::KeyedEndpoint("https://own.example/v1");
        let row = register_source(tx, "local_v1", account, "", 0, own).map_err(rejection)?;
        sync_routable_account_in_tx(tx, &row);
        Ok(())
    }

    /// The unresolvable forge token stops the boot after the steps under test; the state is then read from a reopened daemon.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_account_that_boot_recovery_turns_off_gets_no_flag_endpoint() {
        let dir = PathBuf::from("/tmp").join(format!(
            "akortd-recovery-{}",
            &uuid::Uuid::now_v7().simple().to_string()[20..]
        ));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
        daemon
            .host(|tx| {
                register_keyed(tx, "from")?;
                register_keyed(tx, "to")?;
                // Both ends on is no finished switch, so recovery rolls back and turns the target off.
                tx.sql
                    .execute(
                        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider,
                           from_account_id, to_account_id, reason, outcome, started_at_ms)
                         VALUES ('move', ?1, 'local_v1', 'from', 'to', ?2, 'pending', 1)",
                        [
                            akort_daemon_routing::routing::accounts::MOVE_AGENT_ID,
                            akort_daemon_routing::routing::accounts::MOVE_REASON,
                        ],
                    )
                    .expect("a pending move");
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        daemon.shutdown();
        drop(daemon);

        let state_dir = dir.to_string_lossy().into_owned();
        let missing_token = format!("github=file:{state_dir}/no-token");
        let parsed = parse(
            args(&[
                "--state-dir",
                &state_dir,
                "--route-endpoint",
                "from=https://from.example",
                "--route-endpoint",
                "to=https://to.example",
                "--forge-token",
                &missing_token,
            ]),
            no_env,
        )
        .expect("parse");
        let providers = providers_of(&parsed);
        let failed = run(parsed, providers, test_install_path(), None).await;
        assert!(
            matches!(&failed, Err(StartupError::Failed(message)) if message.contains("forge token")),
            "{failed:?}"
        );

        let reopened = AkortDaemon::open(DaemonConfig::new(&dir)).expect("state released");
        let enabled = reopened
            .query_ledger(|sql| Ok(akort_daemon_routing::routing::accounts::get(sql, "to")))
            .await
            .unwrap()
            .unwrap()
            .expect("the row stays")
            .enabled;
        assert!(!enabled, "recovery turned the target off");
        reopened.read(|state| {
            let internal = &state.internal;
            assert!(internal.route_endpoints.contains_key("to"), "reconciled");
            assert_eq!(internal.accounts["to"].endpoint, None);
            assert_eq!(
                internal.accounts["from"].endpoint,
                Some(endpoint("https://from.example"))
            );
        });
        reopened.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_restart_without_a_route_flag_never_proves_a_hold_against_the_retired_endpoint() {
        let dir = std::env::temp_dir().join(format!("akortd-reconcile-{}", std::process::id()));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
        daemon
            .host(|tx| {
                for account in ["acct-a", "acct-b", "acct-c"] {
                    register_keyed(tx, account)?;
                }
                for account in ["acct-a", "acct-b"] {
                    tx.internal()
                        .agents
                        .insert(format!("agent-{account}"), held_agent(account));
                }
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();
        let probed = |daemon: &AkortDaemon| {
            daemon.read(|state| {
                akort_daemon_harness::outage::due_set(state, i64::MAX)
                    .into_iter()
                    .map(|due| (due.account, due.endpoint.map(|endpoint| endpoint.url)))
                    .collect::<BTreeMap<_, _>>()
            })
        };
        let old = ["a", "b", "c"].map(|name| {
            let url = format!("https://{name}-old.example");
            (format!("acct-{name}"), endpoint(&url))
        });
        akort_daemon_harness::routing::endpoints::reconcile_route_endpoints(&daemon, &old.into())
            .await
            .unwrap();
        assert_eq!(
            probed(&daemon)["acct-a"].as_deref(),
            Some("https://a-old.example")
        );

        let routes = BTreeMap::from([("acct-b".to_owned(), endpoint("https://b-new.example"))]);
        assert_eq!(
            akort_daemon_harness::routing::endpoints::reconcile_route_endpoints(&daemon, &routes)
                .await
                .unwrap(),
            3
        );
        let after = probed(&daemon);
        assert_eq!(
            after["acct-a"], None,
            "A's flag is gone, so its old endpoint is not a probe target"
        );
        assert_eq!(after["acct-b"].as_deref(), Some("https://b-new.example"));
        assert_eq!(
            akort_daemon_harness::routing::endpoints::reconcile_route_endpoints(&daemon, &routes)
                .await
                .unwrap(),
            0
        );

        assert_eq!(
            akort_daemon_harness::routing::endpoints::reconcile_route_endpoints(
                &daemon,
                &BTreeMap::new()
            )
            .await
            .unwrap(),
            1
        );
        assert!(
            probed(&daemon).values().all(Option::is_none),
            "no flag clears every route"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn without_coord_url_akortd_attempts_no_connection() {
        let dir = std::env::temp_dir().join(format!("akortd-mode2-off-{}", std::process::id()));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("daemon");
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let config = || {
            coord_args(&["--state-dir", TMP_S_DIR], None)
                .expect("parse")
                .coord
                .config()
                .expect("config")
        };
        let tunnel = akort_daemon_runtime::mesh_rpc::coord::start_with(
            &daemon,
            &config(),
            CountingConnector(attempts.clone()),
            CountingHttp(attempts.clone()),
        )
        .expect("off");
        assert!(tunnel.is_none());
        let production =
            akort_daemon_runtime::mesh_rpc::coord::start(&daemon, config()).expect("off");
        assert!(production.is_none());
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 0);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_an_absolute_user_home_is_kept() {
        let kept = |home: &str| absolute_user_home(Some(PathBuf::from(home)));
        for dropped in ["", ".", "home/me", "./me", "../me"] {
            assert_eq!(kept(dropped), None, "{dropped:?}");
        }
        assert_eq!(absolute_user_home(None), None);
        let absolute = std::env::temp_dir();
        assert_eq!(absolute_user_home(Some(absolute.clone())), Some(absolute));
    }

    #[test]
    fn route_inputs_follow_the_local_v1_url_policy_and_never_echo_the_value() {
        for bad in [
            "acct=http://example.com",
            "acct=https://user:hunter2@example.com",
            "acct=https://example.com?key=hunter2",
            "acct=https://exa mple.com#hunter2",
            "acct=https://example.com:0",
            "acct=hunter2",
            "acct=https://example.com;secret=file:hunter2",
        ] {
            let error = route_endpoint_entry(bad).unwrap_err();
            assert!(
                !error.contains("hunter2") && !error.contains("example.com"),
                "{error}"
            );
        }
        assert!(route_endpoint_entry("acct=http://[::1]:8080").is_ok());
    }

    #[test]
    fn a_route_flag_never_echoes_a_pasted_url_in_either_form() {
        // These pass for account ids, so only a second one is refused.
        let accepted = [
            "owner:hunter2@gpu.example?x=https://other.example/v1",
            "hunter2@gpu.example?x=https://other.example/v1",
        ];
        let pasted = [
            "https://owner:hunter2@gpu.example/v1?x=https://other.example/v1",
            "acct=https://owner:hunter2@gpu.example/v1",
            "acct=https://gpu.example/v1;secret=hunter2",
            "=https://owner:hunter2@gpu.example/v1",
            "https://owner:hunter2@gpu.example/v1",
        ];
        let refused = |raw: &[&str]| {
            let flags = [&["--state-dir", S_DIR][..], raw].concat();
            let error = parse(args(&flags), no_env).err().expect("refused");
            assert!(error.starts_with("--route-endpoint"), "{error}");
            for leaked in ["example", "owner", "hunter2"] {
                assert!(!error.contains(leaked), "{error}");
            }
        };
        for raw in pasted {
            refused(&["--route-endpoint", raw]);
            refused(&[&format!("--route-endpoint={raw}")]);
            refused(&[&format!("--route-endpoints={raw}")]);
            refused(&[&format!("--route-endpoint:{raw}")]);
        }
        for raw in accepted {
            let joined = format!("--route-endpoint={raw}");
            for flag in [&["--route-endpoint", raw][..], &[joined.as_str()][..]] {
                let once = [&["--state-dir", S_DIR][..], flag].concat();
                assert!(parse(args(&once), no_env).is_ok());
                refused(&[flag, flag].concat());
            }
        }
    }

    #[test]
    fn a_route_flag_takes_every_id_an_added_account_can_have() {
        for id in ["GPU-West", "gpu.example", "GPU West"] {
            let flag = format!("--route-endpoint={id}=https://x");
            let parsed = parse(args(&["--state-dir", S_DIR, &flag]), no_env).unwrap();
            assert!(parsed.route_endpoints.contains_key(id), "{id}");
        }
        let twice = ["--state-dir", S_DIR, "--route-endpoint=GPU-West=https://x"];
        let twice = [&twice[..], &twice[2..]].concat();
        let error = parse(args(&twice), no_env).err().expect("refused");
        assert!(error.contains("GPU-West is given twice"), "{error}");
    }

    #[test]
    fn a_route_flag_with_an_equals_sign_parses_like_the_spaced_one() {
        let joined = "--route-endpoint=acct=https://gpu.example/v1;secret=env:GPU_KEY";
        let parsed = parse(args(&["--state-dir", S_DIR, joined]), no_env).unwrap();
        let expected = AccountEndpoint {
            url: "https://gpu.example/v1".into(),
            secret: Some(SecretRef::Env("GPU_KEY".into())),
        };
        assert_eq!(parsed.route_endpoints["acct"], expected);
        let twice = ["--route-endpoint", "acct=https://x", joined];
        let twice = [&["--state-dir", S_DIR][..], &twice[..]].concat();
        assert!(parse(args(&twice), no_env).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn an_explicit_bridge_path_is_canonical_and_serves_stdio_like_the_sibling_default() {
        let dir = std::env::temp_dir().join(format!("akortd-explicit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join(BRIDGE_BINARY);
        let plain = dir.join("plain");
        std::fs::write(&plain, b"").unwrap();
        std::fs::write(&real, b"").unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let link = dir.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let canonical = std::fs::canonicalize(&real).unwrap();

        let explicit = parse(
            args(&["--state-dir", S_DIR, "--mcp-bridge", link.to_str().unwrap()]),
            no_env,
        )
        .unwrap();
        let normalized = normalize_bridge(explicit.mcp_bridge.clone().unwrap()).unwrap();
        assert_eq!(normalized.command, canonical.to_string_lossy());
        assert_eq!(
            normalized.args,
            ["stdio"],
            "the path-only form selects the stdio MCP server"
        );
        let sibling = normalize_bridge(sibling_bridge(&dir.join("akortd")).unwrap()).unwrap();
        assert_eq!(sibling, normalized);

        let settings = provider_settings(&Args {
            mcp_bridge: Some(normalized.clone()),
            ..explicit
        });
        assert_eq!(settings.mcp_bridge, Some(normalized));
        assert_eq!(settings.bridge_path, Some(canonical));

        let custom = McpBridge {
            command: real.to_string_lossy().into_owned(),
            args: vec!["--stdio".into()],
        };
        assert_eq!(normalize_bridge(custom).unwrap().args, ["--stdio"]);
        let not_a_launchable_path = [
            "akort-mcp-bridge-not-here".to_owned(),
            "/nonexistent/akort-mcp-bridge".to_owned(),
            "Cargo.toml".to_owned(),
            plain.to_string_lossy().into_owned(),
        ];
        for refused in not_a_launchable_path {
            let bridge = McpBridge {
                command: refused.clone(),
                args: Vec::new(),
            };
            assert!(normalize_bridge(bridge).is_err(), "{refused}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn the_delegated_cgroup_subtree_is_probed_at_startup() {
        assert!(probe_cgroup_delegation(std::path::Path::new("/nonexistent/akort")).is_err());
        let tmp = std::env::temp_dir();
        let error = probe_cgroup_delegation(&tmp).unwrap_err();
        assert!(
            error.contains("cgroup v2") || error.contains("delegated"),
            "{error}"
        );
        if let Some(own) = akort_daemon_containment::process::cgroup::self_delegated_root() {
            probe_cgroup_delegation(&own).unwrap();
            let link = tmp.join(format!("akortd-cgroup-link-{}", std::process::id()));
            std::os::unix::fs::symlink(&own, &link).unwrap();
            let followed = probe_cgroup_delegation(&link);
            std::fs::remove_file(&link).unwrap();
            assert!(
                followed.is_err(),
                "the operational open refuses a symlinked root"
            );
        }
    }

    #[test]
    fn coord_url_must_be_https() {
        for url in [
            "http://relay.example",
            "relay.example",
            "https://",
            "https://r.example/?x",
        ] {
            assert!(
                coord_args(&["--state-dir", TMP_S_DIR, "--coord-url", url], None).is_err(),
                "{url}"
            );
            assert!(
                coord_args(&["--state-dir", TMP_S_DIR], Some(url)).is_err(),
                "env {url}"
            );
        }
    }

    #[test]
    fn trusted_egress_upstreams_are_exact_addresses() {
        use akort_daemon_containment::containment::egress::validate_egress_target;

        let parsed = parse(
            args(&[
                "--state-dir",
                S_DIR,
                "--egress-trusted",
                "127.0.0.1:8080",
                "--egress-trusted",
                "[::1]:9090",
            ]),
            no_env,
        )
        .unwrap();
        let policy = egress_policy(&parsed.egress_trusted);
        let at = |raw: &str| validate_egress_target(raw.parse().unwrap(), &policy);
        assert!(at("127.0.0.1:8080").is_ok() && at("[::1]:9090").is_ok());
        assert!(
            at("127.0.0.1:8081").is_err(),
            "a neighbouring port stays denied"
        );
        assert!(at("10.0.0.5:8080").is_err());
        assert!(
            validate_egress_target("127.0.0.1:8080".parse().unwrap(), &egress_policy(&[])).is_err()
        );
        for bad in [
            "127.0.0.1",
            "0.0.0.0:80",
            "[::ffff:0.0.0.0]:80",
            "127.0.0.1:0",
            "localhost:80",
        ] {
            let raw = ["--state-dir", S_DIR, "--egress-trusted", bad];
            assert!(parse(args(&raw), no_env).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_default_bridge_is_the_sibling_binary_when_it_exists() {
        let dir = std::env::temp_dir().join(format!("akortd-bridge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("akortd");
        assert_eq!(sibling_bridge(&exe), None);
        std::fs::write(dir.join(BRIDGE_BINARY), b"").unwrap();
        let bridge = sibling_bridge(&exe).unwrap();
        assert_eq!(PathBuf::from(&bridge.command), dir.join(BRIDGE_BINARY));
        assert_eq!(bridge.args, ["stdio"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn usage_lists_the_route_and_cgroup_flags() {
        let help = parse(args(&["--help"]), no_env).err().unwrap();
        assert!(help.contains("--route-endpoint") && help.contains("--cgroup-delegated"));
    }

    #[test]
    fn mcp_bridge_comes_from_the_env_and_a_relative_state_dir_is_made_absolute() {
        let parsed = parse(
            args(&["--state-dir", "rel/state"]),
            env(&[(MCP_BRIDGE_ENV, "akort-mcp")]),
        )
        .unwrap();
        let settings = provider_settings(&parsed);
        assert_eq!(
            settings.mcp_bridge.map(|bridge| bridge.command),
            Some("akort-mcp".to_owned())
        );
        assert_eq!(
            settings.bridge_path, None,
            "a bare command name is not a path the sandbox can mount"
        );
        let state_dir = settings.state_dir.unwrap();
        assert!(state_dir.is_absolute() && state_dir.ends_with("rel/state"));
        assert_eq!(
            state_dir, parsed.state_dir,
            "daemon and adapters share one path"
        );
        assert!(!settings.containment.allow_uncontained_local_workers);
    }

    #[cfg(unix)]
    #[test]
    fn a_relative_state_dir_is_joined_to_the_cwd_without_following_links() {
        let cwd = std::env::current_dir().unwrap();
        let root = std::env::temp_dir().join(format!("akortd-rel-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
        let relative = up.join(root.strip_prefix("/").unwrap()).join("link");
        let parsed = parse(args(&["--state-dir", relative.to_str().unwrap()]), no_env).unwrap();
        assert!(parsed.state_dir.is_absolute());
        assert_eq!(
            parsed.state_dir,
            cwd.join(&relative),
            "resolution stays lexical"
        );
        assert!(
            parsed
                .state_dir
                .symlink_metadata()
                .unwrap()
                .file_type()
                .is_symlink(),
            "the symlink leaf is kept for the verifier to refuse"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn without_a_bridge_claude_stays_unconfigured_and_bad_adapter_flags_fail_startup() {
        let parsed = parse(args(&["--state-dir", S_DIR]), no_env).unwrap();
        assert_eq!(provider_settings(&parsed).mcp_bridge, None);
        assert!(
            parse(
                args(&["--state-dir", S_DIR, "--mcp-bridge-arg", "x"]),
                no_env
            )
            .is_err()
        );
        let unknown = parse(
            args(&["--state-dir", S_DIR, "--adapter-bin", "local-v1=/x"]),
            no_env,
        )
        .unwrap();
        let refused = production(&provider_settings(&unknown)).err().unwrap();
        assert!(refused.to_string().contains("--adapter-bin"), "{refused}");
    }

    #[test]
    fn coord_flags_build_an_enabled_config() {
        let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([4u8; 32]);
        let parsed = coord_args(
            &[
                "--state-dir",
                TMP_S_DIR,
                "--coord-url",
                "https://relay.example",
                "--coord-operator-pub",
                &key,
                "--coord-generic-wake",
            ],
            Some("http://ignored.example"),
        )
        .expect("flag overrides env");
        let config = parsed.coord.config().expect("config");
        assert!(config.enabled);
        assert_eq!(config.coordination_url, "https://relay.example");
        assert_eq!(config.operator_pub, Some([4; 32]));
        assert_eq!(config.wake_privacy, WakePrivacy::Generic);
        assert!(config.tls.is_some());
    }

    #[test]
    fn coord_options_need_a_url_and_valid_values() {
        assert!(coord_args(&["--state-dir", TMP_S_DIR, "--coord-generic-wake"], None).is_err());
        assert!(
            coord_args(
                &[
                    "--state-dir",
                    TMP_S_DIR,
                    "--coord-url",
                    "https://r.example",
                    "--coord-operator-pub",
                    "AAAA"
                ],
                None
            )
            .is_err()
        );
        let missing = coord_args(
            &[
                "--state-dir",
                TMP_S_DIR,
                "--coord-url",
                "https://r.example",
                "--coord-ca",
                "/nonexistent.pem",
            ],
            None,
        )
        .expect("parse");
        assert!(missing.coord.config().is_err());
    }

    #[tokio::test]
    async fn an_overlapping_mesh_work_root_fails_before_the_state_dir_exists() {
        for nested in [true, false] {
            let dir = temp_state_dir("overlap");
            let state_dir = dir.to_string_lossy().into_owned();
            let root = if nested {
                dir.join("work")
            } else {
                dir.parent().expect("temp parent").to_path_buf()
            };
            let root = root.to_string_lossy().into_owned();
            let parsed = parse(
                args(&[
                    "--state-dir",
                    &state_dir,
                    "--mesh-lanes",
                    "--mesh-work-root",
                    &root,
                ]),
                no_env,
            )
            .expect("parse");
            assert!(
                matches!(validate_startup_config(&parsed), Err(StartupError::Usage(message)) if message.contains("overlaps")),
                "nested={nested}"
            );
            let providers = providers_of(&parsed);
            assert!(
                run(parsed, providers, test_install_path(), None)
                    .await
                    .is_err()
            );
            assert!(
                !dir.exists(),
                "an overlapping work root created the state dir or akortd.lock"
            );
        }
        let disjoint = temp_state_dir("disjoint");
        assert!(!paths_overlap(
            &temp_state_dir("state"),
            &disjoint.join("work")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn socket_files_fail_closed_without_an_identity_and_never_unlink_a_mismatch() {
        let dir = temp_state_dir("inode-closed");
        std::fs::create_dir_all(&dir).unwrap();
        let mut sockets = SocketFiles::default();
        assert!(
            sockets.track(dir.join("vanished.sock")).is_err(),
            "a socket without a (dev, ino) is refused"
        );
        assert!(sockets.0.is_empty(), "nothing is tracked by path alone");
        let ours = dir.join("ours.sock");
        std::fs::write(&ours, b"").unwrap();
        sockets.track(ours.clone()).expect("identity");
        std::fs::remove_file(&ours).unwrap();
        std::fs::write(&ours, b"successor").unwrap();
        drop(sockets);
        assert!(ours.exists(), "a file with another inode is never unlinked");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_preflight_with_an_update_id_runs_only_under_its_live_supervisor() {
        let id_arg = akort_daemon_updater::updater::activate::PREFLIGHT_UPDATE_ID_ARG;
        assert!(
            parse(args(&["--state-dir", S_DIR, id_arg, "upd-1"]), no_env).is_err(),
            "{id_arg} needs --update-preflight"
        );
        assert!(
            parse(
                args(&["--state-dir", S_DIR, "--update-preflight", id_arg, " "]),
                no_env
            )
            .is_err()
        );
        let standalone =
            parse(args(&["--state-dir", S_DIR, "--update-preflight"]), no_env).expect("parse");
        assert_eq!(standalone.preflight_update_id, None);

        let dir = temp_state_dir("preflight-fence");
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
        daemon.shutdown();
        drop(daemon);
        let state_dir = dir.to_string_lossy().into_owned();
        let fenced = parse(
            args(&[
                "--state-dir",
                &state_dir,
                "--update-preflight",
                id_arg,
                "upd-1",
            ]),
            no_env,
        )
        .expect("parse");
        assert_eq!(fenced.preflight_update_id.as_deref(), Some("upd-1"));
        let before = std::fs::read(dir.join(akort_daemon_kernel::storage::DATABASE_FILE)).unwrap();
        let orphaned = run_update_preflight(&fenced, &|| true).expect_err("no supervisor");
        assert!(
            matches!(&orphaned, StartupError::Failed(message) if message.contains("no live update supervisor")),
            "{orphaned:?}"
        );
        assert!(
            run_update_preflight(&fenced, &|| false).is_err(),
            "a closed supervisor pipe aborts the preflight"
        );
        assert_eq!(
            std::fs::read(dir.join(akort_daemon_kernel::storage::DATABASE_FILE)).unwrap(),
            before,
            "a fenced-out preflight never touches the database"
        );
        let standalone = parse(
            args(&["--state-dir", &state_dir, "--update-preflight"]),
            no_env,
        )
        .expect("parse");
        run_update_preflight(&standalone, &|| false).expect("standalone needs no supervisor");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn lock_state(
        binary: &std::path::Path,
    ) -> akort_daemon_updater::updater::activate::UpdateLockState {
        akort_daemon_updater::updater::activate::UpdateLockState {
            schema_version: akort_daemon_updater::updater::activate::UPDATE_LOCK_SCHEMA_VERSION,
            update_id: "upd-1".into(),
            from_version: "1.0.0".into(),
            to_version: "2.0.0".into(),
            pid: 1,
            started_at_ms: 0,
            activation_committed: false,
            phase: akort_daemon_updater::updater::activate::UpdateLockPhase::Draining,
            preflight_pid: None,
            pre_update_db_path: PathBuf::new(),
            pre_update_db_sha256: None,
            pre_update_schema_version: None,
            current_binary_path: binary.to_path_buf(),
            prev_binary_path: binary.with_extension("prev"),
            candidate_binary_path: PathBuf::new(),
            binary_swapped: true,
            prev_binary_sha256: None,
            db_restored: true,
            binary_restored: true,
            handoff_path: PathBuf::new(),
            handoff_sha256: None,
            last_error: None,
        }
    }

    #[test]
    fn a_boot_rollback_relaunches_the_recorded_install_path() {
        use akort_daemon_updater::updater::activate::BootRecovery;
        let recorded = std::env::temp_dir().join("install").join("akortd");
        assert_ne!(Some(&recorded), std::env::current_exe().ok().as_ref());
        assert_eq!(
            rolled_back_relaunch(&BootRecovery::RolledBack {
                state: lock_state(&recorded),
                relaunch_required: true,
            }),
            Some(recorded.clone())
        );
        assert_eq!(
            rolled_back_relaunch(&BootRecovery::RolledBack {
                state: lock_state(&recorded),
                relaunch_required: false,
            }),
            None
        );
        assert_eq!(rolled_back_relaunch(&BootRecovery::NormalBoot), None);
    }

    fn update_runtime(
        dir: &std::path::Path,
        install_path: &std::path::Path,
    ) -> (UpdateRuntime, Arc<std::sync::atomic::AtomicBool>) {
        let daemon = AkortDaemon::open(DaemonConfig::new(dir)).unwrap();
        let hibernator = Arc::new(akort_daemon_harness::hibernation::Hibernator::new(
            daemon.clone(),
            akort_daemon_harness::memory::default_sampler(),
            Arc::new(akort_daemon_kernel::clock::SystemClock),
            Arc::new(akort_daemon_containment::process::ProcfsHost),
        ));
        let operator_shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let runtime = UpdateRuntime::new(
            daemon,
            hibernator,
            Arc::new(tokio::sync::watch::channel(false).0),
            install_path.to_path_buf(),
            operator_shutdown.clone(),
            None,
        );
        (runtime, operator_shutdown)
    }

    #[tokio::test]
    async fn rollback_restarts_the_install_path_unless_the_operator_asked_to_stop() {
        use akort_daemon_updater::updater::activate::ActivationRuntimeHooks;
        let dir = temp_state_dir("operator-stop");
        let install = std::env::temp_dir().join("install").join("akortd");
        let (runtime, operator_shutdown) = update_runtime(&dir, &install);
        assert_eq!(runtime.current_binary_path().unwrap(), install);
        runtime.resume_after_rollback(true).await.unwrap();
        assert!(*runtime.stop.borrow());
        assert_eq!(runtime.take_restart(), Some(install.clone()));

        runtime.resume_after_rollback(true).await.unwrap();
        operator_shutdown.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(
            runtime.take_restart(),
            None,
            "SIGTERM during an activation exits instead of re-executing"
        );
        runtime
            .launch_committed_candidate(&install, &dir)
            .await
            .unwrap();
        assert_eq!(runtime.take_restart(), None);
        runtime.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_icon_shows_an_update_through_a_rollback() {
        use akort_daemon_updater::updater::activate::ActivationRuntimeHooks;
        use akort_tray::TrayActions;
        let dir = temp_state_dir("tray-update");
        let install = dir.join("akortd");
        let (port, host) = TrayHost::new(TrayOptions {
            state_dir: dir.clone(),
            install_path: install.clone(),
            desktop_bin: None,
            managed: false,
        });
        let (mut runtime, _) = update_runtime(&dir, &install);
        let tray = host.handle();
        tray.ready(runtime.daemon.desktop());
        runtime.tray = Some(tray.clone());
        let shows = |status: &str, actions| {
            let view = port.view.borrow();
            assert_eq!((view.status.as_str(), view.actions), (status, actions));
        };
        shows("Akort · Running", TrayActions::All);
        runtime.close_admission().await.unwrap();
        shows("Akort · Updating…", TrayActions::QuitOnly);
        runtime.terminate_candidate().await.unwrap();
        shows("Akort · Updating…", TrayActions::QuitOnly);
        runtime.resume_after_rollback(false).await.unwrap();
        shows("Akort · Updating…", TrayActions::QuitOnly);
        tray.stopping();
        runtime.close_admission().await.unwrap();
        shows("Akort · Stopping…", TrayActions::None);
        runtime.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_successor_learns_of_the_desktops_to_reap() {
        let handed = |desktops: Option<&str>| {
            let command = successor("akortd".as_ref(), desktops.map(OsString::from));
            let mut vars = command.get_envs();
            let var = vars.find(|(name, _)| *name == HANDOVER_ENV);
            var.expect("set or removed").1.map(OsString::from)
        };
        assert_eq!(handed(Some("7,9")), Some(OsString::from("7,9")));
        assert_eq!(handed(None), None, "an inherited value is not passed on");
    }

    const PRODUCTION_ADAPTER_KEYS: [&str; 5] =
        ["antigravity", "claude", "codex", "local-v1", "opencode"];

    struct StubAdapter(&'static str);

    impl RuntimeAdapter for StubAdapter {
        fn adapter_key(&self) -> &'static str {
            self.0
        }

        fn runtime_class(&self) -> akort_daemon_kernel::session::RuntimeClass {
            akort_daemon_kernel::session::RuntimeClass::InProcess
        }

        fn spawn<'a>(
            &'a self,
            _key: &'a akort_daemon_kernel::session::SessionKey,
            _spec: &'a akort_providers::pool::LaunchSpec,
            _binding: &'a akort_daemon_kernel::session::SessionBinding,
        ) -> akort_daemon_kernel::Io<
            'a,
            Result<
                akort_daemon_kernel::session::SessionLaunch,
                akort_daemon_kernel::session::PoolError,
            >,
        > {
            Box::pin(async { Err(akort_daemon_kernel::session::PoolError::Unsupported("stub")) })
        }

        fn resume<'a>(
            &'a self,
            _key: &'a akort_daemon_kernel::session::SessionKey,
            _spec: &'a akort_providers::pool::LaunchSpec,
            _external_session_id: &'a str,
            _binding: &'a akort_daemon_kernel::session::SessionBinding,
        ) -> akort_daemon_kernel::Io<
            'a,
            Result<
                akort_daemon_kernel::session::SessionLaunch,
                akort_daemon_kernel::session::PoolError,
            >,
        > {
            Box::pin(async { Err(akort_daemon_kernel::session::PoolError::Unsupported("stub")) })
        }

        fn reattach<'a>(
            &'a self,
            _key: &'a akort_daemon_kernel::session::SessionKey,
            _binding: &'a akort_daemon_kernel::session::SessionBinding,
        ) -> akort_daemon_kernel::Io<
            'a,
            Result<akort_providers::pool::Reattached, akort_providers::pool::ReattachRefused>,
        > {
            Box::pin(async { Err(akort_providers::pool::ReattachRefused::NotReconnectable) })
        }

        fn terminate<'a>(
            &'a self,
            _launch: &'a akort_daemon_kernel::session::SessionLaunch,
        ) -> akort_daemon_kernel::Io<
            'a,
            Result<
                akort_providers::pool::TerminateOutcome,
                akort_daemon_kernel::session::PoolError,
            >,
        > {
            Box::pin(async { Ok(akort_providers::pool::TerminateOutcome::NotRunning) })
        }
    }

    fn agent_sockets_for_test(
        daemon: &Arc<AkortDaemon>,
    ) -> Arc<akort_daemon_harness::agent_sockets::AgentSockets> {
        let gateway = akort_daemon_mcp::mcp::McpGateway::new(
            daemon.clone(),
            akort_daemon_mcp::mcp::McpTokenAuthority::new().unwrap(),
            akort_daemon_mcp::mcp::ExternalMcpPool::new(),
        );
        akort_daemon_harness::agent_sockets::AgentSockets::new(
            daemon.state_dir().to_path_buf(),
            gateway,
            None,
        )
    }

    #[tokio::test]
    async fn wrap_adapters_with_agent_sockets_preserves_every_production_adapter_key() {
        let dir = std::env::temp_dir().join(format!(
            "akortd-wrap-keys-{}",
            &uuid::Uuid::now_v7().simple().to_string()[20..]
        ));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).unwrap();
        let agent_sockets = agent_sockets_for_test(&daemon);
        let adapters = akort_daemon_harness::test_support::production_runtimes(Arc::new(
            akort_daemon_containment::process::ProcfsHost,
        ));
        assert_eq!(
            adapters.adapter_keys().collect::<Vec<_>>(),
            PRODUCTION_ADAPTER_KEYS
        );

        let wrapped = wrap_adapters_with_agent_sockets(adapters, &agent_sockets);

        assert_eq!(
            wrapped.adapter_keys().collect::<Vec<_>>(),
            PRODUCTION_ADAPTER_KEYS
        );
        agent_sockets.shutdown().await;
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wrap_adapters_with_agent_sockets_ensures_sockets_for_every_adapter_on_prepare() {
        let id = uuid::Uuid::now_v7().to_string();
        // Short root keeps agent-sockets/<agent>/mcp.sock under SUN_LEN.
        let dir = PathBuf::from(format!("/tmp/akw-{}", &id[id.len() - 10..]));
        std::fs::create_dir_all(&dir).unwrap();
        let daemon = AkortDaemon::open(DaemonConfig::new(dir.join("state"))).unwrap();
        let agent_sockets = agent_sockets_for_test(&daemon);
        let adapters = PRODUCTION_ADAPTER_KEYS
            .iter()
            .fold(RuntimeTable::empty(), |adapters, key| {
                adapters.with(Arc::new(StubAdapter(key)))
            });
        let wrapped = wrap_adapters_with_agent_sockets(adapters, &agent_sockets);
        let spec = akort_providers::pool::LaunchSpec {
            cwd: dir.clone(),
            model: None,
            env: BTreeMap::new(),
            scope_join: None,
        };

        let mut sockets = Vec::new();
        for (index, adapter_key) in PRODUCTION_ADAPTER_KEYS.iter().enumerate() {
            let agent_id = format!("agent{index}");
            let key = akort_daemon_kernel::session::SessionKey {
                agent_id: agent_id.clone(),
                harness_key: (*adapter_key).to_owned(),
                provider_key: "provider".to_owned(),
                account_key: "acct".to_owned(),
            };
            let socket = daemon
                .state_dir()
                .join("agent-sockets")
                .join(&agent_id)
                .join(akort_daemon_mcp::mcp::MCP_SOCKET_FILE);
            assert!(!socket.exists(), "{adapter_key}: nothing pre-creates it");
            wrapped
                .get(adapter_key)
                .expect("registered")
                .prepare(&key, &spec)
                .await
                .unwrap_or_else(|error| panic!("{adapter_key}: prepare: {error}"));
            assert!(socket.exists(), "{adapter_key}: prepare binds mcp.sock");
            sockets.push((adapter_key, socket));
        }

        agent_sockets.shutdown().await;
        for (adapter_key, socket) in sockets {
            assert!(!socket.exists(), "{adapter_key}: shutdown removes mcp.sock");
        }
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn mcp_hmac_key_persists_0600_reloads_and_refuses_symlinks_and_bad_modes() {
        let dir = temp_state_dir("mcp-hmac");
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir).with_atlas_seed()).unwrap();
        let key1 = load_or_create_mcp_hmac_key(&dir).expect("create key");
        let key_path = dir.join(MCP_HMAC_KEY_FILE);
        assert!(key_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::symlink_metadata(&key_path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "MCP HMAC key must be mode 0600");
        }
        let key2 = load_or_create_mcp_hmac_key(&dir).expect("reload key");
        assert_eq!(*key1, *key2, "key persists across restarts");

        let auth1 = akort_daemon_mcp::mcp::McpTokenAuthority::from_key(*key1);
        let auth2 = akort_daemon_mcp::mcp::McpTokenAuthority::from_key(*key2);
        let ephemeral = akort_daemon_mcp::mcp::McpTokenAuthority::new().expect("ephemeral");
        let mission_id =
            daemon.read(|state| state.internal.agents["agent-w001"].mission_id.clone());
        let minted = auth1
            .mint_agent_token(
                &daemon,
                akort_daemon_mcp::mcp::auth::MintTokenSpec {
                    agent_id: "agent-w001".into(),
                    role_key: "implementer".into(),
                    mission_id,
                    owner_epoch: 1,
                    pin_generation: 1,
                },
            )
            .await
            .expect("mint token");
        auth2
            .verify_agent_token(&daemon, minted.bearer())
            .await
            .expect("reloaded authority verifies token minted before restart");
        assert!(
            ephemeral
                .verify_agent_token(&daemon, minted.bearer())
                .await
                .is_err(),
            "different key rejects token"
        );

        std::fs::write(&key_path, [0x11u8; 16]).unwrap();
        assert!(
            load_or_create_mcp_hmac_key(&dir).is_err(),
            "short key fails closed"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(&key_path, [0x22u8; 32]).unwrap();
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(
                load_or_create_mcp_hmac_key(&dir).is_err(),
                "group/world readable key fails closed"
            );

            let real_target = dir.join("other-key");
            std::fs::write(&real_target, [0x33u8; 32]).unwrap();
            std::fs::set_permissions(&real_target, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::remove_file(&key_path).unwrap();
            std::os::unix::fs::symlink(&real_target, &key_path).unwrap();
            assert!(
                load_or_create_mcp_hmac_key(&dir).is_err(),
                "symlink key fails closed"
            );

            let dangling = dir.join("does-not-exist");
            std::fs::remove_file(&key_path).unwrap();
            std::os::unix::fs::symlink(&dangling, &key_path).unwrap();
            assert!(
                load_or_create_mcp_hmac_key(&dir).is_err(),
                "dangling symlink fails closed"
            );
            assert!(!dangling.exists(), "dangling symlink target is not created");
        }

        daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn shim_binary_resolution_handles_env_invalid_and_sibling() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_state_dir("shim-resolve");
        let bin_dir = dir.join("bin");
        let empty_dir = dir.join("empty");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&empty_dir).unwrap();

        let shim = bin_dir.join(akort_shim::BINARY_NAME);
        let non_exec = dir.join("not-exec");
        let link = dir.join("shim-link");
        std::fs::write(&shim, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(&non_exec, b"not executable").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::os::unix::fs::symlink(&shim, &link).unwrap();
        let canonical = std::fs::canonicalize(&shim).unwrap();

        let exe_with_sibling = bin_dir.join("akortd");
        let exe_without_sibling = empty_dir.join("akortd");

        assert_eq!(
            resolve_shim_binary(Some(&shim), &exe_without_sibling).unwrap(),
            Some(canonical.clone())
        );
        assert_eq!(
            resolve_shim_binary(Some(&link), &exe_without_sibling).unwrap(),
            Some(canonical.clone())
        );

        for invalid in [
            dir.join("missing-shim"),
            non_exec.clone(),
            empty_dir.clone(),
            PathBuf::new(),
        ] {
            assert!(
                resolve_shim_binary(Some(&invalid), &exe_with_sibling).is_err(),
                "invalid explicit AKORT_SHIM_BIN must fail: {}",
                invalid.display()
            );
        }

        assert_eq!(
            resolve_shim_binary(None, &exe_with_sibling).unwrap(),
            Some(canonical.clone()),
            "sibling akort-shim is discovered when env is unset"
        );
        assert_eq!(
            resolve_shim_binary(None, &exe_without_sibling).unwrap(),
            None,
            "a missing sibling resolves to no shim"
        );

        let non_exec_sibling = empty_dir.join(akort_shim::BINARY_NAME);
        std::fs::write(&non_exec_sibling, b"plain").unwrap();
        std::fs::set_permissions(&non_exec_sibling, std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert_eq!(
            resolve_shim_binary(None, &exe_without_sibling).unwrap(),
            None,
            "non-executable sibling is ignored"
        );

        let parsed = parse(
            args(&["--state-dir", S_DIR]),
            env(&[(akort_shim::ENV_SHIM_BIN, shim.to_str().unwrap())]),
        )
        .unwrap();
        let resolved =
            resolve_shim_binary(parsed.shim_binary.as_deref(), &exe_without_sibling).unwrap();
        let settings = provider_settings(&Args {
            shim_binary: resolved.clone(),
            ..parsed
        });
        assert_eq!(settings.shim_binary, resolved);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_release_build_refuses_to_start_without_a_shim_and_a_debug_build_warns() {
        let exe = std::path::Path::new("/opt/akort/bin/akortd");
        let sibling = "/opt/akort/bin/akort-shim";

        let refusal = check_shim_present(None, exe, false).unwrap_err();
        assert!(refusal.contains("AKORT_SHIM_BIN"), "{refusal}");
        assert!(refusal.contains(sibling), "{refusal}");

        let warning = check_shim_present(None, exe, true)
            .unwrap()
            .expect("a debug build warns");
        assert!(warning.contains("AKORT_SHIM_BIN"), "{warning}");
        assert!(warning.contains(sibling), "{warning}");
        assert!(warning.contains("debug build"), "{warning}");

        for debug_build in [false, true] {
            assert_eq!(
                check_shim_present(Some(std::path::Path::new(sibling)), exe, debug_build),
                Ok(None)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_update_preflight_and_a_start_share_the_shim_rule() {
        let dir = temp_state_dir("shim-rule");
        let exe = dir.join("akortd");
        let missing = dir.join("missing-shim");
        for flags in [
            &["--state-dir", S_DIR][..],
            &["--state-dir", S_DIR, "--update-preflight"][..],
        ] {
            let parsed = || parse(args(flags), no_env).expect("parse");
            let refusal = require_shim(parsed(), &exe, false)
                .err()
                .expect("a release build refuses a missing shim");
            assert!(refusal.contains("AKORT_SHIM_BIN"), "{flags:?}: {refusal}");
            assert!(require_shim(parsed(), &exe, true).is_ok(), "{flags:?}");

            for debug_build in [false, true] {
                let invalid = Args {
                    shim_binary: Some(missing.clone()),
                    ..parsed()
                };
                assert!(
                    require_shim(invalid, &exe, debug_build).is_err(),
                    "{flags:?}: an invalid AKORT_SHIM_BIN is refused in every build"
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn mock_handle(
        agent_id: &str,
        state: akort_daemon_kernel::session::HandleState,
        uri: Option<String>,
    ) -> akort_daemon_kernel::session::SessionHandle {
        akort_daemon_kernel::session::SessionHandle {
            key: akort_daemon_kernel::session::SessionKey {
                agent_id: agent_id.to_owned(),
                harness_key: "claude".to_owned(),
                provider_key: "anthropic".to_owned(),
                account_key: "acct".to_owned(),
            },
            external_session_id: None,
            state,
            process_gen: 1,
            session_gen: 1,
            resume_attempt_id: None,
            launch_marker: akort_daemon_kernel::session::LaunchMarker::Running,
            control_channel_uri: uri,
            process_group_token: None,
            session_bind_token: Some("tok".to_owned()),
            last_delivered_ordinal: 0,
            last_activity_ms: 0,
            checkpoint_ref: None,
        }
    }

    #[cfg(unix)]
    fn mock_status(mode: akort_shim::StdioMode) -> akort_shim::ShimFrame {
        akort_shim::ShimFrame::Status {
            version: akort_shim::PROTOCOL_VERSION,
            mode,
            shim_pid: std::process::id(),
            child_pid: Some(std::process::id()),
            child_alive: true,
            attached: false,
            bind_token: "tok".to_owned(),
            label: "mock".to_owned(),
            exited: None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn boot_orphan_reaper_preserves_non_terminal_skips_inherit_unlinks_stale_and_reaps_pipe()
    {
        use akort_daemon_kernel::session::HandleState;
        use akort_shim::proto::{read_client_frame, write_shim_frame};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akr-{}", &id[24..]));
        let shims_dir = root.join(akort_shim::SHIMS_DIR);
        std::fs::create_dir_all(&shims_dir).unwrap();

        let non_terminal_states = [
            ("warm", HandleState::Warm),
            ("hibernating", HandleState::Hibernating),
            ("resuming", HandleState::Resuming),
            ("hold", HandleState::RecoveryHold),
        ];
        let mut handles = Vec::new();
        let preserved_hits = Arc::new(AtomicUsize::new(0));
        let mut bg_tasks = Vec::new();
        for (label, state) in non_terminal_states {
            let sid = akort_shim::ShimId::new();
            let sock = akort_shim::socket_path(&root, &sid).unwrap();
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let hits = preserved_hits.clone();
            bg_tasks.push(tokio::spawn(async move {
                if listener.accept().await.is_ok() {
                    hits.fetch_add(1, Ordering::SeqCst);
                }
            }));
            handles.push(mock_handle(label, state, Some(akort_shim::shim_uri(&sid))));
        }

        let hibernated_id = akort_shim::ShimId::new();
        let closed_id = akort_shim::ShimId::new();
        handles.push(mock_handle(
            "hibernated",
            HandleState::Hibernated,
            Some(akort_shim::shim_uri(&hibernated_id)),
        ));
        handles.push(mock_handle(
            "closed",
            HandleState::Closed,
            Some(akort_shim::shim_uri(&closed_id)),
        ));
        let preserved = preserved_shim_ids(&handles);
        assert_eq!(preserved.len(), 4);
        assert!(!preserved.contains(&hibernated_id));
        assert!(!preserved.contains(&closed_id));

        let inherit_id = akort_shim::ShimId::new();
        let inherit_sock = akort_shim::socket_path(&root, &inherit_id).unwrap();
        let inherit_listener = tokio::net::UnixListener::bind(&inherit_sock).unwrap();
        let inherit_shutdowns = Arc::new(AtomicUsize::new(0));
        let inherit_shutdowns_task = inherit_shutdowns.clone();
        bg_tasks.push(tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = inherit_listener.accept().await else {
                    break;
                };
                match read_client_frame(&mut stream).await {
                    Ok(Some(akort_shim::ClientFrame::Inspect)) => {
                        let _ = write_shim_frame(
                            &mut stream,
                            &mock_status(akort_shim::StdioMode::Inherit),
                        )
                        .await;
                    }
                    Ok(Some(akort_shim::ClientFrame::AdminShutdown)) => {
                        inherit_shutdowns_task.fetch_add(1, Ordering::SeqCst);
                    }
                    _ => {}
                }
            }
        }));

        let pipe_sock = akort_shim::socket_path(&root, &hibernated_id).unwrap();
        let pipe_listener = tokio::net::UnixListener::bind(&pipe_sock).unwrap();
        let pipe_shutdowns = Arc::new(AtomicUsize::new(0));
        let pipe_shutdowns_task = pipe_shutdowns.clone();
        let pipe_task = tokio::spawn(async move {
            let (mut s1, _) = pipe_listener.accept().await.unwrap();
            assert_eq!(
                read_client_frame(&mut s1).await.unwrap(),
                Some(akort_shim::ClientFrame::Inspect)
            );
            write_shim_frame(&mut s1, &mock_status(akort_shim::StdioMode::Pipe))
                .await
                .unwrap();
            let (mut s2, _) = pipe_listener.accept().await.unwrap();
            assert_eq!(
                read_client_frame(&mut s2).await.unwrap(),
                Some(akort_shim::ClientFrame::AdminShutdown)
            );
            pipe_shutdowns_task.fetch_add(1, Ordering::SeqCst);
            write_shim_frame(
                &mut s2,
                &akort_shim::ShimFrame::Exited {
                    seq: 1,
                    exit: akort_shim::ExitStatusInfo {
                        code: Some(0),
                        signal: None,
                    },
                },
            )
            .await
            .unwrap();
        });

        let eof_sock = akort_shim::socket_path(&root, &closed_id).unwrap();
        let eof_listener = tokio::net::UnixListener::bind(&eof_sock).unwrap();
        let eof_task = tokio::spawn(async move {
            let (mut s1, _) = eof_listener.accept().await.unwrap();
            assert_eq!(
                read_client_frame(&mut s1).await.unwrap(),
                Some(akort_shim::ClientFrame::Inspect)
            );
            write_shim_frame(&mut s1, &mock_status(akort_shim::StdioMode::Pipe))
                .await
                .unwrap();
            let (mut s2, _) = eof_listener.accept().await.unwrap();
            assert_eq!(
                read_client_frame(&mut s2).await.unwrap(),
                Some(akort_shim::ClientFrame::AdminShutdown)
            );
            // Mid-frame EOF (2 bytes of a 4-byte length prefix) must be treated as shutdown success.
            let _ = s2.write_all(&[0x04, 0x00]).await;
            drop(s2);
        });

        let stale_id = akort_shim::ShimId::new();
        let stale_sock = akort_shim::socket_path(&root, &stale_id).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&stale_sock).unwrap());
        assert!(stale_sock.exists());

        let wedged_id = akort_shim::ShimId::new();
        let wedged_sock = akort_shim::socket_path(&root, &wedged_id).unwrap();
        let wedged_listener = tokio::net::UnixListener::bind(&wedged_sock).unwrap();
        bg_tasks.push(tokio::spawn(async move {
            let Ok((_held, _)) = wedged_listener.accept().await else {
                return;
            };
            std::future::pending::<()>().await;
        }));

        let started = tokio::time::Instant::now();
        let summary = reap_orphan_shims_with(
            &root,
            &preserved,
            Duration::from_secs(2),
            Duration::from_millis(150),
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "bounded timeout prevents wedged shim from hanging boot"
        );
        assert_eq!(
            summary,
            ShimReapSummary {
                preserved: 4,
                skipped_inherit: 1,
                reaped: 2,
                unlinked_stale: 1,
                failed: 1,
                timed_out: false,
            }
        );
        assert_eq!(preserved_hits.load(Ordering::SeqCst), 0);
        assert_eq!(inherit_shutdowns.load(Ordering::SeqCst), 0);
        assert_eq!(pipe_shutdowns.load(Ordering::SeqCst), 1);
        assert!(!stale_sock.exists(), "stale socket was unlinked");

        pipe_task.await.unwrap();
        eof_task.await.unwrap();
        for task in bg_tasks {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn boot_orphan_reaper_enforces_total_time_budget_across_many_wedged_shims() {
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akb-{}", &id[24..]));
        let shims_dir = root.join(akort_shim::SHIMS_DIR);
        std::fs::create_dir_all(&shims_dir).unwrap();

        let mut bg_tasks = Vec::new();
        for _ in 0..(SHIM_SWEEP_CONCURRENCY + 2) {
            let sid = akort_shim::ShimId::new();
            let sock = akort_shim::socket_path(&root, &sid).unwrap();
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            bg_tasks.push(tokio::spawn(async move {
                let Ok((_held, _)) = listener.accept().await else {
                    return;
                };
                std::future::pending::<()>().await;
            }));
        }

        let started = tokio::time::Instant::now();
        let summary = reap_orphan_shims_with(
            &root,
            &std::collections::BTreeSet::new(),
            Duration::from_millis(120),
            Duration::from_millis(500),
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "total budget bounds N wedged sockets instead of waiting N/concurrency * rpc_timeout"
        );
        assert!(summary.timed_out);

        for task in bg_tasks {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn hibernate_for_update_waits_only_on_per_session_and_skips_hosted_turns() {
        let dir = temp_state_dir("hibernate-skip-hosted");
        let install = std::env::temp_dir().join("install").join("akortd");
        let (runtime, _) = update_runtime(&dir, &install);

        runtime
            .daemon
            .host(|tx| {
                for (id, state) in [
                    ("agent-hosted", akort_proto::v1::AgentState::Running),
                    ("agent-direct", akort_proto::v1::AgentState::Running),
                ] {
                    tx.put(akort_proto::v1::Agent {
                        r#ref: Some(tx.make_ref("agents", id, 1)),
                        state: Some(state as i32),
                        ..Default::default()
                    });
                }
                Ok(())
            })
            .await
            .unwrap()
            .unwrap();

        let hosted_key = akort_daemon_kernel::session::SessionKey {
            agent_id: "agent-hosted".into(),
            harness_key: "claude".into(),
            provider_key: "anthropic".into(),
            account_key: "acct".into(),
        };
        let direct_key = akort_daemon_kernel::session::SessionKey {
            agent_id: "agent-direct".into(),
            harness_key: "claude".into(),
            provider_key: "anthropic".into(),
            account_key: "acct".into(),
        };

        let hosted_only = akort_daemon_runtime::daemon::UpdateResumeCandidates {
            per_session: Vec::new(),
            hosted: vec![hosted_key.clone()],
        };
        let started = tokio::time::Instant::now();
        runtime
            .hibernate_for_update(
                akort_proto::v1::UpdateDrainMode::WaitActiveTurns,
                &hosted_only,
                started + Duration::from_secs(10),
            )
            .await;
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "shim-hosted running turn must not block update restart"
        );

        let mixed = akort_daemon_runtime::daemon::UpdateResumeCandidates {
            per_session: vec![direct_key],
            hosted: vec![hosted_key],
        };
        let wait_started = tokio::time::Instant::now();
        runtime
            .hibernate_for_update(
                akort_proto::v1::UpdateDrainMode::WaitActiveTurns,
                &mixed,
                wait_started + Duration::from_millis(80),
            )
            .await;
        assert!(
            wait_started.elapsed() >= Duration::from_millis(70),
            "per_session running turn still waits for the drain grace"
        );

        runtime.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn operator_stop_sweep_gates_on_update_state_and_sweeps_within_budget() {
        use akort_daemon_updater::updater::activate::ActivationRuntimeHooks;
        use akort_shim::proto::{read_client_frame, write_shim_frame};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;

        let dir = temp_state_dir("op-stop-gate");
        let install = std::env::temp_dir().join("install").join("akortd");
        let (runtime, operator_shutdown) = update_runtime(&dir, &install);

        assert!(!runtime.should_sweep_shims_on_stop(None));
        operator_shutdown.store(true, Ordering::Release);
        assert!(runtime.should_sweep_shims_on_stop(None));
        assert!(!runtime.should_sweep_shims_on_stop(Some(&install)));
        runtime.close_admission().await.unwrap();
        assert!(
            !runtime.should_sweep_shims_on_stop(None),
            "pending update activation suppresses operator-stop shim sweep"
        );
        runtime.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&dir);

        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/aks-{}", &id[24..]));
        let shims_dir = root.join(akort_shim::SHIMS_DIR);
        std::fs::create_dir_all(&shims_dir).unwrap();

        let swept_count = Arc::new(AtomicUsize::new(0));
        let mut servers = Vec::new();
        for mid_eof in [false, true] {
            let sid = akort_shim::ShimId::new();
            let sock = akort_shim::socket_path(&root, &sid).unwrap();
            let listener = tokio::net::UnixListener::bind(&sock).unwrap();
            let count = swept_count.clone();
            servers.push(tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                assert_eq!(
                    read_client_frame(&mut stream).await.unwrap(),
                    Some(akort_shim::ClientFrame::AdminShutdown)
                );
                count.fetch_add(1, Ordering::SeqCst);
                if mid_eof {
                    let _ = stream.write_all(&[0x01]).await;
                } else {
                    write_shim_frame(
                        &mut stream,
                        &akort_shim::ShimFrame::Exited {
                            seq: 1,
                            exit: akort_shim::ExitStatusInfo {
                                code: Some(0),
                                signal: None,
                            },
                        },
                    )
                    .await
                    .unwrap();
                }
            }));
        }

        let stale_sock = akort_shim::socket_path(&root, &akort_shim::ShimId::new()).unwrap();
        drop(std::os::unix::net::UnixListener::bind(&stale_sock).unwrap());

        let wedged_sock = akort_shim::socket_path(&root, &akort_shim::ShimId::new()).unwrap();
        let wedged_listener = tokio::net::UnixListener::bind(&wedged_sock).unwrap();
        let wedged_task = tokio::spawn(async move {
            let Ok((_held, _)) = wedged_listener.accept().await else {
                return;
            };
            std::future::pending::<()>().await;
        });

        let started = tokio::time::Instant::now();
        let summary = sweep_shims_on_operator_stop_with(
            &root,
            Duration::from_millis(200),
            Duration::from_millis(120),
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(summary.swept, 2);
        assert_eq!(summary.unlinked_stale, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(swept_count.load(Ordering::SeqCst), 2);
        assert!(!stale_sock.exists());

        for task in servers {
            task.await.unwrap();
        }
        wedged_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_lane_mover_that_outlives_the_limit_is_gone_with_its_child() {
        use tokio::io::AsyncReadExt as _;

        struct DirGuard(PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = temp_state_dir("lane-mover-limit");
        std::fs::create_dir_all(&root).unwrap();
        let _root_guard = DirGuard(root.clone());
        let (started, late) = (root.join("started"), root.join("late"));
        // `read` is a POSIX shell builtin blocked on stdin, so there is no external descendant
        // process (`sleep`) to orphan when the shell itself is killed on task drop.
        let script = format!(
            ": >'{}'; read _ || true; : >'{}'",
            started.display(),
            late.display()
        );
        let (dropped_tx, mut dropped) = tokio::sync::oneshot::channel::<()>();
        let (pipes_tx, pipes_rx) = tokio::sync::oneshot::channel();
        let stuck = tokio::spawn(async move {
            let _held = dropped_tx;
            let mut child = tokio::process::Command::new("sh")
                .args(["-c", &script])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let stdin = child.stdin.take().expect("piped stdin");
            let stdout = child.stdout.take().expect("piped stdout");
            let _ = pipes_tx.send((stdin, stdout));
            let _ = child.wait().await;
        });
        let (_stdin, mut stdout) = tokio::time::timeout(Duration::from_secs(20), pipes_rx)
            .await
            .expect("the child spawned in time")
            .expect("child pipes channel stayed open");

        tokio::time::timeout(Duration::from_secs(20), async {
            while !started.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the child started");

        let tasks = [("stuck", stuck), ("idle", tokio::spawn(async {}))];
        join_lane_movers(tasks, Duration::from_millis(50)).await;
        assert_eq!(
            dropped.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed),
            "the task is gone before the caller may release the lock"
        );
        let mut buf = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stdout.read_to_end(&mut buf))
            .await
            .expect("stdout reached EOF once the killed child exited")
            .expect("read child stdout");
        assert!(!late.exists(), "its child must not write after that");
    }

    #[tokio::test]
    async fn a_lane_mover_that_stops_in_time_is_left_to_finish() {
        let (done_tx, mut done) = tokio::sync::oneshot::channel();
        let finishing = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = done_tx.send(());
        });
        join_lane_movers([("finishing", finishing)], Duration::from_secs(20)).await;
        assert_eq!(done.try_recv(), Ok(()));
    }
}
