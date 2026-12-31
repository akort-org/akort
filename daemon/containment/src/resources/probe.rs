//! The boot probe: one run of the real sequence in a throwaway slice decides whether memory limits work here.

use std::path::{Path, PathBuf};

use super::{Support, Unavailable};

#[cfg(target_os = "linux")]
mod host;
#[cfg(test)]
pub(super) mod tests;

pub const MIN_SYSTEMD: u32 = 254;
#[cfg(target_os = "linux")]
pub(super) const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// Absolute paths, found once at boot, and the folder the user manager listens in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tools {
    pub systemd_run: PathBuf,
    pub systemctl: PathBuf,
    pub sh: PathBuf,
    pub sed: PathBuf,
    pub grep: PathBuf,
    pub mkdir: PathBuf,
    pub cat: PathBuf,
    pub sleep: PathBuf,
    pub runtime_dir: PathBuf,
}

/// At most 5 s, blocking. A failure is logged as `resource_probe_failed`.
pub(super) fn run(state_dir: &Path, cgroup_delegated: bool) -> Result<Support, Unavailable> {
    let result = if cgroup_delegated {
        Err(Unavailable {
            step: "delegation",
            detail: "--cgroup-delegated is in use".to_owned(),
        })
    } else {
        on_this_platform(state_dir)
    };
    if let Err(unavailable) = &result {
        tracing::warn!(
            code = "resource_probe_failed",
            step = unavailable.step,
            detail = %unavailable.detail,
            "project memory limits are not available"
        );
    }
    result
}

#[cfg(target_os = "linux")]
use host::run as on_this_platform;

#[cfg(not(target_os = "linux"))]
fn on_this_platform(_state_dir: &Path) -> Result<Support, Unavailable> {
    Err(Unavailable {
        step: "platform",
        detail: format!(
            "it needs Linux with systemd, this is {}",
            std::env::consts::OS
        ),
    })
}

/// What all projects share: RAM without max(4 GiB, an eighth of it).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn pool_bytes(ram: u64) -> u64 {
    ram.saturating_sub((4 << 30).max(ram / 8))
}

/// `MemTotal` of `/proc/meminfo` in bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_ram(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

/// The major version from `systemd 254 (254.5-1-arch)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_systemd_version(output: &str) -> Option<u32> {
    let version = output.strip_prefix("systemd ")?;
    let digits = version
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(version.len());
    version[..digits].parse().ok()
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn check_systemd_version(output: &str) -> Result<(), String> {
    match parse_systemd_version(output) {
        Some(version) if version >= MIN_SYSTEMD => Ok(()),
        Some(version) => Err(format!(
            "systemd {version} is too old, it needs {MIN_SYSTEMD}"
        )),
        None => Err(format!(
            "no version in {:?}",
            output.lines().next().unwrap_or_default()
        )),
    }
}

/// The path goes into a shell script unquoted.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_script_safe(path: &Path) -> bool {
    path.is_absolute()
        && path.to_str().is_some_and(|path| {
            path.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/._+-".contains(&b))
        })
}
