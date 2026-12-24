//! View seam: each surface renders inside `Entity<DesktopSession>::update`, so `cx.listener` mutates the shared session directly.

pub mod agent_chat;
pub(crate) mod chat_view;
pub mod coordinator;
pub mod details;
pub mod docs;
pub mod environments;
pub mod grid;
pub mod home;
pub mod import_wizard;
pub mod needs_you;
pub mod onboarding;
pub mod overlays;
pub mod plan;
pub mod popout;
pub mod project_settings;
pub mod prs;
pub mod routing;
pub mod schedules;
pub mod settings;
pub mod shell;
pub mod sidebar;
pub mod tree;

pub use crate::surface::{local, placed, placeholder, toolbar};
pub use crate::{repaint, shortcuts};
pub use akort_ui_design::design_inspector;
