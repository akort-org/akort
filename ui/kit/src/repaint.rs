//! Repaints one surface of a window instead of all of them, for state that changes without a session notify.

use std::collections::HashMap;

use gpui::{App, EntityId, Global, Window, WindowId};

/// The views that draw a window's surfaces; a pop-out draws both with one view.
#[derive(Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct Surfaces {
    #[doc(hidden)]
    pub panel: EntityId,
    #[doc(hidden)]
    pub chat: EntityId,
}

#[derive(Default)]
struct WindowSurfaces(HashMap<WindowId, Surfaces>);

impl Global for WindowSurfaces {}

#[doc(hidden)]
pub fn register(window_id: WindowId, surfaces: Surfaces, cx: &mut App) {
    cx.default_global::<WindowSurfaces>()
        .0
        .insert(window_id, surfaces);
}

/// Forgets `surfaces`, unless another root has taken the window over since.
#[doc(hidden)]
pub fn unregister(window_id: WindowId, surfaces: Surfaces, cx: &mut App) {
    let windows = &mut cx.default_global::<WindowSurfaces>().0;
    if windows.get(&window_id) == Some(&surfaces) {
        windows.remove(&window_id);
    }
}

/// Repaints the Control Panel, or the page in its place.
pub fn panel(window: &mut Window, cx: &mut App) {
    repaint("panel", |surfaces| surfaces.panel, window, cx);
}

/// Repaints the Coordinator chat.
pub fn chat(window: &mut Window, cx: &mut App) {
    repaint("chat", |surfaces| surfaces.chat, window, cx);
}

fn repaint(
    surface: &'static str,
    view: impl FnOnce(&Surfaces) -> EntityId,
    window: &mut Window,
    cx: &mut App,
) {
    let window_id = window.window_handle().window_id();
    let view = cx
        .try_global::<WindowSurfaces>()
        .and_then(|windows| windows.0.get(&window_id))
        .map(view);
    match view {
        Some(view) => cx.notify(view),
        None => {
            tracing::warn!(
                ?window_id,
                surface,
                "window has no registered surfaces; repainting all of it"
            );
            window.refresh();
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn registered_windows(cx: &App) -> usize {
    cx.try_global::<WindowSurfaces>()
        .map_or(0, |windows| windows.0.len())
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn forget_windows(cx: &mut App) {
    cx.default_global::<WindowSurfaces>().0.clear();
}
