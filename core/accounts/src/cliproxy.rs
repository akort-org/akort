// SPDX-License-Identifier: AGPL-3.0-only

/// Whether agents of `provider` (`account_sources.provider`) can run on a CLIProxy account; no provider can yet.
pub fn runs_through_cliproxy(_provider: &str) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_provider_runs_through_a_cliproxy_yet() {
        for provider in ["claude", "codex", "opencode", "antigravity", "local_v1", ""] {
            assert!(!runs_through_cliproxy(provider), "{provider}");
        }
    }
}
