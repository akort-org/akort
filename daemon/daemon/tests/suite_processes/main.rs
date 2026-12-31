#[path = "../common/mod.rs"]
mod common;

#[path = "../processes/mod.rs"]
mod processes;
#[path = "../provider_adapters_e2e/mod.rs"]
mod provider_adapters_e2e;
#[cfg(unix)]
#[path = "../real_daemon_e2e/mod.rs"]
mod real_daemon_e2e;
#[cfg(target_os = "linux")]
#[path = "../resources/mod.rs"]
mod resources;
#[cfg(target_os = "linux")]
#[path = "../speculative_pipelining/mod.rs"]
mod speculative_pipelining;
