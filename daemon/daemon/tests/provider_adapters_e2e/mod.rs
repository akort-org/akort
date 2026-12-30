//! End-to-end provider runtime adapter suites; each lane owns one submodule file.

#[cfg(target_os = "linux")]
mod acp;
#[cfg(target_os = "linux")]
mod claude;
#[cfg(target_os = "linux")]
mod codex;
mod local_v1;
mod opencode;
#[cfg(target_os = "linux")]
mod unsupported_binding;

/// What the installed provider's catalog entry says about `low_memory`.
fn low_memory_support(harness_key: &str) -> akort_proto::v1::CapabilitySupport {
    let index = akort_daemon_mission::harness::CAPABILITY_KEYS
        .iter()
        .position(|key| *key == "low_memory")
        .expect("low_memory capability");
    let port = akort_daemon_harness::test_support::account_port();
    let entry = port.catalog().by_harness(harness_key);
    entry.expect("installed provider").meta.turn_support[index]
}
