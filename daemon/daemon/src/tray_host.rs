//! The daemon's side of the tray icon: what it shows, and what a click on it does.

mod children;
mod launch;
#[cfg(test)]
mod tests;

use std::convert::Infallible;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use akort_daemon_runtime::desktop::DesktopHub;
use akort_proto::desktop_state::{QUIT_FILE, read_keep_running};
use akort_proto::v1::DesktopTrayState;
use akort_tray::{TrayActions, TrayCommand, TrayPort, TrayState, TrayView};
use tokio::sync::{mpsc, watch};

use self::children::Children;
pub use self::children::HANDOVER_ENV;
use self::launch::{LaunchError, Launched};
use crate::ipc::write_private_file;

const RUNNING: &str = "Akort · Running";
const UPDATING: &str = "Akort · Updating…";
const STOPPING: &str = "Akort · Stopping…";
const DESKTOP_NOT_FOUND: &str = "Akort · Cannot find akort-desktop";
const DESKTOP_NOT_STARTED: &str = "Akort · Cannot start akort-desktop";

/// What `--tray` and the flags that need it ask for.
#[derive(Debug, Clone)]
pub struct TrayOptions {
    pub state_dir: PathBuf,
    /// akortd's path as read at startup; a desktop beside it is the second choice.
    pub install_path: PathBuf,
    pub desktop_bin: Option<PathBuf>,
    /// A desktop started this akortd, so it may end with the last window.
    pub managed: bool,
}

struct Shared {
    options: TrayOptions,
    view: watch::Sender<TrayView>,
    state: watch::Receiver<TrayState>,
    /// Set once by "Quit Akort", after the marker is on disk and the desktops were told.
    quit: watch::Sender<bool>,
    /// Set when akortd is ready.
    hub: OnceLock<Arc<DesktopHub>>,
}

impl Shared {
    fn show(&self, status: &str) {
        self.view.send_if_modified(|view| {
            let changed = view.actions == TrayActions::All && view.status != status;
            if changed {
                view.status = status.to_owned();
            }
            changed
        });
    }

    /// Changes the view only when it now allows one of `from`: nothing leads back from an operator's stop.
    fn change(&self, from: &[TrayActions], actions: TrayActions, status: &str) {
        self.view.send_if_modified(|view| {
            let changes = from.contains(&view.actions);
            if changes {
                view.actions = actions;
                view.status = status.to_owned();
            }
            changes
        });
    }

    fn stopping(&self) {
        let from = [TrayActions::All, TrayActions::QuitOnly];
        self.change(&from, TrayActions::None, STOPPING);
    }

    fn report_state(&self) {
        let Some(hub) = self.hub.get() else {
            return;
        };
        let state = *self.state.borrow();
        hub.set_tray(match state {
            TrayState::Hidden => DesktopTrayState::Off,
            TrayState::Visible => DesktopTrayState::Visible,
            TrayState::Unavailable => DesktopTrayState::Unavailable,
        });
    }

    /// Marker first: a desktop that sees its stream end must already find it.
    fn quit(&self) {
        if *self.quit.borrow() {
            return;
        }
        tracing::info!("quit requested from the tray icon");
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_millis());
        let written = write_private_file(
            &self.options.state_dir,
            QUIT_FILE,
            now.to_string().as_bytes(),
        );
        if let Err(error) = written {
            tracing::error!(
                code = "quit_marker_failed",
                %error,
                "a desktop that misses the Quit may start akortd again"
            );
        }
        self.stopping();
        if let Some(hub) = self.hub.get() {
            hub.quit();
        }
        self.quit.send_replace(true);
    }
}

/// Why akortd stops, other than a signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    TrayQuit,
    /// The last window is closed and akortd is not to outlive it.
    Abandoned,
}

/// How the running daemon reaches the icon.
#[derive(Clone)]
pub struct TrayHandle(Arc<Shared>);

impl TrayHandle {
    /// akortd serves from now on: shows the icon, and a Quit that came during startup takes effect.
    pub fn ready(&self, hub: &Arc<DesktopHub>) {
        let shared = &self.0;
        if shared.hub.set(Arc::clone(hub)).is_err() {
            tracing::error!(code = "tray_ready_twice", "the tray icon is already set up");
            return;
        }
        if shared.options.managed {
            hub.set_managed();
        }
        shared.report_state();
        if *shared.quit.borrow() {
            hub.quit();
            return;
        }
        shared.show(RUNNING);
        shared.view.send_modify(|view| view.visible = true);
    }

    /// An operator's stop: nothing is left to click.
    pub fn stopping(&self) {
        self.0.stopping();
    }

    /// akortd is about to restart: "Quit Akort" still works and prevents that.
    pub fn updating(&self) {
        self.0
            .change(&[TrayActions::All], TrayActions::QuitOnly, UPDATING);
    }

    /// The update was called off before akortd stopped serving.
    pub fn serving_again(&self) {
        self.0
            .change(&[TrayActions::QuitOnly], TrayActions::All, RUNNING);
    }

    /// Resolves when the icon or the last closed window ends akortd; call it after `ready`.
    pub async fn stop_cause(&self) -> StopCause {
        let shared = &self.0;
        let mut quit = shared.quit.subscribe();
        let abandoned = async {
            match shared.hub.get() {
                Some(hub) => {
                    hub.abandoned(|| keep_running(&shared.options.state_dir))
                        .await
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = quit.wait_for(|quit| *quit) => StopCause::TrayQuit,
            () = abandoned => StopCause::Abandoned,
        }
    }
}

fn keep_running(state_dir: &Path) -> bool {
    let (keep, problem) = read_keep_running(state_dir);
    if let Some(problem) = problem {
        tracing::warn!(code = "background_preference_unusable", %problem, keep, "using the default");
    }
    keep
}

/// Receives the clicks for as long as the process lives, also while no daemon runs any more.
pub struct TrayHost {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedReceiver<TrayCommand>,
    launched: Option<Launched>,
    children: Children,
}

impl TrayHost {
    pub fn new(options: TrayOptions) -> (TrayPort, Self) {
        let (view, view_rx) = watch::channel(TrayView::default());
        let (commands_tx, commands) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(TrayState::Hidden);
        let port = TrayPort {
            view: view_rx,
            commands: commands_tx,
            state: state_tx,
        };
        let shared = Arc::new(Shared {
            options,
            view,
            state,
            quit: watch::channel(false).0,
            hub: OnceLock::new(),
        });
        let host = Self {
            shared,
            commands,
            launched: None,
            children: Children::default(),
        };
        (port, host)
    }

    /// Takes over the desktops of the akortd that re-executed into this one, from its [`HANDOVER_ENV`]. Call it before this process starts any child.
    #[cfg(unix)]
    pub fn adopt_desktops(&self, handed: &std::ffi::OsStr) {
        self.children.adopt(handed);
    }

    /// The [`HANDOVER_ENV`] for a successor by re-exec.
    pub fn desktops_to_hand_over(&self) -> Option<OsString> {
        self.children.handover()
    }

    pub fn handle(&self) -> TrayHandle {
        TrayHandle(Arc::clone(&self.shared))
    }

    /// Runs `daemon` and serves the icon meanwhile; clicks not yet handled stay queued.
    pub async fn drive<T>(&mut self, daemon: impl Future<Output = T>) -> T {
        tokio::select! {
            outcome = daemon => outcome,
            never = self.serve() => match never {},
        }
    }

    async fn serve(&mut self) -> Infallible {
        let mut state = self.shared.state.clone();
        loop {
            tokio::select! {
                Some(command) = self.commands.recv() => self.handle_command(command),
                Ok(()) = state.changed() => self.shared.report_state(),
                else => std::future::pending().await,
            }
        }
    }

    fn handle_command(&mut self, command: TrayCommand) {
        match command {
            TrayCommand::Open { activation_token } => self.open(activation_token),
            TrayCommand::Quit => self.shared.quit(),
        }
    }

    fn open(&mut self, activation_token: Option<String>) {
        if !self.shared.view.borrow().actions.open() {
            tracing::info!("akortd is stopping or restarting; not opening the desktop");
            return;
        }
        let Some(hub) = self.shared.hub.get() else {
            tracing::info!("akortd is not ready; not opening the desktop");
            return;
        };
        let attachments = hub.attachments();
        if hub.raise() {
            tracing::info!("asked the open desktop to come forward");
            self.shared.show(RUNNING);
            return;
        }
        if let Some(launched) = self
            .launched
            .as_ref()
            .filter(|last| last.starting(attachments))
        {
            tracing::info!(pid = launched.pid(), "the desktop is still starting");
            return;
        }
        let options = &self.shared.options;
        let launched = launch::launch(
            options.desktop_bin.as_deref(),
            &options.install_path,
            &options.state_dir,
            activation_token,
            attachments,
            &self.children,
        );
        let status = match &launched {
            Ok(_) => RUNNING,
            Err(LaunchError::NotFound) => DESKTOP_NOT_FOUND,
            Err(LaunchError::NotStarted) => DESKTOP_NOT_STARTED,
        };
        self.shared.show(status);
        self.launched = launched.ok();
    }

    /// Whether "Quit Akort" was clicked at any time, also after the daemon was done; call it once the icon is gone.
    pub fn quit_requested(&mut self) -> bool {
        while let Ok(command) = self.commands.try_recv() {
            if command == TrayCommand::Quit {
                self.shared.quit();
            }
        }
        *self.shared.quit.borrow()
    }
}
