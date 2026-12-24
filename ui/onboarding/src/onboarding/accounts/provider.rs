//! How a provider looks and reads in Step 01, in the fixed order of its rows.

use akort_ui_kit::theme::Token;
use akort_ui_session::providers::provider_title;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Provider {
    Claude,
    Codex,
    Antigravity,
    OpenCode,
    LocalEndpoint,
    /// A key this build does not know, from a newer host.
    Other,
}

/// Fill, edge and text of the two-letter mark.
pub(super) struct Mark {
    pub(super) letters: &'static str,
    pub(super) fill: Token,
    pub(super) edge: Token,
    pub(super) text: Token,
}

impl Provider {
    pub(super) fn of(key: &str) -> Self {
        match akort_client::account_provider(key.trim()) {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "antigravity" => Self::Antigravity,
            "opencode" => Self::OpenCode,
            "local_v1" => Self::LocalEndpoint,
            _ => Self::Other,
        }
    }

    pub(super) const fn key(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::OpenCode => "opencode",
            Self::LocalEndpoint => "local_v1",
            Self::Other => "other",
        }
    }

    pub(super) fn label(self) -> &'static str {
        provider_title(self.key()).unwrap_or("Other account")
    }

    /// What a person pays for to use it.
    pub(super) const fn subscription(self) -> &'static str {
        match self {
            Self::Claude => "Claude subscription",
            Self::Codex => "ChatGPT subscription",
            _ => "Subscription",
        }
    }

    pub(super) const fn mark(self) -> Mark {
        let (letters, fill, edge, text) = match self {
            Self::Claude => ("Cl", 0x2E2311, 0x4D3A1B, 0xFCD34D),
            Self::Codex => ("Cx", 0x11342C, 0x1D5245, 0x6EE7B7),
            Self::Antigravity => ("Ag", 0x271F3F, 0x3D2F60, 0xA78BFA),
            Self::OpenCode => ("Oc", 0x162B4D, 0x4B7BF5, 0x93C5FD),
            Self::LocalEndpoint => ("Lo", 0x1E222D, 0x32394B, 0xD5D9E4),
            Self::Other => ("··", 0x1E222D, 0x32394B, 0xD5D9E4),
        };
        Mark {
            letters,
            fill: Token(fill),
            edge: Token(edge),
            text: Token(text),
        }
    }
}
