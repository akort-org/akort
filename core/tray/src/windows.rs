//! The icon in the notification area, its menu as a popup. Every window and handle stays on the tray thread.

mod icon;
mod message;
mod popup;
mod shell;
#[cfg(test)]
mod tests;
mod tray;
mod window;

use std::io;
use std::panic::resume_unwind;

use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};

use self::shell::{Shell, SystemShell};
use self::tray::Tray;
use self::window::{Installed, Window};
use crate::TrayState;
use crate::session::{Session, Wake};

pub(crate) fn run(session: Session) {
    run_with(session, SystemShell);
}

fn run_with(session: Session, shell: impl Shell + 'static) {
    let state = session.state();
    if let Err(error) = serve(session, shell) {
        tracing::warn!(code = error.code, error = %error.cause, "Akort has no tray icon: {}", error.what);
        crate::session::set_state(&state, TrayState::Unavailable);
    }
}

/// Why the tray cannot go on.
struct Failure {
    code: &'static str,
    what: &'static str,
    cause: io::Error,
}

fn failure(code: &'static str, what: &'static str) -> impl FnOnce(io::Error) -> Failure {
    move |cause| Failure { code, what, cause }
}

fn serve(session: Session, shell: impl Shell + 'static) -> Result<(), Failure> {
    use_physical_pixels();
    let window = Window::create().map_err(failure(
        "tray_window_failed",
        "its hidden window is missing",
    ))?;
    let taskbar_created = message::taskbar_created().unwrap_or_else(|error| {
        tracing::warn!(code = "tray_no_restart_message", %error, "the tray icon will not survive a restart of Explorer");
        0
    });
    let mailbox = window.mailbox();
    // Dropped before the window: the icon refers to it.
    let tray = Installed::new(Tray::new(window.handle(), session, shell, taskbar_created));
    let relayed = tray.session().relay(move |wake| {
        mailbox.post(match wake {
            Wake::View => message::VIEW,
            Wake::Stop => message::STOP,
        });
    });
    relayed.map_err(failure("tray_relay_failed", "nothing can update it"))?;
    let ended = window::pump();
    tray.leave();
    if let Some(panic) = tray.take_panic() {
        resume_unwind(panic);
    }
    ended.map_err(failure("tray_loop_failed", "its message loop broke"))?;
    if !tray.told_to_stop() {
        let cause = io::Error::other("an unexpected WM_QUIT");
        return Err(failure("tray_loop_ended", "its message loop ended early")(
            cause,
        ));
    }
    Ok(())
}

/// The shell reports clicks in physical pixels; an unaware thread would open the menu elsewhere on a scaled display.
#[allow(unsafe_code)]
fn use_physical_pixels() {
    // SAFETY: a plain call that affects this thread only.
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if previous.is_null() {
        let error = io::Error::last_os_error();
        tracing::warn!(code = "tray_dpi_unaware", %error, "the tray menu may open in the wrong place on a scaled display");
    }
}
