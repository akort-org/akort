//! Not implemented yet: warns and leaves the worker without an icon.

use crate::TrayState;
use crate::session::Session;

pub(crate) fn run(session: Session) {
    tracing::warn!(
        code = "tray_not_implemented",
        "Akort has no tray icon on Windows yet"
    );
    session.set_state(TrayState::Unavailable);
}

/// Never called: proves that the manifest enables what the backend needs, and keeps the shared parts in use.
#[allow(dead_code, unsafe_code)]
fn contract(session: Session) {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        BITMAPINFO, CreateBitmap, CreateDIBSection, DeleteObject,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        NIM_ADD, NIN_SELECT, NINF_KEY, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW, EndMenu, GetMessageW,
        GetSystemMetrics, ICONINFO, MSG, PostMessageW, RegisterClassExW, RegisterWindowMessageW,
        SM_CXSMICON, SetForegroundWindow, SetMenuDefaultItem, TrackPopupMenu, WNDCLASSEXW,
    };

    use crate::{icon, menu, session::Wake};

    unsafe extern "system" fn procedure(w: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        // SAFETY: the arguments are the system's own.
        unsafe { DefWindowProcW(w, m, wp, lp) }
    }
    let class = WNDCLASSEXW {
        lpfnWndProc: Some(procedure),
        ..Default::default()
    };
    let functions = (
        (CreateBitmap as *const (), CreateDIBSection as *const ()),
        (DeleteObject as *const (), GetModuleHandleW as *const ()),
        (
            Shell_NotifyIconW as *const (),
            CreateIconIndirect as *const (),
        ),
        (CreatePopupMenu as *const (), CreateWindowExW as *const ()),
        (EndMenu as *const (), GetMessageW as *const ()),
        (GetSystemMetrics as *const (), PostMessageW as *const ()),
        (
            RegisterClassExW as *const (),
            RegisterWindowMessageW as *const (),
        ),
        (
            SetForegroundWindow as *const (),
            SetMenuDefaultItem as *const (),
        ),
        TrackPopupMenu as *const (),
    );
    let data = (
        NOTIFYICONDATAW::default(),
        ICONINFO::default(),
        BITMAPINFO::default(),
        MSG::default(),
    );
    let _ = (class, functions, data);
    let _ = (NIM_ADD, NIN_SELECT, NINF_KEY, SM_CXSMICON);

    let _ = icon::bitmap_for(16).map(|image| icon::bgra_premultiplied(&image));
    for item in menu::items(&session.clicks.view()) {
        let _ = (item.id == menu::DEFAULT_ITEM, item.id.raw(), item.kind);
    }
    if let Some(id) = menu::ItemId::from_raw(0) {
        session.clicks.item(id, None);
    }
    session.clicks.icon(None);
    let _ = session.relay(|wake| match wake {
        Wake::View | Wake::Stop => {}
    });
}
