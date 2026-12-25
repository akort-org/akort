//! Pop-out window identity and the view stems the capture harness accepts.

use gpui::AnyWindowHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PopoutSurface {
    Tree,
    Grid,
    Plan,
    Prs,
    Agent,
}

impl PopoutSurface {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tree => "Tree",
            Self::Grid => "Grid",
            Self::Plan => "Plan",
            Self::Prs => "PRs",
            Self::Agent => "Agent",
        }
    }
}

/// Immutable pop-out identity: a live match is focused, never duplicated.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowKey {
    pub mission_id: String,
    pub surface: PopoutSurface,
    pub target_id: String,
}

impl WindowKey {
    pub fn agent(mission_id: impl Into<String>, agent_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Agent,
            target_id: agent_id.into(),
        }
    }

    pub fn tree(mission_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Tree,
            target_id: "tree".to_owned(),
        }
    }

    pub fn grid(mission_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Grid,
            target_id: "grid".to_owned(),
        }
    }

    pub fn plan(mission_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Plan,
            target_id: "plan".to_owned(),
        }
    }

    pub fn prs(mission_id: impl Into<String>, pr_id: impl Into<String>) -> Self {
        Self {
            mission_id: mission_id.into(),
            surface: PopoutSurface::Prs,
            target_id: pr_id.into(),
        }
    }

    /// Stable, interest-ID-safe identity for per-window store subscriptions.
    pub fn interest_suffix(&self) -> String {
        let raw = format!(
            "{}-{}-{}",
            self.mission_id,
            self.surface.label(),
            self.target_id
        );
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect()
    }
}

/// Opening is reserved synchronously so repeat requests coalesce until the OS window exists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WindowSlot {
    Opening,
    Open(AnyWindowHandle),
}

/// Every view stem the capture harness accepts, matching board numbers without `-dark`.
pub const VIEW_STEMS: [&str; 73] = [
    "101-focused",
    "102-veteran",
    "103-grid",
    "104-plan",
    "105-pools",
    "106-matrix",
    "108-prs",
    "109-needs-you",
    "110-resources",
    "111-ownership",
    "112-contracts",
    "113-inbox",
    "114-landing",
    "115-change",
    "116-mcp",
    "117-machines",
    "118-launch",
    "122-command-center-4k",
    "123-findings",
    "124-registry",
    "125-route-picker",
    "126-role-routing",
    "127-connect",
    "128-usage",
    "129-command-palette",
    "130-agent-menu",
    "131-inline-agent-chat",
    "201-portrait",
    "imports",
    "w2-tree",
    "w2-new-thread-popover",
    "w2-context-handoff",
    "w2-account-popover",
    "w2-environments-3mode",
    "w2-portrait",
    "w2-4k",
    "w2-onboarding-connect",
    "w2-onboarding-connect-checking",
    "w2-onboarding-connect-copying",
    "w2-onboarding-connect-failed",
    "w2-onboarding-connect-none",
    "w2-onboarding-connect-add",
    "w2-onboarding-connect-add-held",
    "w2-onboarding-connect-signing-in",
    "w2-onboarding-connect-paste-code",
    "w2-onboarding-connect-returning",
    "w2-onboarding-connect-many",
    "w2-onboarding-connect-duplicate",
    "w2-onboarding-project",
    "w2-onboarding-stages",
    "w2-onboarding-launch",
    "w2-home",
    "w2-home-zero",
    "w2-thread-focus",
    "w2-settings",
    "w2-schedules",
    "w2-docs",
    "w2-inspector",
    "settings-accounts",
    "settings-provider",
    "settings-add-account",
    "settings-add-account-held",
    "settings-add-account-pending",
    "settings-add-account-paste-code",
    "settings-renew-paste-code",
    "settings-models",
    "settings-search",
    "settings-project",
    "settings-app",
    "settings-keyboard",
    "settings-tools",
    "settings-machines",
    "usage",
];
