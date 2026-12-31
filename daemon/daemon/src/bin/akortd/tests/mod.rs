use std::collections::BTreeMap;

use akort_daemon_harness::adapters::claude::McpBridge;
#[cfg(unix)]
use akort_daemon_harness::provider_wiring::AccountPort;
use akort_daemon_kernel::state::{AccountEndpoint, SecretRef};
use akort_daemon_mesh::coord_tunnel::{CoordConfig, WakePrivacy};
use akort_providers::pool::RuntimeAdapter;
#[cfg(unix)]
use akort_providers::registry::RuntimeTable;

use super::args::{
    COORD_URL_ENV, USAGE, WORKSPACES_ENV, forge_token_entry, route_endpoint_entry,
    validate_windows_state_dir_arg,
};
#[cfg(unix)]
use super::boot::probe_cgroup_delegation;
use super::boot::{
    boot_then_mode2, drain_boot_failure, egress_policy, join_lane_movers,
    wrap_adapters_with_agent_sockets,
};
#[cfg(unix)]
use super::listeners::{SocketFiles, bind_listeners};
use super::mcp_setup::load_or_create_mcp_hmac_key;
#[cfg(unix)]
use super::shims::{
    ShimReapSummary, check_shim_present, preserved_shim_ids, reap_orphan_shims_with,
    resolve_shim_binary, sweep_shims_on_operator_stop_with,
};
use super::update_runtime::{UpdateRuntime, rolled_back_relaunch};
use super::*;

mod args;
mod boot;
#[cfg(unix)]
mod installation;
mod listeners;
mod mcp;
#[cfg(unix)]
mod resources;
mod routes;
mod shims;
mod update_runtime;
mod wiring;

/// Absolute on every platform: Windows refuses a root-relative `/s` state dir.
#[cfg(windows)]
const S_DIR: &str = r"C:\s";
#[cfg(not(windows))]
const S_DIR: &str = "/s";
#[cfg(windows)]
const TMP_S_DIR: &str = r"C:\tmp\s";
#[cfg(not(windows))]
const TMP_S_DIR: &str = "/tmp/s";
#[cfg(windows)]
const CGROUP_DIR: &str = r"C:\cgroup\akort";
#[cfg(not(windows))]
const CGROUP_DIR: &str = "/sys/fs/cgroup/akort";

/// This test binary as the installed akortd; its fence holds no lock, so parallel tests share the folder.
fn test_install_path() -> Installed {
    installed_at(&std::env::current_exe().expect("test binary path"))
}

fn installed_at(path: &std::path::Path) -> Installed {
    use akort_daemon_updater::updater::activate::InstallFence;
    Installed {
        path: path.to_path_buf(),
        fence: InstallFence::for_binary(path).expect("a parent folder"),
    }
}

fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let vars: Vec<(String, OsString)> = vars
        .iter()
        .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
        .collect();
    move |name| {
        vars.iter()
            .find(|(var, _)| var == name)
            .map(|(_, value)| value.clone())
    }
}

fn no_env(_: &str) -> Option<OsString> {
    None
}

fn args(raw: &[&str]) -> impl Iterator<Item = String> {
    raw.iter()
        .map(|arg| (*arg).to_owned())
        .collect::<Vec<_>>()
        .into_iter()
}

fn providers_of(args: &Args) -> Arc<ProviderRegistry> {
    production(&provider_settings(args)).expect("provider registry")
}

/// A computer without memory groups, where launches run as they did before them.
fn no_memory_groups() -> Arc<Resources> {
    Resources::with(Err(akort_daemon_containment::resources::Unavailable {
        step: "test",
        detail: "a test without memory groups".to_owned(),
    }))
}

fn held_agent(account: &str) -> akort_daemon_kernel::state::AgentMeta {
    let mut meta = akort_daemon_kernel::state::AgentMeta {
        mission_id: "m".into(),
        turn_id: "t".into(),
        turn_generation: 1,
        ..Default::default()
    };
    meta.hold = Some(akort_daemon_kernel::state::AgentHold {
        reason: akort_daemon_kernel::state::HoldReason::Outage {
            account: account.to_owned(),
            class: akort_proto::v1::ErrorClass::TransientNetwork as i32,
            retry_after_until_ms: None,
            resets_at: None,
        },
        since_ms: 1,
    });
    meta
}

fn endpoint(url: &str) -> AccountEndpoint {
    AccountEndpoint {
        url: url.to_owned(),
        secret: None,
    }
}

fn coord_args(list: &[&str], url: Option<&str>) -> Result<Args, String> {
    let vars: Vec<(&str, &str)> = url.map(|url| (COORD_URL_ENV, url)).into_iter().collect();
    parse(args(list), env(&vars))
}

fn temp_state_dir(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "akortd-{label}-{}",
        &uuid::Uuid::now_v7().simple().to_string()[20..]
    ))
}
