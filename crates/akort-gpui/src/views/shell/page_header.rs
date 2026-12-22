//! Title and exit of the full-width pages.

use crate::session::{DesktopSession, ManagementView};

/// Every page inside the Settings frame; its section nav shows which one is open.
const SETTINGS_TITLE: &str = "Settings";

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
    pub(super) fn for_session(session: &DesktopSession) -> Option<Self> {
        let has_thread = session.active_mission().is_some();
        if let Some(view) = session.visible_management() {
            return Some(Self {
                title: management_header_title(view),
                exit: management_exit_copy(view, has_thread).map(|(icon, label)| PageExit {
                    id: "chrome-back-mission",
                    icon,
                    label,
                }),
            });
        }
        session.settings_open.then(|| {
            let (icon, label) = page_exit_copy(has_thread);
            Self {
                title: SETTINGS_TITLE,
                exit: Some(PageExit {
                    id: "settings-close",
                    icon,
                    label,
                }),
            }
        })
    }
}

fn management_header_title(view: ManagementView) -> &'static str {
    match view {
        ManagementView::Home => "Home",
        ManagementView::Routing(_) | ManagementView::Environments(_) => SETTINGS_TITLE,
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
    use crate::session::{EnvTab, OnboardingStep, RoutingTab};

    #[test]
    fn every_page_in_the_settings_frame_is_titled_settings() {
        for view in [
            ManagementView::Routing(RoutingTab::Pools),
            ManagementView::Environments(EnvTab::Machines),
            ManagementView::Environments(EnvTab::Connect),
        ] {
            assert_eq!(management_header_title(view), SETTINGS_TITLE);
        }
        assert_eq!(SETTINGS_TITLE, "Settings");
        assert_eq!(management_header_title(ManagementView::Home), "Home");
    }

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
            management_exit_copy(ManagementView::Routing(RoutingTab::Registry), false),
            Some(("x", "Close"))
        );
        assert_eq!(management_exit_copy(ManagementView::Home, true), back);
        assert_eq!(management_exit_copy(ManagementView::Home, false), None);
    }
}
