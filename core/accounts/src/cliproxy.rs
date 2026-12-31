// SPDX-License-Identifier: AGPL-3.0-only

/// Whether agents of `provider` (`account_sources.provider`) can run on a CLIProxy account; only Claude's can.
pub fn runs_through_cliproxy(provider: &str) -> bool {
    provider == "claude"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_claude_runs_through_a_cliproxy() {
        assert!(runs_through_cliproxy("claude"));
        for provider in ["codex", "opencode", "antigravity", "local_v1", "Claude", ""] {
            assert!(!runs_through_cliproxy(provider), "{provider}");
        }
    }
}
