use std::io;
use std::ptr::{copy_nonoverlapping, null_mut};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HBITMAP,
};
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, DestroyIcon, HICON, ICONINFO, SM_CXSMICON,
};

use crate::icon::{bgra_premultiplied, bitmap_for};

/// The small icon size where Windows does not name one.
const DEFAULT_SIZE: u32 = 16;

/// How many pixels an icon in the notification area has at the window's scale.
#[allow(unsafe_code)]
pub(super) fn wanted_size(window: HWND) -> u32 {
    // SAFETY: plain queries; a bad window only yields 0.
    let size = unsafe { GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(window)) };
    match u32::try_from(size) {
        Ok(size) if size > 0 => size,
        _ => {
            tracing::warn!(
                code = "tray_icon_size_unknown",
                fallback = DEFAULT_SIZE,
                "Windows names no size for the tray icon"
            );
            DEFAULT_SIZE
        }
    }
}

/// An icon made for one size; the shell scales the premade bitmap if that differs a little.
pub(super) struct Icon {
    handle: HICON,
    size: u32,
}

impl Icon {
    #[allow(unsafe_code)]
    pub(super) fn new(size: u32) -> io::Result<Self> {
        let image = bitmap_for(size).map_err(io::Error::other)?;
        let color = Bitmap::color(image.size, &bgra_premultiplied(&image))?;
        let mask = Bitmap::empty_mask(image.size)?;
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask.0,
            hbmColor: color.0,
        };
        // SAFETY: both bitmaps are alive; the icon gets copies of them.
        let handle = unsafe { CreateIconIndirect(&info) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { handle, size })
    }

    pub(super) fn handle(&self) -> HICON {
        self.handle
    }

    pub(super) fn size(&self) -> u32 {
        self.size
    }
}

impl Drop for Icon {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: this is the only owner, and the shell keeps a copy of its own.
        unsafe { DestroyIcon(self.handle) };
    }
}

struct Bitmap(HBITMAP);

impl Bitmap {
    #[allow(unsafe_code)]
    fn color(size: u32, bgra: &[u8]) -> io::Result<Self> {
        assert_eq!(bgra.len(), size as usize * size as usize * 4);
        let side = size as i32;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: side,
                // Negative: the top row comes first.
                biHeight: -side,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = null_mut();
        // SAFETY: DIB_RGB_COLORS needs no device context, and `info` describes a bitmap without a palette.
        let handle = unsafe {
            CreateDIBSection(
                null_mut(),
                &info,
                DIB_RGB_COLORS,
                &mut pixels,
                null_mut(),
                0,
            )
        };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let bitmap = Self(handle);
        if pixels.is_null() {
            return Err(io::Error::other("a bitmap without pixels"));
        }
        // SAFETY: the section holds size * size pixels of four bytes, which is the checked length of `bgra`.
        unsafe { copy_nonoverlapping(bgra.as_ptr(), pixels.cast::<u8>(), bgra.len()) };
        Ok(bitmap)
    }

    /// Hides nothing: the alpha of the color bitmap decides.
    #[allow(unsafe_code)]
    fn empty_mask(size: u32) -> io::Result<Self> {
        let row = size.div_ceil(16) as usize * 2;
        let bits = vec![0_u8; row * size as usize];
        // SAFETY: one bit per pixel in rows of whole words, exactly what `bits` holds.
        let handle = unsafe { CreateBitmap(size as i32, size as i32, 1, 1, bits.as_ptr().cast()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }
}

impl Drop for Bitmap {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: this is the only owner, and no device context has it selected.
        unsafe { DeleteObject(self.0) };
    }
}
