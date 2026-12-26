use std::any::Any;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EndMenu, PostQuitMessage, WM_CLOSE, WM_COMMAND, WM_DISPLAYCHANGE, WM_DPICHANGED,
};

use super::icon::{Icon, wanted_size};
use super::message::{self, IconEvent, icon_event, menu_item};
use super::popup::Popup;
use super::shell::{self, Shell};
use crate::menu::APP_NAME;
use crate::session::Session;
use crate::{TrayState, TrayView};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presence {
    Absent,
    /// It is being added, or the taskbar may have lost it.
    Unsure,
    Shown,
}

/// The state behind the window procedure, which Windows re-enters: cells only, and no borrow outlives a statement.
pub(super) struct Tray {
    window: HWND,
    session: Session,
    shell: Box<dyn Shell>,
    taskbar_created: u32,
    icon: RefCell<Option<Rc<Icon>>>,
    presence: Cell<Presence>,
    menu_open: Cell<bool>,
    stopping: Cell<bool>,
    told_to_stop: Cell<bool>,
    panic: Cell<Option<Box<dyn Any + Send>>>,
}

impl Tray {
    /// `taskbar_created` is 0 if the message has no number.
    pub(super) fn new(
        window: HWND,
        session: Session,
        shell: impl Shell + 'static,
        taskbar_created: u32,
    ) -> Self {
        Self {
            window,
            session,
            shell: Box::new(shell),
            taskbar_created,
            icon: RefCell::new(None),
            presence: Cell::new(Presence::Absent),
            menu_open: Cell::new(false),
            stopping: Cell::new(false),
            told_to_stop: Cell::new(false),
            panic: Cell::new(None),
        }
    }

    pub(super) fn session(&self) -> &Session {
        &self.session
    }

    pub(super) fn told_to_stop(&self) -> bool {
        self.told_to_stop.get()
    }

    pub(super) fn take_panic(&self) -> Option<Box<dyn Any + Send>> {
        self.panic.take()
    }

    /// `None` leaves the message to Windows.
    pub(super) fn handle(&self, message: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match message {
            message::VIEW => self.follow_view(),
            message::STOP => {
                self.told_to_stop.set(true);
                self.quit();
            }
            message::ICON => match icon_event(wparam, lparam)? {
                IconEvent::Open => self.session.clicks.icon(None),
                IconEvent::Menu { x, y } => self.open_menu(x, y),
            },
            WM_COMMAND => self.session.clicks.item(menu_item(wparam, lparam)?, None),
            // Every top-level window can be asked to close; this one goes with the worker.
            WM_CLOSE => tracing::info!("the tray window ignores a request to close"),
            WM_DPICHANGED | WM_DISPLAYCHANGE => {
                self.follow_scale();
                return None;
            }
            _ if message == self.taskbar_created && message != 0 => {
                // The new taskbar is empty, but a mere change of its scale broadcasts the same message.
                if self.presence.get() == Presence::Shown {
                    self.presence.set(Presence::Unsure);
                }
                self.follow_view();
            }
            _ => return None,
        }
        Some(0)
    }

    pub(super) fn fail(&self, panic: Box<dyn Any + Send>) {
        self.panic.set(Some(panic));
        self.quit();
    }

    fn follow_view(&self) {
        if self.stopping.get() {
            return;
        }
        let view = self.session.clicks.view();
        if view.visible {
            self.show(&view);
        } else {
            self.close_menu();
            self.remove();
            self.session.set_state(TrayState::Hidden);
        }
    }

    fn follow_scale(&self) {
        let current = self.icon.borrow().as_ref().map(|icon| icon.size());
        if self.presence.get() == Presence::Shown && current != Some(wanted_size(self.window)) {
            self.follow_view();
        }
    }

    fn show(&self, view: &TrayView) {
        let icon = match self.fitting_icon() {
            Ok(icon) => icon,
            Err(error) => {
                tracing::warn!(code = "tray_icon_failed", %error, "Windows cannot make the tray icon");
                self.remove();
                return self.session.set_state(TrayState::Unavailable);
            }
        };
        let text = if view.status.is_empty() {
            APP_NAME
        } else {
            &view.status
        };
        if self.presence.get() == Presence::Shown {
            match shell::update(&*self.shell, self.window, &icon, text) {
                Ok(()) => return,
                Err(error) => {
                    tracing::warn!(code = "tray_update_failed", %error, "adding the tray icon again");
                }
            }
        }
        self.presence.set(Presence::Unsure);
        match shell::show(&*self.shell, self.window, &icon, text) {
            Ok(()) => {
                self.presence.set(Presence::Shown);
                self.session.set_state(TrayState::Visible);
            }
            Err(error) => {
                tracing::warn!(code = "tray_add_failed", %error, "no tray icon until the taskbar comes back");
                // One that ignores clicks, or that appears after all, must not stay.
                self.remove();
                self.session.set_state(TrayState::Unavailable);
            }
        }
    }

    /// Shared, so that a re-entrant change of size cannot destroy the one in use.
    fn fitting_icon(&self) -> std::io::Result<Rc<Icon>> {
        let size = wanted_size(self.window);
        let current = self.icon.borrow().clone();
        if let Some(icon) = current.filter(|icon| icon.size() == size) {
            return Ok(icon);
        }
        let icon = Rc::new(Icon::new(size)?);
        self.icon.replace(Some(Rc::clone(&icon)));
        Ok(icon)
    }

    fn remove(&self) {
        let before = self.presence.replace(Presence::Absent);
        if before == Presence::Absent {
            return;
        }
        if let Err(error) = shell::remove(&*self.shell, self.window)
            && before == Presence::Shown
        {
            tracing::warn!(code = "tray_remove_failed", %error, "the tray icon goes with its window");
        }
    }

    /// Runs a nested message loop: `handle` is entered again before this returns.
    fn open_menu(&self, x: i32, y: i32) {
        if self.stopping.get() || self.menu_open.replace(true) {
            return;
        }
        let shown = Popup::new(&self.session.clicks.view())
            .and_then(|popup| popup.track(self.window, x, y));
        self.menu_open.set(false);
        if let Err(error) = shown
            && !self.stopping.get()
        {
            tracing::warn!(code = "tray_menu_failed", %error, "the tray menu did not open");
        }
    }

    #[allow(unsafe_code)]
    fn close_menu(&self) {
        // SAFETY: takes no arguments and ends the menu of this thread only.
        if self.menu_open.get() && unsafe { EndMenu() } == 0 {
            let error = std::io::Error::last_os_error();
            tracing::warn!(code = "tray_menu_stuck", %error, "the tray menu did not close");
        }
    }

    #[allow(unsafe_code)]
    fn quit(&self) {
        self.stopping.set(true);
        self.close_menu();
        // SAFETY: only ends the message loop of this thread, also a nested one.
        unsafe { PostQuitMessage(0) };
    }

    /// Nothing brings the icon back after this.
    pub(super) fn leave(&self) {
        self.stopping.set(true);
        self.remove();
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.leave();
    }
}
