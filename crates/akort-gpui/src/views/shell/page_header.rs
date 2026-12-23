//! Title and exit of the full-width pages outside Settings.

use crate::session::{DesktopSession, ManagementView};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageExit {
    pub(super) id: &'static str,
    pub(super) icon: &'static str,
    pub(super) label: &'static str,
}

/// Title and single exit of a full-width page; Home without a thread is the root and has no exit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageHeader {
    pub(super) title: &'static str,
    pub(super) exit: Option<PageExit>,
}

impl PageHeader {
    /// `None` for Settings, which has its own header, and while a thread is on screen.
    pub(super) fn for_session(session: &DesktopSession) -> Option<Self> {
        let has_thread = session.active_mission().is_some();
        let view = session.visible_management()?;
        Some(Self {
            title: view.label(),
            exit: management_exit_copy(view, has_thread).map(|(icon, label)| PageExit {
                id: "chrome-back-mission",
                icon,
                label,
            }),
        })
    }
}

fn page_exit_copy(has_active_thread: bool) -> (&'static str, &'static str) {
    if has_active_thread {
        ("arrow-left", "Back to thread")
    } else {
        ("x", "Close")
    }
}

fn management_exit_copy(
    view: ManagementView,
    has_active_thread: bool,
) -> Option<(&'static str, &'static str)> {
    match view {
        ManagementView::Home if !has_active_thread => None,
        ManagementView::Onboarding(_) if !has_active_thread => Some(("x", "Skip setup")),
        _ => Some(page_exit_copy(has_active_thread)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::OnboardingStep;

    #[test]
    fn management_exit_copy_matches_context() {
        let onboarding = ManagementView::Onboarding(OnboardingStep::Connect);
        let back = Some(("arrow-left", "Back to thread"));
        assert_eq!(management_exit_copy(onboarding, true), back);
        assert_eq!(
            management_exit_copy(onboarding, false),
            Some(("x", "Skip setup"))
        );
        assert_eq!(
            management_exit_copy(ManagementView::Usage, false),
            Some(("x", "Close"))
        );
        assert_eq!(management_exit_copy(ManagementView::Home, true), back);
        assert_eq!(management_exit_copy(ManagementView::Home, false), None);
    }
}
