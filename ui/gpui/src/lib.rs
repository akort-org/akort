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
pub(crate) use akort_ui_kit::{dot_grid, form, format, images, scan_slot, surface};

#[doc(hidden)]
pub mod composer;
pub mod favicon_cache;
#[doc(hidden)]
pub mod mcp_servers;
pub(crate) mod mission_lookup;
pub(crate) mod open_chats;
pub(crate) mod popout_state;
#[doc(hidden)]
pub mod pr_summary;
pub(crate) mod project_index;
#[doc(hidden)]
pub mod projects_cache;
pub(crate) mod providers;
#[doc(hidden)]
pub mod request_text;
#[doc(hidden)]
pub mod schedule_form;
pub mod session;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_support;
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
