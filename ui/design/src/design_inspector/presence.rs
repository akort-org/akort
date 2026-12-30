//! Which windows show the inspector, and what the latest frame of each had of a design under review.

use std::collections::HashMap;

use gpui::{App, IntoElement, Styled, WeakEntity, WindowId, canvas, px};

use super::picture_canvas::PictureCanvasState;
use super::state::{ArtifactCacheKey, release_designs};
use akort_ui_session::session::DesktopSession;

/// An artboard, some of which was visible in a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PaintedFrame {
    /// The design under review; `None` for a standalone preview.
    pub review: Option<ArtifactCacheKey>,
    /// Of the bytes that were drawn.
    pub sha256: String,
    pub artboard: String,
}

#[derive(Default)]
struct OpenWindow {
    /// How many inspectors the window shows; two for the moment in which one replaces the other.
    places: usize,
    painted: Option<PaintedFrame>,
    /// What `painted` was when the session last heard of it.
    told: Option<PaintedFrame>,
}

#[derive(Default)]
pub(super) struct OpenWindows(HashMap<WindowId, OpenWindow>);

impl OpenWindows {
    pub fn painted_in(&self, window: WindowId) -> Option<&PaintedFrame> {
        self.0.get(&window)?.painted.as_ref()
    }

    pub fn painted(&self) -> impl Iterator<Item = &PaintedFrame> {
        self.0.values().filter_map(|window| window.painted.as_ref())
    }
}

fn windows(cx: &mut App) -> &mut OpenWindows {
    &mut cx.default_global::<PictureCanvasState>().windows
}

/// Notes what the frame that `window` is painting shows; every frame starts with nothing.
pub(super) fn note_painted(window: WindowId, frame: PaintedFrame, cx: &mut App) {
    if let Some(open) = windows(cx).0.get_mut(&window) {
        open.painted = Some(frame);
    }
}

/// Lives as long as the element is part of consecutive frames of its window.
struct Presence;

impl Presence {
    fn begin(window: WindowId, cx: &mut gpui::Context<Self>) -> Self {
        let windows = windows(cx);
        windows.0.entry(window).or_default().places += 1;
        cx.on_release(move |_, cx| Self::end(window, cx)).detach();
        Self
    }

    fn end(window: WindowId, cx: &mut App) {
        let windows = windows(cx);
        if let Some(open) = windows.0.get_mut(&window) {
            open.places -= 1;
            if open.places == 0 {
                windows.0.remove(&window);
            }
        }
        if windows.0.is_empty() {
            release_designs(cx);
        }
    }
}

/// Must be the last child of the inspector, so that it is painted after the design.
pub(super) fn render_presence(session: WeakEntity<DesktopSession>) -> impl IntoElement {
    canvas(
        |_, window, cx| {
            let id = window.window_handle().window_id();
            window.use_keyed_state("design-inspector-presence", cx, |_, cx| {
                Presence::begin(id, cx)
            });
            if let Some(open) = windows(cx).0.get_mut(&id) {
                open.painted = None;
            }
        },
        move |_, (), window, cx| {
            let id = window.window_handle().window_id();
            let Some(open) = windows(cx).0.get_mut(&id) else {
                return;
            };
            if open.told == open.painted {
                return;
            }
            open.told.clone_from(&open.painted);
            // Approve was rendered before this was known, and a window that is drawing hears nothing.
            cx.defer(move |cx| {
                session.update(cx, |_, cx| cx.notify()).ok();
            });
        },
    )
    .absolute()
    .size(px(0.0))
}
