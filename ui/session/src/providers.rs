//! The providers that take accounts, and what they are called.

use akort_proto::ACCOUNT_PROVIDERS;

#[doc(hidden)]
pub fn normalize_account_harness(harness_key: &str) -> String {
    akort_client::account_provider(harness_key.trim()).to_owned()
}

#[doc(hidden)]
pub fn supported_provider(harness_key: &str) -> Option<&'static str> {
    let key = normalize_account_harness(harness_key);
    ACCOUNT_PROVIDERS
        .into_iter()
        .find(|provider| *provider == key)
}

/// Name of a supported provider the registry has no label for.
#[doc(hidden)]
pub fn provider_title(harness_key: &str) -> Option<&'static str> {
    Some(match supported_provider(harness_key)? {
        "claude" => "Claude",
        "codex" => "Codex",
        "antigravity" => "Antigravity",
        "opencode" => "OpenCode",
        "local_v1" => "Local endpoint",
        other => other,
    })
}
