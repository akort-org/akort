//! Akort desktop in GPUI: tokens, brand, pure geometry and Tree math, the shared `DesktopSession` and the view seam.

pub use akort_client::v1;

pub mod assets;
pub mod brand;
pub mod components;
pub mod favicon_cache;
pub mod layout;
pub mod perf;
pub mod project_icon;
pub mod project_palette;
pub mod session;
pub mod text_input;
pub mod theme;
pub mod views;

pub use assets::AkortAssets;
pub use layout::{
    LayoutMode, LayoutRects, Rect, compute_layout, compute_layout_full, compute_layout_with_split,
};
pub use session::{
    AgentRouteView, CoordinationAccountState, DesktopSession, HandoffContextMode, HandoffTiming,
    PanelTab, RemoteConnectMode, SettingsTab, StagedHandoff, ToastItem, ToastKind, ToastUndoAction,
    VIEW_STEMS, WindowKey,
};
pub use text_input::{TextInput, TextInputConfig, TextInputEvent};
pub use views::shell::RootView;
