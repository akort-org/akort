//! A tray icon with a small menu beside a long-running worker. It knows nothing of what the worker does.

mod host;
#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
mod icon;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
// The logout rules need no AppKit, so every host tests them.
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/lifecycle.rs"]
mod macos_lifecycle;
mod menu;
mod session;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod unsupported;
#[cfg(windows)]
mod windows;

use tokio::sync::{mpsc, watch};

/// What the icon shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrayView {
    pub visible: bool,
    /// Text of the disabled menu header, also the tooltip.
    pub status: String,
    pub actions: TrayActions,
}

/// Which items of the menu work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrayActions {
    #[default]
    All,
    QuitOnly,
    None,
}

impl TrayActions {
    pub const fn open(self) -> bool {
        matches!(self, Self::All)
    }

    pub const fn quit(self) -> bool {
        matches!(self, Self::All | Self::QuitOnly)
    }
}

/// What the user asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    Open {
        /// Lets the opened window take the focus on Wayland.
        activation_token: Option<String>,
    },
    Quit,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrayState {
    /// The view asks for no icon, or the icon is gone again.
    #[default]
    Hidden,
    Visible,
    /// The view asks for an icon and this desktop shows none; a warning in the log says why.
    Unavailable,
}

/// The tray's ends of the channels to the worker.
#[derive(Debug)]
pub struct TrayPort {
    pub view: watch::Receiver<TrayView>,
    pub commands: mpsc::UnboundedSender<TrayCommand>,
    pub state: watch::Sender<TrayState>,
}

/// Runs `worker` with a tray icon beside it; returns its value after the icon is gone. Must be called on the process's main thread.
pub fn host<T: Send + 'static>(port: TrayPort, worker: impl FnOnce() -> T + Send + 'static) -> T {
    #[cfg(target_os = "macos")]
    return host::around(port, worker, macos::run);
    #[cfg(target_os = "linux")]
    return host::beside(port, worker, |session| {
        linux::run(session, linux::Bus::Session)
    });
    #[cfg(windows)]
    return host::beside(port, worker, windows::run);
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    return host::beside(port, worker, unsupported::run);
}
