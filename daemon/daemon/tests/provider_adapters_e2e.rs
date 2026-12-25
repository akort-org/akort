//! End-to-end provider runtime adapter suites; each lane owns one submodule file.

#[cfg(target_os = "linux")]
#[path = "provider_adapters_e2e/acp.rs"]
mod acp;
#[cfg(target_os = "linux")]
#[path = "provider_adapters_e2e/claude.rs"]
mod claude;
#[cfg(target_os = "linux")]
#[path = "provider_adapters_e2e/codex.rs"]
mod codex;
#[path = "provider_adapters_e2e/local_v1.rs"]
mod local_v1;
#[path = "provider_adapters_e2e/opencode.rs"]
mod opencode;

/// What the installed provider's catalog entry says about `low_memory`.
fn low_memory_support(harness_key: &str) -> akort_daemon::v1::CapabilitySupport {
    let index = akort_daemon::harness::CAPABILITY_KEYS
        .iter()
        .position(|key| *key == "low_memory")
        .expect("low_memory capability");
    let port = akort_daemon::harness::providers::account_port();
    let entry = port.catalog().by_harness(harness_key);
    entry.expect("installed provider").meta.turn_support[index]
}
