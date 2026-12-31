//! Lightbox and Before/After swipe-diff state plus GPUI renderers for chat media.

mod render;
mod state;
mod swipe_diff;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use gpui::{App, Bounds, FocusHandle, Global, Pixels, WindowId};

pub use render::render_active_media_overlay_for_window;
pub use state::{
    LIGHTBOX_DEFAULT_ZOOM, LIGHTBOX_MAX_ZOOM, LIGHTBOX_MIN_ZOOM, LightboxState, MediaPreviewItem,
    SwipeDiffState,
};

#[derive(Default)]
pub struct WindowMediaOverlayState {
    pub lightbox: Option<LightboxState>,
    pub swipe_diff: Option<SwipeDiffState>,
    pub viewport_size: (f32, f32),
    pub stage_bounds: Option<Bounds<Pixels>>,
    focus_handle: Option<FocusHandle>,
    prior_focus: Option<FocusHandle>,
    pending_focus_restore: Option<FocusHandle>,
    needs_focus: bool,
}

#[derive(Default)]
pub struct ChatMediaOverlayState {
    pub by_window: HashMap<Option<WindowId>, WindowMediaOverlayState>,
    /// Windows whose shell gives an overlay the focus and takes it back.
    shell_owned: HashSet<Option<WindowId>>,
}

impl Global for ChatMediaOverlayState {}

fn overlay_entry_mut(cx: &mut App, window_id: Option<WindowId>) -> &mut WindowMediaOverlayState {
    cx.default_global::<ChatMediaOverlayState>()
        .by_window
        .entry(window_id)
        .or_default()
}

/// From here on the shell of `window_id` moves the focus; the overlays there neither take, save nor restore it.
pub fn let_shell_own_focus(window_id: Option<WindowId>, cx: &mut App) {
    cx.default_global::<ChatMediaOverlayState>()
        .shell_owned
        .insert(window_id);
}

pub fn release_shell_focus(window_id: Option<WindowId>, cx: &mut App) {
    cx.default_global::<ChatMediaOverlayState>()
        .shell_owned
        .remove(&window_id);
}

fn is_focus_shell_owned(window_id: Option<WindowId>, cx: &App) -> bool {
    cx.try_global::<ChatMediaOverlayState>()
        .is_some_and(|state| state.shell_owned.contains(&window_id))
}

/// The handle that has the keys of the open overlay; `None` also when none is open.
pub fn open_media_overlay_focus(window_id: Option<WindowId>, cx: &App) -> Option<FocusHandle> {
    let state = cx.try_global::<ChatMediaOverlayState>()?;
    let entry = state.by_window.get(&window_id)?;
    let is_open = entry.lightbox.is_some() || entry.swipe_diff.is_some();
    entry.focus_handle.clone().filter(|_| is_open)
}

fn save_prior_focus(
    entry: &mut WindowMediaOverlayState,
    current_focus: Option<FocusHandle>,
    overlay_handle: Option<&FocusHandle>,
) {
    if entry.prior_focus.is_none()
        && let Some(prev) = current_focus
        && overlay_handle != Some(&prev)
    {
        entry.prior_focus = Some(prev);
    }
}

pub fn open_lightbox_for_window(window_id: Option<WindowId>, item: MediaPreviewItem, cx: &mut App) {
    let takes_focus = !is_focus_shell_owned(window_id, cx);
    let focus_handle = cx.focus_handle();
    let entry = overlay_entry_mut(cx, window_id);
    let mut lightbox = LightboxState::new(item);
    if entry.viewport_size.0 > 0.0 && entry.viewport_size.1 > 0.0 {
        lightbox.set_viewport_size(entry.viewport_size.0, entry.viewport_size.1);
    }
    entry.lightbox = Some(lightbox);
    entry.swipe_diff = None;
    entry.pending_focus_restore = None;
    entry.needs_focus = takes_focus;
    entry.focus_handle.get_or_insert(focus_handle);
}

pub fn open_lightbox_in_window(
    window_id: Option<WindowId>,
    item: MediaPreviewItem,
    window: &gpui::Window,
    cx: &mut App,
) {
    let current_focus = window.focused(cx);
    capture_viewport(window_id, window, cx);
    if !is_focus_shell_owned(window_id, cx) {
        let entry = overlay_entry_mut(cx, window_id);
        let overlay_handle = entry.focus_handle.clone();
        save_prior_focus(entry, current_focus, overlay_handle.as_ref());
    }
    open_lightbox_for_window(window_id, item, cx);
}

pub fn open_swipe_diff_for_window(
    window_id: Option<WindowId>,
    before: MediaPreviewItem,
    after: MediaPreviewItem,
    cx: &mut App,
) {
    let takes_focus = !is_focus_shell_owned(window_id, cx);
    let focus_handle = cx.focus_handle();
    let entry = overlay_entry_mut(cx, window_id);
    entry.swipe_diff = Some(SwipeDiffState::new(before, after));
    entry.lightbox = None;
    entry.pending_focus_restore = None;
    entry.needs_focus = takes_focus;
    entry.focus_handle.get_or_insert(focus_handle);
}

pub fn open_swipe_diff_in_window(
    window_id: Option<WindowId>,
    before: MediaPreviewItem,
    after: MediaPreviewItem,
    window: &gpui::Window,
    cx: &mut App,
) {
    let current_focus = window.focused(cx);
    capture_viewport(window_id, window, cx);
    if !is_focus_shell_owned(window_id, cx) {
        let entry = overlay_entry_mut(cx, window_id);
        let overlay_handle = entry.focus_handle.clone();
        save_prior_focus(entry, current_focus, overlay_handle.as_ref());
    }
    open_swipe_diff_for_window(window_id, before, after, cx);
}

pub fn close_media_overlays_for_window(window_id: Option<WindowId>, cx: &mut App) {
    let state = cx.default_global::<ChatMediaOverlayState>();
    if let Some(entry) = state.by_window.get_mut(&window_id) {
        entry.lightbox = None;
        entry.swipe_diff = None;
        entry.needs_focus = false;
        if let Some(prev) = entry.prior_focus.take() {
            entry.pending_focus_restore = Some(prev);
        }
    }
}

pub fn close_media_overlays_in_window(
    window_id: Option<WindowId>,
    window: &mut gpui::Window,
    cx: &mut App,
) {
    let (prior, overlay_handle) = {
        let state = cx.default_global::<ChatMediaOverlayState>();
        if let Some(entry) = state.by_window.get_mut(&window_id) {
            entry.lightbox = None;
            entry.swipe_diff = None;
            entry.needs_focus = false;
            entry.pending_focus_restore = None;
            (entry.prior_focus.take(), entry.focus_handle.clone())
        } else {
            (None, None)
        }
    };
    if is_focus_shell_owned(window_id, cx) {
        return;
    }
    if let Some(prev) = prior {
        window.focus(&prev, cx);
    } else if overlay_handle.is_some_and(|handle| handle.is_focused(window)) {
        window.blur(cx);
    }
}

pub fn is_media_overlay_open_for_window(window_id: Option<WindowId>, cx: &App) -> bool {
    cx.try_global::<ChatMediaOverlayState>()
        .and_then(|state| state.by_window.get(&window_id))
        .is_some_and(|entry| entry.lightbox.is_some() || entry.swipe_diff.is_some())
}

fn cache_viewport(window_id: Option<WindowId>, size: (f32, f32), cx: &mut App) -> bool {
    if !size.0.is_finite() || !size.1.is_finite() || size.0 <= 0.0 || size.1 <= 0.0 {
        return false;
    }
    let entry = overlay_entry_mut(cx, window_id);
    let unchanged = (entry.viewport_size.0 - size.0).abs() < 0.5
        && (entry.viewport_size.1 - size.1).abs() < 0.5;
    if let Some(lightbox) = entry.lightbox.as_mut()
        && (!unchanged || lightbox.stage_size.is_none())
    {
        lightbox.set_viewport_size(size.0, size.1);
    }
    if unchanged {
        return false;
    }
    entry.viewport_size = size;
    true
}

fn fallback_viewport(window_id: Option<WindowId>, cx: &App) -> (f32, f32) {
    if let Some((w, h)) = cx
        .try_global::<ChatMediaOverlayState>()
        .and_then(|state| state.by_window.get(&window_id))
        .map(|entry| entry.viewport_size)
        .filter(|(w, h)| w.is_finite() && h.is_finite() && *w > 0.0 && *h > 0.0)
    {
        return (w, h);
    }
    if let Some(display) = cx.primary_display() {
        let size = display.bounds().size;
        let w = f32::from(size.width);
        let h = f32::from(size.height);
        if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
            return (w.min(1440.0), h.min(900.0));
        }
    }
    (1024.0, 768.0)
}

fn capture_viewport(window_id: Option<WindowId>, window: &gpui::Window, cx: &mut App) {
    let size = window.viewport_size();
    cache_viewport(
        window_id,
        (f32::from(size.width), f32::from(size.height)),
        cx,
    );
}
