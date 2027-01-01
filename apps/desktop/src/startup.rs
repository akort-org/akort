//! The steps between the command line and a usable store, run while the window already shows that it loads.

mod backend;
#[cfg(test)]
mod tests;
mod view;

use std::path::PathBuf;

use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::task::JoinSet;

pub use backend::{Backend, connect_scoped};
pub use view::StartupView;

use crate::EXIT_BACKEND;
use crate::cli;
use crate::ownership::Ownership;
use crate::presence::{self, Presence};
use crate::quit_fence::QuitFence;
use crate::supervisor::{self, DaemonArgs, Readiness, Supervisor, SystemSupervisorOps, WatchEnd};

/// What the start-up works from.
pub struct Launch {
    pub args: cli::Args,
    pub install_path: Option<PathBuf>,
    pub fence: QuitFence,
}

/// Why no session was opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// The owner quit Akort from its tray icon.
    Quit,
    Failed(String),
}

impl Stop {
    /// Reports the reason and returns the exit code it stands for.
    pub fn conclude(&self) -> u8 {
        match self {
            Self::Quit => {
                tracing::info!("the owner quit Akort while the desktop was starting");
                0
            }
            Self::Failed(message) => {
                eprintln!("backend unavailable: {message}");
                EXIT_BACKEND
            }
        }
    }
}

/// An akortd that serves, or a backend that needs none.
pub struct Daemon {
    supervisor: Option<Supervisor<SystemSupervisorOps>>,
    pub token_file: Option<PathBuf>,
}

/// What ties a window to this machine's akortd while it is open.
pub struct Attendance {
    pub watch: oneshot::Receiver<WatchEnd>,
    pub presence: Presence,
}

pub struct Ready {
    pub backend: Backend,
    pub attendance: Option<Attendance>,
}

/// Finds or starts the local akortd and names its token file.
pub async fn attach(launch: &Launch) -> Result<Daemon, Stop> {
    let args = &launch.args;
    let attended = args.attends_daemon();
    let install_path = launch.install_path.as_deref();
    let mut daemon_args = DaemonArgs::plain(&args.state_dir, args.seed_atlas);
    if attended {
        daemon_args = daemon_args.with_tray(install_path);
    }
    let mut supervisor = supervisor::supervise(
        &args.backend,
        args.token_file.as_deref(),
        install_path,
        daemon_args,
        &launch.fence,
    );
    if let Some(supervisor) = supervisor.as_mut() {
        match supervisor.ensure_ready().await.map_err(Stop::Failed)? {
            Readiness::Attached => {}
            Readiness::QuitRequested if attended => return Err(Stop::Quit),
            Readiness::QuitRequested => {
                let message = "Akort was quit from its tray icon";
                return Err(Stop::Failed(message.to_owned()));
            }
        }
    }
    let token_file =
        supervisor::resolve_token_file(&args.backend, args.token_file.as_deref(), &args.state_dir);
    Ok(Daemon {
        supervisor,
        token_file,
    })
}

/// Attaches to akortd, learns whose it is, and opens the backend with its outbox and drafts.
pub async fn prepare(launch: &Launch) -> Result<Ready, Stop> {
    let Launch { args, fence, .. } = launch;
    let rt = Handle::current();
    let attended = args.attends_daemon();
    let Daemon {
        supervisor,
        token_file,
    } = attach(launch).await?;
    let presence = attended
        .then(|| presence::start(&rt, args.backend.clone(), token_file.clone(), fence.clone()));
    if let Some(presence) = presence.as_ref() {
        match presence.settled(fence).await {
            Ok(Readiness::Attached) => {}
            Ok(Readiness::QuitRequested) => return Err(Stop::Quit),
            Err(message) => {
                tracing::error!(code = "akortd_lost_before_supervision", %message);
                return Err(Stop::Failed(message));
            }
        }
    }
    let ours = fence.owner().get() == Ownership::Ours;
    if attended && !ours {
        tracing::info!("no bridge.token for an akortd that is not known to be ours");
    }
    let opened = match backend::build_device_storage(&args.backend, &args.state_dir) {
        Ok(storage) => backend::open_backend(args, token_file, storage, attended && ours).await,
        Err(message) => Err(message),
    };
    let backend = match opened {
        Ok(backend) => backend,
        Err(_) if attended && fence.quit_requested() => return Err(Stop::Quit),
        Err(message) => return Err(Stop::Failed(message)),
    };
    // Headless captures stay deterministic: no background supervision.
    let attendance = supervisor.zip(presence).map(|(mut supervisor, presence)| {
        let (mut tx, watch) = oneshot::channel();
        rt.spawn(async move {
            // Without a window nobody is left to keep akortd alive for.
            let end = tokio::select! {
                end = supervisor.watch() => end,
                () = tx.closed() => return,
            };
            let _ = tx.send(end);
        });
        Attendance { watch, presence }
    });
    Ok(Ready {
        backend,
        attendance,
    })
}

/// Runs a start-up on `rt`; dropping the returned future aborts it.
pub async fn run<T: Send + 'static>(
    rt: Handle,
    start: impl Future<Output = Result<T, Stop>> + Send + 'static,
) -> Result<T, Stop> {
    let mut task = JoinSet::new();
    task.spawn_on(start, &rt);
    let ended = task.join_next().await.and_then(Result::ok);
    ended.unwrap_or_else(|| Err(Stop::Failed("the start-up ended unexpectedly".to_owned())))
}
