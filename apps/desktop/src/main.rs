//! `akort-desktop`: parses flags, builds one backend and store, then opens the GPUI main window (and optionally captures it).

mod capture;
mod cli;
mod t3_history;

use std::cell::Cell;
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use akort_client::{AkortStore, BackendMode, DeviceScope, v1};
use akort_gpui::session::{DesktopSession, bootstrap_store};
use akort_gpui::{AkortAssets, RootView, theme};
use gpui::{
    App, AppContext as _, Bounds, TaskExt as _, TitlebarOptions, WindowBounds, WindowOptions,
    point, px, size,
};

const EXIT_USAGE: u8 = 2;
const EXIT_BACKEND: u8 = 3;
const EXIT_FONTS: u8 = 4;
const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
const DEFAULT_OWNER_PRINCIPAL: &str = "owner";
const DEFAULT_DEVICE_ID: &str = "desktop-local";

fn main() -> ExitCode {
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
    let backend = match rt.block_on(open_backend(
        args.backend.clone(),
        args.token_file.clone(),
        args.dev,
    )) {
        Ok(backend) => backend,
        Err(message) => {
            eprintln!("backend unavailable: {message}");
            return ExitCode::from(EXIT_BACKEND);
        }
    };
    run_app(args, rt, backend)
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
            BackendMode::GrpcTls { authority, .. } => format!("gRPC TLS · {authority}"),
            BackendMode::Coord { tunnel_url, .. } => format!("Coord · {tunnel_url}"),
        };
    }
    match mode {
        BackendMode::Shadow | BackendMode::Unix { .. } => "Local".to_owned(),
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

/// Connects the chosen backend and bootstraps the store; an unreachable endpoint never falls back to Shadow.
async fn open_backend(
    mode: BackendMode,
    token_file: Option<PathBuf>,
    dev: bool,
) -> Result<Backend, String> {
    let label = backend_label(&mode, dev);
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
    let environment_id = serving_environment_id(&response)
        .ok_or_else(|| "daemon reported no serving environment".to_owned())?;
    let scope = DeviceScope {
        environment_id,
        principal_id: DEFAULT_OWNER_PRINCIPAL.to_owned(),
        device_id: DEFAULT_DEVICE_ID.to_owned(),
    };
    let store = AkortStore::new(connected.client.clone(), scope);
    let mission_id = tokio::time::timeout(CONNECT_DEADLINE, bootstrap_store(&store))
        .await
        .map_err(|_| "timed out loading the initial snapshot".to_owned())?
        .map_err(|e| e.to_string())?;
    Ok(Backend {
        store,
        shadow: connected.shadow,
        label,
        mission_id,
    })
}

/// The daemon stamps its own environment on every list cursor; peer rows are only consulted when that stamp is absent.
fn serving_environment_id(response: &v1::ListEnvironmentsResponse) -> Option<String> {
    if let Some(at) = response.at.as_ref() {
        return Some(at.environment_id.clone()).filter(|id| !id.is_empty());
    }
    response
        .rows
        .iter()
        .find(|e| e.stale_since.is_none() && e.active_roots > 0)
        .or_else(|| response.rows.iter().find(|e| e.stale_since.is_none()))
        .and_then(|e| e.r#ref.as_ref())
        .map(|r| r.id.clone())
}

fn run_app(args: cli::Args, rt: Arc<tokio::runtime::Runtime>, backend: Backend) -> ExitCode {
    let exit = Rc::new(Cell::new(0u8));
    let app_exit = exit.clone();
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
            let view = args.view.clone();
            let initial_history_thread = args.t3_thread.clone();
            let history = args.t3_history.clone().map(|path| {
                Arc::new(t3_history::T3History::new(path))
                    as Arc<dyn akort_gpui::local_history::HistorySource>
            });
            let session = cx.new(|cx| {
                let mut session =
                    DesktopSession::new(rt, store, shadow, label, mission_id, dev_mode, cx);
                if let Some(view) = view.as_deref() {
                    session
                        .apply_initial_view(view)
                        .expect("CLI validated the view stem");
                }
                session
            });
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
                cx.new(|cx| {
                    RootView::new_with_history(session, history, initial_history_thread, window, cx)
                })
            });
            match args.screenshot.clone() {
                Some(path) => capture::capture_after_open(task, path, app_exit.clone(), cx),
                None => task.detach_and_log_err(cx),
            }
            cx.activate(true);
        });
    ExitCode::from(exit.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_row(id: &str, active_roots: u64) -> v1::Environment {
        v1::Environment {
            r#ref: Some(v1::Ref {
                id: id.to_owned(),
                ..Default::default()
            }),
            active_roots,
            ..Default::default()
        }
    }

    #[test]
    fn serving_host_comes_from_the_cursor_not_a_local_peer_row() {
        let response = v1::ListEnvironmentsResponse {
            rows: vec![env_row("env-local", 3), env_row("env-custom-host", 0)],
            page: None,
            at: Some(v1::Cursor {
                environment_id: "env-custom-host".to_owned(),
                ..Default::default()
            }),
        };
        assert_eq!(
            serving_environment_id(&response).as_deref(),
            Some("env-custom-host")
        );
    }

    #[test]
    fn empty_cursor_stamp_is_not_a_serving_host() {
        let response = v1::ListEnvironmentsResponse {
            rows: vec![env_row("env-local", 3)],
            page: None,
            at: Some(v1::Cursor::default()),
        };
        assert_eq!(serving_environment_id(&response), None);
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

    #[test]
    fn rows_are_consulted_only_without_a_cursor() {
        let response = v1::ListEnvironmentsResponse {
            rows: vec![env_row("env-idle", 0), env_row("env-busy", 2)],
            page: None,
            at: None,
        };
        assert_eq!(
            serving_environment_id(&response).as_deref(),
            Some("env-busy")
        );
    }
}
