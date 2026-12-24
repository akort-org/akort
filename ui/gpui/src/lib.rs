//! Akort desktop in GPUI: tokens, brand, pure geometry and Tree math, the shared `DesktopSession` and the view seam.

// Until the crates are cut, nothing outside this one uses what `test-support` exposes.
#![cfg_attr(
    all(feature = "test-support", not(test)),
    allow(dead_code, unused_imports)
)]

pub use akort_client::v1;

pub mod assets;
pub mod brand;
pub mod components;
#[doc(hidden)]
pub mod composer;
pub(crate) mod dot_grid;
pub mod favicon_cache;
pub(crate) mod form;
pub(crate) mod format;
pub(crate) mod images;
pub mod layout;
#[doc(hidden)]
pub mod mcp_servers;
pub(crate) mod mission_lookup;
pub(crate) mod open_chats;
pub mod perf;
pub(crate) mod popout_state;
#[doc(hidden)]
pub mod pr_summary;
pub mod project_icon;
pub(crate) mod project_index;
pub mod project_palette;
#[doc(hidden)]
pub mod projects_cache;
pub(crate) mod providers;
pub mod repaint;
#[doc(hidden)]
pub mod request_text;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod scale_counters;
pub(crate) mod scan_slot;
#[doc(hidden)]
pub mod schedule_form;
pub mod session;
pub mod shortcuts;
pub(crate) mod surface;
#[cfg(any(test, feature = "test-support"))]
pub(crate) mod test_support;
pub mod text_input;
pub mod theme;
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
