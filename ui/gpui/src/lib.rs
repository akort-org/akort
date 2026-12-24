//! Akort desktop in GPUI: tokens, brand, pure geometry and Tree math, the shared `DesktopSession` and the view seam.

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
pub mod perf;
pub mod project_icon;
pub mod project_palette;
pub mod repaint;
#[cfg(test)]
pub(crate) mod scale_counters;
pub(crate) mod scan_slot;
pub mod session;
pub mod shortcuts;
pub(crate) mod surface;
pub mod text_input;
pub mod theme;
pub mod views;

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
