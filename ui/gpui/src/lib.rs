//! Akort desktop in GPUI: tokens, brand, pure geometry and Tree math, the shared `DesktopSession` and the view seam.

// Until the crates are cut, nothing outside this one uses what `test-support` exposes.
#![cfg_attr(
    all(feature = "test-support", not(test)),
    allow(dead_code, unused_imports)
)]

pub use akort_client::v1;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use akort_ui_kit::scale_counters;
pub use akort_ui_kit::{
    assets, brand, components, layout, perf, project_icon, project_palette, repaint, shortcuts,
    text_input, theme,
};
pub(crate) use akort_ui_kit::{form, format, images, scan_slot, surface};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use akort_ui_session::test_support;
#[doc(hidden)]
pub use akort_ui_session::{
    composer, mcp_servers, pr_summary, projects_cache, request_text, schedule_form,
};
pub use akort_ui_session::{favicon_cache, session};
pub(crate) use akort_ui_session::{mission_lookup, open_chats, project_index, providers};
pub(crate) use akort_ui_work::popout_state;

pub mod views;
#[cfg(test)]
mod window_tests;

pub use assets::AkortAssets;
pub use layout::{
    LayoutMode, LayoutRects, Rect, compute_layout, compute_layout_full, compute_layout_with_split,
};
pub use session::{
    AgentRouteView, DesktopSession, HandoffContextMode, HandoffTiming, PanelTab, SettingsAnchor,
    SettingsPage, StagedHandoff, ToastItem, ToastKind, ToastUndoAction, VIEW_STEMS, WindowKey,
};
pub use text_input::{TextInput, TextInputConfig, TextInputEvent};
pub use views::shell::RootView;
