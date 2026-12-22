//! Title and exit of the full-width pages.

use crate::session::{DesktopSession, ManagementView};

pub(super) struct PageExit {
    pub(super) id: &'static str,
    pub(super) icon: &'static str,
    pub(super) label: &'static str,
}

/// Title and single exit of a full-width page; Home is the root page, so it has no exit.
pub(super) struct PageHeader {
    pub(super) title: &'static str,
    pub(super) exit: Option<PageExit>,
}

impl PageHeader {
    pub(super) fn for_session(session: &DesktopSession) -> Option<Self> {
        let has_thread = session.active_mission().is_some();
        match session.visible_management() {
            Some(ManagementView::Home) => Some(Self {
                title: "Home",
                exit: None,
            }),
            Some(view) => {
                let (icon, label) = management_exit_button_copy(view, has_thread);
                Some(Self {
                    title: management_header_title(view),
                    exit: Some(PageExit {
                        id: "chrome-back-mission",
                        icon,
                        label,
                    }),
                })
            }
            None if session.settings_open => {
                let (icon, label) = page_exit_copy(has_thread);
                Some(Self {
                    title: "Settings",
                    exit: Some(PageExit {
                        id: "settings-close",
                        icon,
                        label,
                    }),
                })
            }
            None => None,
        }
    }
}

fn management_header_title(view: ManagementView) -> &'static str {
    match view {
        ManagementView::Home => "Home",
        ManagementView::Routing(_) => "Routing & Accounts",
        ManagementView::Environments(_) => "Environments",
        ManagementView::Onboarding(_) => "Onboarding",
        ManagementView::Docs => "Docs",
        ManagementView::Schedules => "Schedules",
    }
}

fn page_exit_copy(has_active_thread: bool) -> (&'static str, &'static str) {
    if has_active_thread {
        ("arrow-left", "Back to thread")
    } else {
        ("x", "Close")
    }
}

fn management_exit_button_copy(
    mgmt: ManagementView,
    has_active_thread: bool,
) -> (&'static str, &'static str) {
    if !has_active_thread && matches!(mgmt, ManagementView::Onboarding(_)) {
        ("x", "Skip setup")
    } else {
        page_exit_copy(has_active_thread)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{OnboardingStep, RoutingTab};

    #[test]
    fn management_exit_button_copy_matches_context() {
        assert_eq!(
            management_exit_button_copy(ManagementView::Onboarding(OnboardingStep::Connect), true),
            ("arrow-left", "Back to thread")
        );
        assert_eq!(
            management_exit_button_copy(ManagementView::Onboarding(OnboardingStep::Connect), false),
            ("x", "Skip setup")
        );
        assert_eq!(
            management_exit_button_copy(ManagementView::Routing(RoutingTab::Registry), false),
            ("x", "Close")
        );
    }
}
