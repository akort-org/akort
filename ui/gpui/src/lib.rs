//! Akort desktop in GPUI: tokens, brand, pure geometry and Tree math, the shared `DesktopSession` and the view seam.

pub use akort_client::v1;
pub use akort_ui_kit::assets::AkortAssets;
pub use akort_ui_kit::{
    components, layout, perf, project_icon, project_palette, text_input, theme,
};
pub use akort_ui_session::{favicon_cache, session};

pub mod views;
#[cfg(test)]
mod window_tests;

pub use session::WindowKey;
pub use text_input::{TextInput, TextInputConfig, TextInputEvent};
pub use views::shell::RootView;
