//! View seam: each surface renders inside `Entity<DesktopSession>::update`, so `cx.listener` mutates the shared session directly.

pub mod home;
pub mod overlays;
pub mod popout;
pub mod shell;
pub mod sidebar;

pub use crate::surface::{local, placed, placeholder, toolbar};
pub use crate::{repaint, shortcuts};
pub(crate) use akort_ui_chat::chat_view;
pub use akort_ui_chat::{agent_chat, coordinator};
pub use akort_ui_design::design_inspector;
pub use akort_ui_docs::docs;
pub use akort_ui_onboarding::{import_wizard, onboarding};
pub use akort_ui_plan::{details, plan};
pub use akort_ui_settings::{environments, project_settings, routing, settings};
pub use akort_ui_work::{grid, needs_you, prs, schedules, tree};
