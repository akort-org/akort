#![forbid(unsafe_code)]
//! `akort-desktop`: parses flags, opens the GPUI main window, starts or attaches to the local `akortd` behind it,
//! then shows one backend and store in it (and optionally captures it).

mod background_pref;
mod capture;
mod cli;
mod fsutil;
mod json;
mod local_trust_pref;
mod ownership;
mod presence;
mod quit_fence;
mod startup;
mod storage;
mod supervisor;
#[cfg(test)]
mod test_support;
mod theme_pref;
mod workflow_stages_pref;

use std::cell::Cell;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::SystemTime;

use akort_client::AkortStore;
use akort_gpui::session::{DesktopSession, ManagementView, OnboardingStep, PanelTab};
use akort_gpui::{AkortAssets, RootView, theme};
use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowHandle,
    WindowOptions, point, px, size,
};
use tokio::runtime::Runtime;

use crate::background_pref::BackgroundPref;
use crate::local_trust_pref::LocalTrustPref;
use crate::quit_fence::QuitFence;
use crate::startup::{Attendance, Backend, Launch, Ready, StartupView, Stop};
use crate::supervisor::WatchEnd;
use crate::workflow_stages_pref::WorkflowStagesPref;

const EXIT_USAGE: u8 = 2;
const EXIT_BACKEND: u8 = 3;
const EXIT_FONTS: u8 = 4;

fn main() -> ExitCode {
    // First, so a tray Quit during startup counts as after it.
    let started = SystemTime::now();
    // Captured early: an update of the whole bundle can replace the binary while this window runs.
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
    let fence = QuitFence::new(&args.state_dir, &args.backend, started);
    if args.attends_daemon() && fence.quit_requested() {
        return ExitCode::from(Stop::Quit.conclude());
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
    let launch = Launch {
        args,
        install_path,
        fence,
    };
    if let cli::Action::MintBridgeToken(opts) = &launch.args.action {
        return run_mint_bridge_token(&rt, &launch, opts);
    }
    run_app(launch, rt.clone())
}

fn run_mint_bridge_token(
    rt: &Runtime,
    launch: &Launch,
    opts: &cli::MintBridgeTokenOptions,
) -> ExitCode {
    let result = rt.block_on(async {
        let daemon = startup::attach(launch).await?;
        let mode = &launch.args.backend;
        let (connected, scope) = startup::connect_scoped(mode.clone(), daemon.token_file)
            .await
            .map_err(Stop::Failed)?;
        let store = AkortStore::new(connected.client, scope);
        supervisor::mint_bridge_token(
            &store,
            cli::is_local_ipc(mode),
            &opts.profile_id,
            opts.ttl_secs,
            opts.output.as_deref(),
        )
        .await
        .map_err(Stop::Failed)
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
        Err(stop) => ExitCode::from(stop.conclude()),
    }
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

fn window_options(args: &cli::Args, cx: &App) -> WindowOptions {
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
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Akort".into()),
            ..Default::default()
        }),
        app_id: Some("akort".to_owned()),
        window_min_size: Some(size(px(320.0), px(320.0))),
        ..Default::default()
    }
}

/// Opens the window with its loading view, then starts up behind it and swaps the main view in.
fn run_app(launch: Launch, rt: Arc<Runtime>) -> ExitCode {
    let exit = Rc::new(Cell::new(0u8));
    let app_exit = exit.clone();
    let has_session = Rc::new(Cell::new(false));
    let launch = Arc::new(launch);
    gpui_platform::application()
        .with_assets(AkortAssets)
        .run(move |cx: &mut App| {
            keep_startup_exit_code(app_exit.clone(), has_session.clone(), cx);
            if let Err(error) = theme::load_bundled_fonts(cx) {
                eprintln!("cannot load bundled fonts: {error:#}");
                app_exit.set(EXIT_FONTS);
                cx.quit();
                return;
            }
            akort_gpui::views::shortcuts::register_keybindings(cx);
            let args = &launch.args;
            // Screenshots stay on the reference theme regardless of the saved preference.
            if args.screenshot.is_none() {
                theme::set_active(theme_pref::load(&args.state_dir));
            } else {
                cx.set_reduce_motion(true);
            }
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let has_reader = args.screenshot.is_none();
            let options = window_options(args, cx);
            let started = launch.clone();
            let startup = startup::run(rt.handle().clone(), async move {
                startup::prepare(&started).await
            });
            let (view_exit, capture_exit) = (app_exit.clone(), app_exit.clone());
            let open = move |window, ready, cx: &mut App| {
                has_session.set(true);
                match open_session(window, ready, rt, &launch.args, cx) {
                    Ok(root) => {
                        if let Some(path) = launch.args.screenshot.clone() {
                            capture::capture_after_start(root, path, capture_exit, cx);
                        }
                    }
                    Err(error) => {
                        tracing::error!(code = "desktop_session_not_shown", %error);
                        cx.quit();
                    }
                }
            };
            let opening = cx.open_window(options, move |window, cx| {
                cx.new(|cx| StartupView::new(startup, open, has_reader, view_exit, window, cx))
            });
            cx.spawn(async move |cx| {
                if let Err(error) = opening.await {
                    eprintln!("the window failed to open: {error:#}");
                    app_exit.set(capture::EXIT_NO_FRAME);
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            cx.activate(true);
        });
    ExitCode::from(exit.get())
}

/// macOS `terminate:` never returns from `run()`; later than a session, leaving here would lose its last drafts.
fn keep_startup_exit_code(exit: Rc<Cell<u8>>, has_session: Rc<Cell<bool>>, cx: &App) {
    if cfg!(target_os = "macos") {
        cx.on_app_quit(move |_| {
            if !has_session.get() && exit.get() != 0 {
                std::process::exit(exit.get().into());
            }
            std::future::ready(())
        })
        .detach();
    }
}

/// Builds the session, swaps the main view into `window` and ties both to the preferences and akortd.
fn open_session(
    window: AnyWindowHandle,
    ready: Ready,
    rt: Arc<Runtime>,
    args: &cli::Args,
    cx: &mut App,
) -> gpui::Result<WindowHandle<RootView>> {
    let Ready {
        backend,
        attendance,
    } = ready;
    let Backend {
        store,
        shadow,
        label,
        mission_id,
    } = backend;
    let state_dir = args.state_dir.clone();
    let session = cx.new(|cx| {
        let mut session = DesktopSession::new(rt, store, shadow, label, mission_id, args.dev, cx);
        apply_startup_mode(&mut session, args.mode);
        if let Some(view) = args.view.as_deref() {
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
    window.update(cx, |_, window, cx| {
        window.replace_root(cx, |window, cx| RootView::new(session.clone(), window, cx));
    })?;
    if let Some(Attendance { watch, presence }) = attendance {
        let background = BackgroundPref::follow(&session, state_dir.clone(), cx);
        let local_trust = cfg!(target_os = "macos")
            .then(|| LocalTrustPref::follow(&session, state_dir.clone(), cx));
        window.update(cx, |_, window, cx| {
            background.reread_on_activation(&session, window, cx);
            if let Some(local_trust) = local_trust {
                local_trust.reread_on_activation(&session, window, cx);
            }
        })?;
        session.update(cx, |session, cx| {
            session.set_app_version(env!("CARGO_PKG_VERSION"), cx);
        });
        presence::follow(presence, session.clone(), cx);
        end_with_watch(watch, cx);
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
    Ok(WindowHandle::new(window.window_id()))
}

/// Quits from inside GPUI when the watch ends: macOS `terminate:` never returns from `run()`.
fn end_with_watch(watch: tokio::sync::oneshot::Receiver<WatchEnd>, cx: &mut App) {
    cx.spawn(async move |cx| match watch.await {
        Ok(WatchEnd::QuitRequested) => {
            tracing::info!("the owner quit Akort; closing the desktop");
            cx.update(|cx| cx.quit());
        }
        Err(_) => {
            tracing::error!(
                code = "akortd_watch_ended",
                "akortd is no longer supervised"
            );
        }
    })
    .detach();
}
