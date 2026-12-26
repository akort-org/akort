use std::io;
use std::ptr::null;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetSystemMetrics, HMENU, MF_GRAYED, MF_SEPARATOR,
    MF_STRING, PostMessageW, SM_MENUDROPALIGNMENT, SetForegroundWindow, SetMenuDefaultItem,
    TPM_LEFTALIGN, TPM_RIGHTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, WM_NULL,
};

use super::message::label;
use crate::TrayView;
use crate::menu::{self, DEFAULT_ITEM, ItemKind};

pub(super) struct Popup(HMENU);

impl Popup {
    #[allow(unsafe_code)]
    pub(super) fn new(view: &TrayView) -> io::Result<Self> {
        // SAFETY: takes no arguments.
        let handle = unsafe { CreatePopupMenu() };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let popup = Self(handle);
        for item in menu::items(view) {
            let (flags, text) = match &item.kind {
                ItemKind::Separator => (MF_SEPARATOR, label("")),
                ItemKind::Text {
                    label: text,
                    enabled,
                } => {
                    let state = if *enabled { 0 } else { MF_GRAYED };
                    (MF_STRING | state, label(text))
                }
            };
            // SAFETY: the menu is alive and copies the terminated text.
            check(unsafe { AppendMenuW(popup.0, flags, item.id.raw() as usize, text.as_ptr()) })?;
        }
        // SAFETY: the menu is alive; the last argument says that the item is named by its id.
        check(unsafe { SetMenuDefaultItem(popup.0, DEFAULT_ITEM.raw() as u32, 0) })?;
        Ok(popup)
    }

    /// Returns once the menu is closed. Dispatches messages meanwhile; the chosen item arrives as WM_COMMAND.
    #[allow(unsafe_code)]
    pub(super) fn track(&self, window: HWND, x: i32, y: i32) -> io::Result<()> {
        // SAFETY: the window belongs to this thread. Without the foreground a click elsewhere would not close the menu.
        if unsafe { SetForegroundWindow(window) } == 0 {
            tracing::warn!(
                code = "tray_menu_not_foreground",
                "the tray menu may stay open after a click elsewhere"
            );
        }
        // SAFETY: a plain query. Right-handed tablets and right-to-left systems drop menus to the left.
        let align = match unsafe { GetSystemMetrics(SM_MENUDROPALIGNMENT) } {
            0 => TPM_LEFTALIGN,
            _ => TPM_RIGHTALIGN,
        };
        // SAFETY: menu and window are alive and belong to this thread.
        let tracked = check(unsafe {
            TrackPopupMenu(self.0, align | TPM_RIGHTBUTTON, x, y, 0, window, null())
        });
        // SAFETY: an empty message; it makes Windows finish the switch away from this window.
        let nudged = check(unsafe { PostMessageW(window, WM_NULL, 0, 0) });
        tracked.and(nudged)
    }
}

impl Drop for Popup {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: this is the only owner, and the menu is not attached to a window.
        unsafe { DestroyMenu(self.0) };
    }
}

fn check(result: i32) -> io::Result<()> {
    match result {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(()),
    }
}
