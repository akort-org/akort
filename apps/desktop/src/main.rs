#![forbid(unsafe_code)]
//! `akort-desktop`: parses flags, starts or attaches to the local `akortd`, builds one backend and store, then
//! opens the GPUI main window (and optionally captures it).

mod background_pref;
mod capture;
mod cli;
mod handoff;
mod local_trust_pref;
mod ownership;
mod presence;
mod quit_fence;
mod storage;
mod supervisor;
mod theme_pref;
mod workflow_stages_pref;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use akort_client::{
    AkortStore, BackendMode, ClientError, ConnectedClient, DeviceScope, DeviceStorage,
    MemoryDeviceStorage, v1,
};
use akort_gpui::session::{
    DesktopSession, ManagementView, OnboardingStep, PanelTab, bootstrap_store,
};
use akort_gpui::{AkortAssets, RootView, theme};
use gpui::{
    App, AppContext as _, Bounds, TaskExt as _, TitlebarOptions, WindowBounds, WindowOptions,
    point, px, size,
};

use crate::background_pref::BackgroundPref;
use crate::local_trust_pref::LocalTrustPref;
use crate::ownership::Ownership;
use crate::presence::Presence;
use crate::quit_fence::QuitFence;
use crate::storage::FileDeviceStorage;
use crate::supervisor::{
    DEFAULT_DEVICE_ID, DEFAULT_OWNER_PRINCIPAL, DaemonArgs, Readiness, WatchEnd,
};
use crate::workflow_stages_pref::WorkflowStagesPref;

const EXIT_USAGE: u8 = 2;
const EXIT_BACKEND: u8 = 3;
const EXIT_FONTS: u8 = 4;
const CONNECT_DEADLINE: Duration = Duration::from_secs(15);

fn main() -> ExitCode {
    // First, so a tray Quit during startup counts as after it.
    let started = SystemTime::now();
    // Captured before any swap: Linux reports a replaced `/proc/self/exe` as "<path> (deleted)".
    let install_path = std::env::current_exe().ok();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let args = match cli::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}\n{}", cli::USAGE);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    if args.action == cli::Action::Help {
        println!("{}", cli::USAGE);
        return ExitCode::SUCCESS;
    }
    let fence = QuitFence::new(
        &args.state_dir,
        &args.backend,
        started,
        args.original_start_ms,
    );
    let attended = args.attends_daemon();
    if attended && fence.quit_requested() {
        return quit_during_startup();
    }
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => Arc::new(rt),
        Err(error) => {
            eprintln!("cannot start the async runtime: {error}");
            return ExitCode::from(EXIT_BACKEND);
        }
    };
    if let Some(path) = install_path.as_deref() {
        handoff::swap::cleanup_stale_old_binaries(path);
    }
    let mut daemon_args = DaemonArgs::plain(&args.state_dir, args.seed_atlas);
    if attended {
        daemon_args = daemon_args.with_tray(install_path.as_deref());
    }
    let mut supervisor = supervisor::supervise(
        &args.backend,
        args.token_file.as_deref(),
        install_path.as_deref(),
        daemon_args,
        &fence,
    );
    if let Some(supervisor) = supervisor.as_mut() {
        match rt.block_on(supervisor.ensure_ready()) {
            Ok(Readiness::Attached) => {}
            Ok(Readiness::QuitRequested) if attended => return quit_during_startup(),
            Ok(Readiness::QuitRequested) => {
                eprintln!("backend unavailable: Akort was quit from its tray icon");
                return ExitCode::from(EXIT_BACKEND);
            }
            Err(message) => {
                eprintln!("backend unavailable: {message}");
                return ExitCode::from(EXIT_BACKEND);
            }
        }
    }
    let token_file =
        supervisor::resolve_token_file(&args.backend, args.token_file.as_deref(), &args.state_dir);
    if let cli::Action::MintBridgeToken(opts) = &args.action {
        return run_mint_bridge_token(&rt, &args.backend, token_file, opts);
    }
    let presence = attended
        .then(|| presence::start(&rt, args.backend.clone(), token_file.clone(), fence.clone()));
    if let Some(presence) = presence.as_ref() {
        match rt.block_on(presence.settled(&fence)) {
            Ok(Readiness::Attached) => {}
            Ok(Readiness::QuitRequested) => return quit_during_startup(),
            Err(message) => {
                tracing::error!(code = "akortd_lost_before_supervision", %message);
                eprintln!("backend unavailable: {message}");
                return ExitCode::from(EXIT_BACKEND);
            }
        }
    }
    let ours = fence.owner().get() == Ownership::Ours;
    if attended && !ours {
        tracing::info!("no bridge.token for an akortd that is not known to be ours");
    }
    let backend = match rt.block_on(open_backend(
        args.backend.clone(),
        token_file,
        &args.state_dir,
        args.dev,
        attended && ours,
    )) {
        Ok(backend) => backend,
        Err(_) if attended && fence.quit_requested() => return quit_during_startup(),
        Err(message) => {
            eprintln!("backend unavailable: {message}");
            return ExitCode::from(EXIT_BACKEND);
        }
    };
    // Headless captures stay deterministic: no background supervision or self-update.
    let attendance = supervisor.zip(presence).map(|(mut supervisor, presence)| {
        let (tx, watch) = tokio::sync::oneshot::channel();
        let state_dir = args.state_dir.clone();
        rt.spawn(async move {
            let end = supervisor.watch(state_dir, install_path).await;
            let _ = tx.send(end);
        });
        Attendance {
            watch,
            presence,
            fence,
        }
    });
    run_app(args, rt, backend, attendance)
}

fn quit_during_startup() -> ExitCode {
    tracing::info!("the owner quit Akort while the desktop was starting");
    ExitCode::SUCCESS
}

/// What ties a window to this machine's akortd while it is open.
struct Attendance {
    watch: tokio::sync::oneshot::Receiver<WatchEnd>,
    presence: Presence,
    fence: QuitFence,
}

fn run_mint_bridge_token(
    rt: &tokio::runtime::Runtime,
    mode: &BackendMode,
    token_file: Option<PathBuf>,
    opts: &cli::MintBridgeTokenOptions,
) -> ExitCode {
    let result = rt.block_on(async {
        let (connected, scope) = connect_scoped(mode.clone(), token_file).await?;
        let store = AkortStore::new(connected.client, scope);
        supervisor::mint_bridge_token(
            &store,
            cli::is_local_ipc(mode),
            &opts.profile_id,
            opts.ttl_secs,
            opts.output.as_deref(),
        )
        .await
    });
    match result {
        Ok(minted) => {
            println!("token_id={}", minted.token_id);
            println!("token_path={}", minted.token_path.display());
            if let Some(expires) = minted.expires_at_secs {
                println!("expires_at_unix={expires}");
            }
            ExitCode::SUCCESS
        }
        Err(message) => {
            eprintln!("backend unavailable: {message}");
            ExitCode::from(EXIT_BACKEND)
        }
    }
}

struct Backend {
    store: AkortStore,
    shadow: Option<akort_client::ShadowControls>,
    label: String,
    mission_id: String,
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
fn build_device_storage(
    mode: &BackendMode,
    state_dir: &Path,
) -> Result<Arc<dyn DeviceStorage>, String> {
    if matches!(mode, BackendMode::Shadow) {
        return Ok(Arc::new(MemoryDeviceStorage::new()));
    }
    let storage = FileDeviceStorage::in_state_dir(state_dir)?;
    Ok(Arc::new(storage))
}

async fn connect_scoped(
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

/// Connects the chosen backend, wires durable device storage, restores persisted outbox intents, and bootstraps `bridge.token`.
async fn open_backend(
    mode: BackendMode,
    token_file: Option<PathBuf>,
    state_dir: &Path,
    dev: bool,
    may_mint_bridge_token: bool,
) -> Result<Backend, String> {
    let label = backend_label(&mode, dev);
    let storage = build_device_storage(&mode, state_dir)?;
    let (connected, scope) = connect_scoped(mode.clone(), token_file).await?;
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
            supervisor::bootstrap_bridge_token_if_missing(&mode, state_dir, &store).await
    {
        tracing::warn!(%error, "could not bootstrap browser bridge.token");
    }
    Ok(Backend {
        store,
        shadow: connected.shadow,
        label,
        mission_id,
    })
}

fn apply_startup_mode(session: &mut DesktopSession, mode: cli::UiMode) {
    session.sidebar_collapsed = false;
    session.tree_outline_mode = false;
    session.active_tab = PanelTab::Tree;
    session.active_management = match mode {
        cli::UiMode::Guided
            if session.active_mission_id.is_empty()
                && session.store.setup_skipped() != Some(true) =>
        {
            Some(ManagementView::Onboarding(OnboardingStep::Connect))
        }
        cli::UiMode::Guided | cli::UiMode::Dense => None,
    };
}

fn run_app(
    args: cli::Args,
    rt: Arc<tokio::runtime::Runtime>,
    backend: Backend,
    attendance: Option<Attendance>,
) -> ExitCode {
    let exit = Rc::new(Cell::new(0u8));
    let app_exit = exit.clone();
    let state_dir = args.state_dir.clone();
    gpui_platform::application()
        .with_assets(AkortAssets)
        .run(move |cx: &mut App| {
            if let Err(error) = theme::load_bundled_fonts(cx) {
                eprintln!("cannot load bundled fonts: {error:#}");
                app_exit.set(EXIT_FONTS);
                cx.quit();
                return;
            }
            akort_gpui::views::shortcuts::register_keybindings(cx);
            // Screenshots stay on the reference theme regardless of the saved preference.
            if args.screenshot.is_none() {
                theme::set_active(theme_pref::load(&state_dir));
            }
            if args.screenshot.is_some() {
                cx.set_reduce_motion(true);
            }
            let Backend {
                store,
                shadow,
                label,
                mission_id,
            } = backend;
            let dev_mode = args.dev;
            let ui_mode = args.mode;
            let view = args.view.clone();
            let session = cx.new(|cx| {
                let mut session =
                    DesktopSession::new(rt, store, shadow, label, mission_id, dev_mode, cx);
                apply_startup_mode(&mut session, ui_mode);
                if let Some(view) = view.as_deref() {
                    session
                        .apply_initial_view(view)
                        .expect("CLI validated the view stem");
                }
                session
            });
            let mut stages_pref = args
                .screenshot
                .is_none()
                .then(|| WorkflowStagesPref::restore(&session, state_dir.clone(), cx));
            let (mut background, mut local_trust) = (None, None);
            if let Some(attendance) = attendance {
                background = Some(BackgroundPref::follow(&session, state_dir.clone(), cx));
                if cfg!(target_os = "macos") {
                    local_trust = Some(LocalTrustPref::follow(&session, state_dir.clone(), cx));
                }
                session.update(cx, |session, cx| {
                    session.set_app_version(env!("CARGO_PKG_VERSION"), cx);
                });
                presence::follow(attendance.presence, session.clone(), cx);
                end_with_watch(attendance.watch, attendance.fence, cx);
            }
            let mut saved_theme = theme::active();
            cx.observe(&session, move |session, cx| {
                if let Some(pref) = &mut stages_pref {
                    pref.save_change(session.read(cx));
                }
                let current = theme::active();
                if current != saved_theme {
                    saved_theme = current;
                    if let Err(error) = theme_pref::save(&state_dir, current) {
                        eprintln!("cannot save theme preference: {error}");
                    }
                }
            })
            .detach();
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let (w, h) = args.size;
            let window_size = size(px(w as f32), px(h as f32));
            let bounds = if args.screenshot.is_some() {
                Bounds::new(
                    point(px(-capture::X11_CREATE_X_SHIFT), px(0.0)),
                    window_size,
                )
            } else {
                Bounds::centered(None, window_size, cx)
            };
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Akort".into()),
                    ..Default::default()
                }),
                app_id: Some("akort".to_owned()),
                window_min_size: Some(size(px(320.0), px(320.0))),
                ..Default::default()
            };
            let task = cx.open_window(options, move |window, cx| {
                if let Some(background) = background {
                    background.reread_on_activation(&session, window, cx);
                }
                if let Some(local_trust) = local_trust {
                    local_trust.reread_on_activation(&session, window, cx);
                }
                cx.new(|cx| RootView::new(session, window, cx))
            });
            match args.screenshot.clone() {
                Some(path) => capture::capture_after_open(task, path, app_exit.clone(), cx),
                None => task.detach_and_log_err(cx),
            }
            cx.activate(true);
        });
    ExitCode::from(exit.get())
}

/// Starts a swapped binary unless the owner quit, then quits from inside GPUI: macOS `terminate:` never returns from `run()`.
fn end_with_watch(watch: tokio::sync::oneshot::Receiver<WatchEnd>, fence: QuitFence, cx: &mut App) {
    cx.spawn(async move |cx| {
        let install_path = match watch.await {
            Ok(WatchEnd::Swapped(install_path)) if !fence.quit_requested() => install_path,
            Ok(WatchEnd::Swapped(_) | WatchEnd::QuitRequested) => {
                tracing::info!("the owner quit Akort; closing the desktop");
                cx.update(|cx| cx.quit());
                return;
            }
            Err(_) => {
                tracing::error!(
                    code = "akortd_watch_ended",
                    "akortd is no longer supervised"
                );
                return;
            }
        };
        match handoff::relaunch_desktop(&install_path, fence.started_ms()) {
            Ok(()) => cx.update(|cx| cx.quit()),
            Err(error) => eprintln!(
                "updated {} but could not relaunch it: {error}",
                install_path.display()
            ),
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use akort_client::{LocalBatch, PendingIntent};

    use super::*;
    use crate::handoff::tests::TempDir;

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
            !dir.path().join(storage::DEVICE_STORAGE_FILE).exists(),
            "Shadow storage must remain isolated in memory"
        );

        let local_mode = BackendMode::local_ipc(dir.path()).unwrap();
        let real_storage = build_device_storage(&local_mode, dir.path()).unwrap();
        rt.block_on(real_storage.commit(batch)).unwrap();
        assert!(
            dir.path().join(storage::DEVICE_STORAGE_FILE).is_file(),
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
