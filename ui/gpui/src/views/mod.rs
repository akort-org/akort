//! View seam: each surface renders inside `Entity<DesktopSession>::update`, so `cx.listener` mutates the shared session directly.

pub mod agent_chat;
pub(crate) mod chat_view;
pub mod coordinator;
pub mod docs;
pub mod home;
pub mod import_wizard;
pub mod onboarding;
pub mod overlays;
pub mod popout;
pub mod shell;
pub mod sidebar;

pub use crate::surface::{local, placed, placeholder, toolbar};
pub use crate::{repaint, shortcuts};
pub use akort_ui_design::design_inspector;
pub use akort_ui_plan::{details, plan};
pub use akort_ui_settings::{environments, project_settings, routing, settings};
pub use akort_ui_work::{grid, needs_you, prs, schedules, tree};
