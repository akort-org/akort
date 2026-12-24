//! Akort desktop in GPUI: tokens, brand, pure geometry and Tree math, the shared `DesktopSession` and the view seam.

pub use akort_client::v1;
pub use akort_ui_kit::{
    assets, brand, components, layout, perf, project_icon, project_palette, text_input, theme,
};
pub use akort_ui_session::{favicon_cache, session};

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
