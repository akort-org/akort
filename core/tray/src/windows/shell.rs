use std::io;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NOTIFY_ICON_MESSAGE, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, NOTIFYICONDATAW_0,
    Shell_NotifyIconW,
};

use super::icon::Icon;
use super::message::{ICON, ICON_ID, tip};

/// The calls to the notification area; they may dispatch messages sent to this thread before they return.
pub(super) trait Shell {
    fn notify(&self, message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> io::Result<()>;
}

pub(super) struct SystemShell;

impl Shell for SystemShell {
    #[allow(unsafe_code)]
    fn notify(&self, message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> io::Result<()> {
        // SAFETY: `data` is initialized and carries its own size.
        match unsafe { Shell_NotifyIconW(message, data) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }
}

/// Adds the icon, or updates the one that is already there.
pub(super) fn show(shell: &dyn Shell, window: HWND, icon: &Icon, text: &str) -> io::Result<()> {
    let mut data = NOTIFYICONDATAW {
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: ICON,
        hIcon: icon.handle(),
        szTip: tip(text),
        ..identity(window)
    };
    if let Err(error) = shell.notify(NIM_ADD, &data) {
        // An add that timed out may have worked, and "TaskbarCreated" also comes while the icon is still there.
        if shell.notify(NIM_MODIFY, &data).is_err() {
            return Err(error);
        }
        tracing::warn!(code = "tray_add_recovered", %error, "Windows refused a new tray icon and updated the one it has");
    }
    data.Anonymous = NOTIFYICONDATAW_0 {
        uVersion: NOTIFYICON_VERSION_4,
    };
    shell.notify(NIM_SETVERSION, &data)
}

/// Changes the picture and the tooltip of an icon that is there.
pub(super) fn update(shell: &dyn Shell, window: HWND, icon: &Icon, text: &str) -> io::Result<()> {
    let data = NOTIFYICONDATAW {
        uFlags: NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        hIcon: icon.handle(),
        szTip: tip(text),
        ..identity(window)
    };
    shell.notify(NIM_MODIFY, &data)
}

pub(super) fn remove(shell: &dyn Shell, window: HWND) -> io::Result<()> {
    shell.notify(NIM_DELETE, &identity(window))
}

fn identity(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: u32::from(ICON_ID),
        ..Default::default()
    }
}
