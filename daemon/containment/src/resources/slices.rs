//! Slice and scope names, and the only code that calls `systemctl` or reads `/sys/fs/cgroup` for them.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};
use uuid::Uuid;

#[cfg(target_os = "linux")]
pub(super) mod systemd;
#[cfg(target_os = "linux")]
pub use systemd::SystemdSlices;
#[cfg(test)]
mod tests;

/// The first 12 hex digits of SHA-256.
fn short(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes)[..6])
}

/// Every unit name of one state folder. systemd reads each dash in a slice name as one level of nesting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Names {
    base: String,
}

impl Names {
    /// `state_dir` must be canonical, so every way to write one folder gives the same names.
    pub fn new(state_dir: &Path) -> Self {
        Self {
            base: format!("akort{}", short(state_dir.as_os_str().as_encoded_bytes())),
        }
    }

    /// Names of a tree of its own beside [`Self::root`], for the boot probe.
    #[cfg(target_os = "linux")]
    pub(super) fn for_probe(&self, run: Uuid) -> Self {
        Self {
            base: format!("{}probe{}", self.base, run.simple()),
        }
    }

    /// Every scope of this state folder starts with it.
    pub fn prefix(&self) -> String {
        format!("{}-", self.base)
    }

    /// The slice above all others; it has no limit.
    pub fn root(&self) -> String {
        format!("{}.slice", self.base)
    }

    /// The slice of a project with a limit.
    pub fn own(&self, project_id: &str) -> String {
        format!("{}-p{}.slice", self.base, short(project_id.as_bytes()))
    }

    /// The slice above all projects without a limit.
    pub fn shared(&self) -> String {
        format!("{}-shared.slice", self.base)
    }

    /// The slice of a project without a limit.
    pub fn shared_child(&self, project_id: &str) -> String {
        format!(
            "{}-shared-p{}.slice",
            self.base,
            short(project_id.as_bytes())
        )
    }

    /// `launch` must be new for every permit.
    pub fn session(&self, agent_id: &str, launch: Uuid) -> String {
        format!(
            "{}-a{}-{}.scope",
            self.base,
            short(agent_id.as_bytes()),
            launch.simple()
        )
    }

    pub fn verify(&self, attempt: Uuid, generation: u64, index: u32) -> String {
        format!("{}{generation}-{index}.scope", self.verify_prefix(attempt))
    }

    /// Shared by all generations of an attempt.
    pub fn verify_prefix(&self, attempt: Uuid) -> String {
        format!("{}-v{}-", self.base, attempt.simple())
    }

    /// A unit name of this state folder: one path component below our own root slice, or that slice itself.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn check(&self, unit: &str) -> io::Result<()> {
        let ours = unit == self.root()
            || unit
                .strip_prefix(&self.base)
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|rest| {
                    rest.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
                });
        if ours {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{unit:?} is not below {}", self.root()),
            ))
        }
    }

    /// The slice's folder relative to the user manager's group.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn slice_path(&self, slice: &str) -> io::Result<PathBuf> {
        self.check(slice)?;
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{slice:?} is not a slice name"),
            )
        };
        let stem = slice.strip_suffix(".slice").ok_or_else(invalid)?;
        let mut path = PathBuf::new();
        let mut name = String::new();
        for part in stem.split('-') {
            if part.is_empty() || part.contains('.') {
                return Err(invalid());
            }
            if !name.is_empty() {
                name.push('-');
            }
            name.push_str(part);
            path.push(format!("{name}.slice"));
        }
        Ok(path)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SliceUsage {
    pub current: u64,
    /// `None`: no limit.
    pub max: Option<u64>,
    pub high: Option<u64>,
    /// Kills in the slice and everything below it, by any out-of-memory killer.
    pub oom_kill: u64,
}

/// The slices and scopes of one state folder. Every call blocks, `set` and `end_scope` for seconds in the worst
/// case: async callers clone the `Arc<dyn SliceFs>` into `tokio::task::spawn_blocking`.
/// A name that is not below our own root slice is an `InvalidInput` error, and nothing is touched.
pub trait SliceFs: Send + Sync + 'static {
    /// `None`: the slice does not exist.
    fn read(&self, slice: &str) -> io::Result<Option<SliceUsage>>;
    /// Starts the slice if needed, sets both values (`None`: no limit) and reads both back; a difference beyond
    /// rounding down to whole pages is an error. A limit below one page is refused.
    fn set(&self, slice: &str, max: Option<u64>, high: Option<u64>) -> io::Result<()>;
    /// Whether any process runs in or below the slice; `false` if it does not exist.
    fn populated(&self, slice: &str) -> io::Result<bool>;
    /// The folders of all scopes whose name starts with `prefix`, across all our slices.
    fn scopes_with_prefix(&self, prefix: &str) -> io::Result<Vec<PathBuf>>;
    /// `cgroup.kill`, then waits until the scope is gone. `false`: still there after `limit`.
    fn end_scope(&self, unit: &str, limit: Duration) -> io::Result<bool>;
}

/// What the kernel keeps of a limit of `bytes`: whole pages, rounded down.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn page_floor(bytes: u64, page: u64) -> u64 {
    bytes - bytes % page
}

/// `memory.max` or `memory.high`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_limit(text: &str) -> io::Result<Option<u64>> {
    match text.trim() {
        "max" => Ok(None),
        value => parse_number(value).map(Some),
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_number(text: &str) -> io::Result<u64> {
    text.trim().parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{text:?} is not a number"),
        )
    })
}

/// One `key value` line of `memory.events` or `cgroup.events`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn parse_event(text: &str, key: &str) -> io::Result<u64> {
    let value = text
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("no {key} line")))?;
    parse_number(value)
}
