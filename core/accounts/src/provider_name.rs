// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;

/// Akort's own name (a harness key) for a provider as any program spells it; an unknown name stays, trimmed, and a blank one is `None`.
pub fn provider_name(raw: &str) -> Option<Cow<'_, str>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let known = match lower.as_str() {
        "anthropic" => "claude",
        "openai" => "codex",
        "cursor" => "cursor",
        "grok" => "grok",
        "kiro" => "kiro",
        "pi" => "pi",
        "muse-code" | "muse_code" | "musecode" => "muse-code",
        "local-v1" | "local_v1" | "localv1" | "ollama" | "vllm" => "local-v1",
        _ if lower.starts_with("antigravity") => "antigravity",
        _ if lower.starts_with("opencode") => "opencode",
        _ if lower.starts_with("claude") => "claude",
        _ if lower.starts_with("codex") => "codex",
        _ => return Some(Cow::Borrowed(trimmed)),
    };
    Some(Cow::Borrowed(known))
}

#[cfg(test)]
mod tests {
    use super::provider_name;

    #[test]
    fn provider_name_maps_known_provider_aliases() {
        for (name, spellings) in [
            (
                "claude",
                &[
                    "claude",
                    "claudeAgent",
                    "claude-agent",
                    "claude_agent",
                    "claude-code",
                    "claude_code",
                    "claudeCliproxy",
                    "claude-cliproxy",
                    "claude_cliproxy",
                    "anthropic",
                    " Claude ",
                ][..],
            ),
            (
                "codex",
                &["codex", "codex_2", "codex-2", "codex2", "openai"],
            ),
            (
                "antigravity",
                &[
                    "antigravity",
                    "antigravity-acp",
                    "antigravity_acp",
                    "antigravityCliproxy",
                ],
            ),
            (
                "opencode",
                &["opencode", "opencode-serve", "opencode_infinite_deepseek"],
            ),
            ("cursor", &["cursor"]),
            ("grok", &["grok"]),
            ("kiro", &["kiro"]),
            ("pi", &["pi"]),
            ("muse-code", &["muse-code", "muse_code", "musecode"]),
            (
                "local-v1",
                &["local-v1", "local_v1", "localv1", "ollama", "vllm"],
            ),
            ("custom-acp", &["custom-acp", " custom-acp "]),
            ("Custom-ACP", &["Custom-ACP"]),
        ] {
            for raw in spellings {
                assert_eq!(provider_name(raw).as_deref(), Some(name), "{raw}");
            }
        }
        for blank in ["", "   "] {
            assert_eq!(provider_name(blank), None);
        }
    }
}
