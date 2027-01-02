//! What a program outside the sandbox gets of akortd's own environment.

use std::ffi::OsString;

/// Variables of Akort itself, and those that choose an account, for every provider: one CLI may read another's.
const KEPT_BACK: [&str; 10] = [
    "AKORT_",
    "AGY_",
    "ANTHROPIC_",
    "ANTIGRAVITY_",
    "CLAUDE",
    "CODEX_",
    "GEMINI_",
    "GOOGLE_",
    "OPENAI_",
    "OPENCODE_",
];

/// Whether a program outside the sandbox gets akortd's variable of this name.
pub fn reaches_programs(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    !KEPT_BACK.iter().any(|prefix| name.starts_with(prefix))
}

/// akortd's environment without Akort's own variables and those that choose an account, each as the system gave it.
/// What a launch sets for its account goes on top.
pub fn without_accounts() -> impl Iterator<Item = (OsString, OsString)> {
    std::env::vars_os().filter(|(name, _)| reaches_programs(&name.to_string_lossy()))
}

#[cfg(test)]
mod tests {
    use super::reaches_programs;

    #[test]
    fn a_program_gets_no_variable_that_chooses_an_account() {
        for name in [
            "HOME",
            "PATH",
            "GIT_AUTHOR_NAME",
            "SSH_AUTH_SOCK",
            "AKORTISH",
            "GOOGLER",
        ] {
            assert!(reaches_programs(name), "{name}");
        }
        for name in [
            "AKORT_SESSION_TOKEN",
            "AGY_API_KEY",
            "ANTIGRAVITY_HOME",
            "ANTHROPIC_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "CODEX_API_KEY",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "OPENCODE_CONFIG_CONTENT",
            "openai_api_key",
        ] {
            assert!(!reaches_programs(name), "{name}");
        }
    }
}
