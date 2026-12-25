//! Headless board capture: await presented frames, grab the X11 client window losslessly, verify the PNG.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Duration;

use akort_gpui::RootView;
use akort_gpui::views::onboarding::awaits_account_search;
use gpui::{App, Context, Task, Window, WindowHandle};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// Exit codes: 0 ok, 5 no window, page not ready or no frame in time, 6 capture tool failed, 7 wrong or invalid PNG.
pub const EXIT_NO_FRAME: u8 = 5;
pub const EXIT_CAPTURE: u8 = 6;
pub const EXIT_INVALID_PNG: u8 = 7;
const CAPTURE_DEADLINE: Duration = Duration::from_secs(60);
const READY_POLL_INTERVAL: Duration = Duration::from_millis(16);
/// gpui_platform_linux 0.3.0 creates X11 windows at `origin.x + 2`; capture cancels it so the client fills a screen-sized Xvfb.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub const X11_CREATE_X_SHIFT: f32 = 2.0;
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
pub const X11_CREATE_X_SHIFT: f32 = 0.0;

/// What the page still waits for before it shows what it was opened for.
fn still_loading(root: &RootView, cx: &mut Context<RootView>) -> Option<&'static str> {
    let session = root.session().clone();
    if !session.read(cx).is_active_transcript_ready() {
        return Some("the active transcript");
    }
    session
        .update(cx, |session, cx| awaits_account_search(session, cx))
        .then_some("the search for accounts in Step 01")
}

/// Waits for the window, a loaded page, two presented frames and the capture, then quits with the outcome in `exit`.
pub fn capture_after_open(
    task: Task<gpui::Result<WindowHandle<RootView>>>,
    path: PathBuf,
    exit: Rc<Cell<u8>>,
    cx: &mut App,
) {
    let deadline = cx.background_executor().timer(CAPTURE_DEADLINE);
    let waiting = Rc::new(Cell::new("the window"));
    let watchdog_waiting = waiting.clone();
    let watchdog_exit = exit.clone();
    cx.spawn(async move |cx| {
        deadline.await;
        let what = watchdog_waiting.get();
        eprintln!("capture: gave up after {CAPTURE_DEADLINE:?} waiting for {what}");
        watchdog_exit.set(EXIT_NO_FRAME);
        cx.update(|cx| cx.quit());
    })
    .detach();

    cx.spawn(async move |cx| {
        let finish = |code: u8, cx: &mut gpui::AsyncApp| {
            exit.set(code);
            cx.update(|cx| cx.quit());
        };
        let handle = match task.await {
            Ok(handle) => handle,
            Err(error) => {
                eprintln!("capture: window failed to open: {error:#}");
                return finish(EXIT_NO_FRAME, cx);
            }
        };
        loop {
            match handle.update(cx, |root, _, cx| still_loading(root, cx)) {
                Ok(None) => break,
                Ok(Some(what)) => {
                    waiting.set(what);
                    cx.background_executor().timer(READY_POLL_INTERVAL).await;
                }
                Err(_) => {
                    let what = waiting.get();
                    eprintln!("capture: window closed while waiting for {what}");
                    return finish(EXIT_NO_FRAME, cx);
                }
            }
        }
        waiting.set("a presented frame");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let scheduled = handle.update(cx, |_, window, _| {
            window.on_next_frame(move |window, _| {
                window.on_next_frame(move |window, _| {
                    tx.send(window_target(window)).ok();
                });
                window.refresh();
            });
            window.refresh();
        });
        if scheduled.is_err() {
            eprintln!("capture: window closed before its first frame");
            return finish(EXIT_NO_FRAME, cx);
        }
        let (target, expected) = match rx.await {
            Ok(Ok(target)) => target,
            Ok(Err(error)) => {
                eprintln!("capture: {error}");
                return finish(EXIT_CAPTURE, cx);
            }
            Err(_) => {
                eprintln!("capture: frame callback dropped");
                return finish(EXIT_NO_FRAME, cx);
            }
        };
        waiting.set("the screenshot");
        let output = path.clone();
        let grabbed = cx
            .background_executor()
            .spawn(async move { grab_window(&target, &output) })
            .await;
        if let Err(error) = grabbed {
            eprintln!("capture: {error}");
            return finish(EXIT_CAPTURE, cx);
        }
        match png_dimensions(&path) {
            Ok(actual) if actual == expected => {
                println!("captured {} ({}x{})", path.display(), actual.0, actual.1);
                finish(0, cx);
            }
            Ok(actual) => {
                eprintln!("capture: expected {expected:?} px, got {actual:?}");
                finish(EXIT_INVALID_PNG, cx);
            }
            Err(error) => {
                eprintln!("capture: {error}");
                finish(EXIT_INVALID_PNG, cx);
            }
        }
    })
    .detach();
}

/// The X11 window id and the physical client size the PNG must have.
fn window_target(window: &Window) -> Result<(String, (u32, u32)), String> {
    let raw = HasWindowHandle::window_handle(window)
        .map_err(|e| format!("no native window handle: {e}"))?
        .as_raw();
    let id = match raw {
        RawWindowHandle::Xlib(h) => format!("0x{:x}", h.window),
        RawWindowHandle::Xcb(h) => format!("0x{:x}", h.window.get()),
        other => return Err(format!("capture needs an X11 window, got {other:?}")),
    };
    let size = window.viewport_size();
    let scale = window.scale_factor();
    let physical = (
        (f32::from(size.width) * scale).round() as u32,
        (f32::from(size.height) * scale).round() as u32,
    );
    Ok((id, physical))
}

/// ImageMagick reads the client window from the X server as lossless PNG.
fn grab_window(window_id: &str, path: &Path) -> Result<(), String> {
    let output = Command::new("import")
        .arg("-silent")
        .arg("-window")
        .arg(window_id)
        .arg(format!("png:{}", path.display()))
        .output()
        .map_err(|e| format!("cannot run ImageMagick `import`: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "`import` failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Reads width and height from the PNG signature + IHDR chunk.
pub fn png_dimensions(path: &Path) -> Result<(u32, u32), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    parse_png_dimensions(&bytes).ok_or_else(|| format!("{} is not a valid PNG", path.display()))
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];
    if bytes.len() < 24 || bytes[..8] != SIGNATURE || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let word =
        |at: usize| u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    Some((word(16), word(20)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n', 0, 0, 0, 13,
        ];
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png
    }

    #[test]
    fn reads_ihdr_dimensions() {
        assert_eq!(parse_png_dimensions(&png(1440, 900)), Some((1440, 900)));
        assert_eq!(parse_png_dimensions(b"not a png at all, really"), None);
    }

    #[test]
    fn rejects_truncated_wrong_signature_and_non_ihdr_chunks() {
        let valid = png(320, 240);
        assert_eq!(parse_png_dimensions(&valid[..23]), None, "truncated");
        assert_eq!(parse_png_dimensions(&[]), None);
        let mut bad_signature = valid.clone();
        bad_signature[1] = b'X';
        assert_eq!(parse_png_dimensions(&bad_signature), None);
        let mut other_chunk = valid.clone();
        other_chunk[12..16].copy_from_slice(b"IDAT");
        assert_eq!(parse_png_dimensions(&other_chunk), None);
    }

    #[test]
    fn png_dimensions_reads_files() {
        let dir = std::env::temp_dir().join(format!(
            "akort-capture-{}",
            crate::handoff::fsutil::unique_suffix()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("frame.png");
        assert!(png_dimensions(&file).is_err(), "missing file");
        std::fs::write(&file, png(2560, 1440)).unwrap();
        assert_eq!(png_dimensions(&file), Ok((2560, 1440)));
        std::fs::write(&file, b"garbage").unwrap();
        assert!(png_dimensions(&file).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn capture_exit_codes_are_disjoint_from_startup_codes() {
        let capture = [EXIT_NO_FRAME, EXIT_CAPTURE, EXIT_INVALID_PNG];
        let startup = [crate::EXIT_USAGE, crate::EXIT_BACKEND, crate::EXIT_FONTS];
        let mut all: Vec<u8> = capture.iter().chain(&startup).copied().collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 6);
        assert!(!all.contains(&0), "0 means success");
    }
}
