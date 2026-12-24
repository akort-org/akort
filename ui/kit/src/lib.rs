//! Shared GPUI theme, assets, layout and primitive components.

pub(crate) use akort_proto::v1;

pub mod assets;
pub mod brand;
pub mod components;
#[doc(hidden)]
pub mod dot_grid;
pub mod form;
#[doc(hidden)]
pub mod format;
#[doc(hidden)]
pub mod images;
pub mod layout;
pub mod perf;
pub mod project_icon;
pub mod project_palette;
#[doc(hidden)]
pub mod repaint;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod scale_counters;
#[doc(hidden)]
pub mod scan_slot;
#[doc(hidden)]
pub mod shortcuts;
#[doc(hidden)]
pub mod surface;
pub mod text_input;
pub mod theme;
