//! End-to-end provider runtime adapter suites; each lane owns one submodule file.

#[cfg(unix)]
#[path = "provider_adapters_e2e/acp.rs"]
mod acp;
#[cfg(unix)]
#[path = "provider_adapters_e2e/claude.rs"]
mod claude;
#[cfg(unix)]
#[path = "provider_adapters_e2e/codex.rs"]
mod codex;
#[path = "provider_adapters_e2e/local_v1.rs"]
mod local_v1;
#[cfg(unix)]
#[path = "provider_adapters_e2e/opencode.rs"]
mod opencode;
