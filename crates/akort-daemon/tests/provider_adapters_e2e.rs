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
