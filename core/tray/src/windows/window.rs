use std::cell::RefCell;
use std::io;
use std::ops::Deref;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
    PostMessageW, RegisterClassExW, UnregisterClassW, WNDCLASSEXW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows_sys::core::PCWSTR;
use windows_sys::w;

use super::tray::Tray;

pub(super) const CLASS: PCWSTR = w!("AkortTray");

thread_local! {
    static TRAY: RefCell<Option<Rc<Tray>>> = const { RefCell::new(None) };
}

/// The tray that this thread's window procedure serves, for as long as this lives.
pub(super) struct Installed(Rc<Tray>);

impl Installed {
    pub(super) fn new(tray: Tray) -> Self {
        let tray = Rc::new(tray);
        TRAY.set(Some(Rc::clone(&tray)));
        Self(tray)
    }
}

impl Deref for Installed {
    type Target = Tray;

    fn deref(&self) -> &Tray {
        &self.0
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        drop(TRAY.take());
    }
}

#[allow(unsafe_code)]
unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let tray = TRAY.try_with(|tray| tray.borrow().clone()).ok().flatten();
    if let Some(tray) = tray {
        // A panic must not unwind into Windows; the message loop resumes it.
        match catch_unwind(AssertUnwindSafe(|| tray.handle(message, wparam, lparam))) {
            Ok(Some(result)) => return result,
            Ok(None) => {}
            Err(panic) => {
                tray.fail(panic);
                return 0;
            }
        }
    }
    // SAFETY: the arguments are the system's own.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

/// Never shown, but an ordinary top-level window: message-only ones get no "TaskbarCreated" broadcast.
pub(super) struct Window {
    handle: HWND,
    mailbox: Mailbox,
    _class: Class,
}

impl Window {
    #[allow(unsafe_code)]
    pub(super) fn create() -> io::Result<Self> {
        let class = Class::register()?;
        // SAFETY: the class is registered, and its procedure takes no creation parameter.
        let handle = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                CLASS,
                w!("Akort"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                class.0,
                null(),
            )
        };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            handle,
            mailbox: Mailbox(Arc::new(Mutex::new(Some(handle as usize)))),
            _class: class,
        })
    }

    pub(super) fn handle(&self) -> HWND {
        self.handle
    }

    pub(super) fn mailbox(&self) -> Mailbox {
        self.mailbox.clone()
    }
}

impl Drop for Window {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        self.mailbox.close();
        // SAFETY: created by this thread, and nothing else destroys it.
        if unsafe { DestroyWindow(self.handle) } == 0 {
            let error = io::Error::last_os_error();
            tracing::warn!(code = "tray_window_left", %error, "the hidden tray window stays until the thread ends");
        }
    }
}

struct Class(HINSTANCE);

impl Class {
    #[allow(unsafe_code)]
    fn register() -> io::Result<Self> {
        // SAFETY: null names the running program.
        let module = unsafe { GetModuleHandleW(null()) };
        if module.is_null() {
            return Err(io::Error::last_os_error());
        }
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(procedure),
            hInstance: module,
            lpszClassName: CLASS,
            ..Default::default()
        };
        // SAFETY: `class` is complete, and its name and procedure are static.
        match unsafe { RegisterClassExW(&class) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(Self(module)),
        }
    }
}

impl Drop for Class {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: registered by this module; its only window is gone.
        if unsafe { UnregisterClassW(CLASS, self.0) } == 0 {
            let error = io::Error::last_os_error();
            tracing::warn!(code = "tray_class_left", %error, "the window class of the tray stays registered");
        }
    }
}

/// Reaches the window from any thread while it exists; the handle may belong to someone else afterwards.
#[derive(Clone)]
pub(super) struct Mailbox(Arc<Mutex<Option<usize>>>);

impl Mailbox {
    #[allow(unsafe_code)]
    pub(super) fn post(&self, message: u32) {
        let window = self.window();
        let Some(handle) = *window else { return };
        // SAFETY: the window exists while the lock is held, and the message carries no pointer.
        if unsafe { PostMessageW(handle as HWND, message, 0, 0) } == 0 {
            let error = io::Error::last_os_error();
            tracing::warn!(code = "tray_message_lost", message, %error, "the tray missed a change");
        }
    }

    fn close(&self) {
        *self.window() = None;
    }

    fn window(&self) -> std::sync::MutexGuard<'_, Option<usize>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Dispatches this thread's messages until WM_QUIT.
#[allow(unsafe_code)]
pub(super) fn pump() -> io::Result<()> {
    let mut message = MSG::default();
    loop {
        // SAFETY: `message` is writable; null asks for every message of this thread.
        match unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } {
            -1 => return Err(io::Error::last_os_error()),
            0 => return Ok(()),
            // SAFETY: filled in by GetMessageW.
            _ => unsafe { DispatchMessageW(&message) },
        };
    }
}
