#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use rand::RngCore;

pub mod client;

pub use proto::{ClientFrame, ShimFrame, ct_eq_token};

pub const PROTOCOL_VERSION: u32 = 2;
pub const SHIMS_DIR: &str = "shims";
pub const BINARY_NAME: &str = "akort-shim";
/// The `StdinError` reason of a frame the shim refused without writing any of it.
pub const STDIN_CLOSED: &str = "stdin closed";
pub const ENV_SHIM_BIN: &str = "AKORT_SHIM_BIN";
pub const DEFAULT_ORPHAN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const DEFAULT_RING_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_FRAME: usize = 2 * 1024 * 1024;
// macOS `sockaddr_un.sun_path` is 104 bytes including the trailing NUL.
pub const MAX_SUN_PATH_BYTES: usize = 103;

const SHIM_URI_PREFIX: &str = "akort-shim:";
const SHIM_ID_HEX_LEN: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum ShimError {
    #[error("invalid shim id: {0}")]
    InvalidShimId(String),
    #[error("invalid shim uri: {0}")]
    InvalidShimUri(String),
    #[error("socket path exceeds {MAX_SUN_PATH_BYTES} bytes ({len} bytes): {path:?}")]
    SocketPathTooLong { path: PathBuf, len: usize },
    #[error("invalid stdio mode: {0}")]
    InvalidStdioMode(String),
    #[error("frame exceeds maximum size of {MAX_FRAME} bytes ({len} bytes)")]
    FrameTooLarge { len: usize },
    #[error("unknown frame tag: 0x{0:02x}")]
    UnknownFrameTag(u8),
    #[error("malformed frame: {0}")]
    MalformedFrame(String),
    #[error("unexpected frame: {0}")]
    UnexpectedFrame(String),
    #[error("shim refused attach: {0}")]
    Refused(String),
    #[error("shim connection closed unexpectedly")]
    UnexpectedEof,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShimId(String);

impl ShimId {
    pub fn new() -> Self {
        let mut bytes = [0u8; SHIM_ID_HEX_LEN / 2];
        rand::rng().fill_bytes(&mut bytes);
        Self(hex::encode(bytes))
    }

    pub fn parse(input: &str) -> Result<Self, ShimError> {
        if input.len() != SHIM_ID_HEX_LEN
            || !input
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(ShimError::InvalidShimId(input.to_string()));
        }
        Ok(Self(input.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ShimId {
    fn default() -> Self {
        Self::new()
    }
}

impl AsRef<str> for ShimId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for ShimId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ShimId {
    type Err = ShimError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

pub fn shim_uri(id: &ShimId) -> String {
    format!("{SHIM_URI_PREFIX}{}", id.as_str())
}

pub fn parse_shim_uri(uri: &str) -> Result<ShimId, ShimError> {
    let Some(rest) = uri.strip_prefix(SHIM_URI_PREFIX) else {
        return Err(ShimError::InvalidShimUri(uri.to_string()));
    };
    ShimId::parse(rest).map_err(|_| ShimError::InvalidShimUri(uri.to_string()))
}

pub fn socket_path(state_dir: &Path, id: &ShimId) -> Result<PathBuf, ShimError> {
    let path = state_dir
        .join(SHIMS_DIR)
        .join(format!("{}.sock", id.as_str()));
    let len = path.as_os_str().as_encoded_bytes().len();
    if len > MAX_SUN_PATH_BYTES {
        return Err(ShimError::SocketPathTooLong { path, len });
    }
    Ok(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StdioMode {
    Pipe,
    Inherit,
}

impl StdioMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pipe => "pipe",
            Self::Inherit => "inherit",
        }
    }
}

impl fmt::Display for StdioMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StdioMode {
    type Err = ShimError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pipe" => Ok(Self::Pipe),
            "inherit" => Ok(Self::Inherit),
            other => Err(ShimError::InvalidStdioMode(other.to_string())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShimCommand {
    pub binary: PathBuf,
    pub socket: PathBuf,
    pub bind_token: String,
    pub label: String,
    pub stdio: StdioMode,
    pub orphan_timeout: Option<Duration>,
    pub ring_bytes: usize,
    pub stderr_log: Option<PathBuf>,
}

impl ShimCommand {
    pub fn argv(&self) -> Vec<OsString> {
        let mut argv = Vec::with_capacity(17);
        argv.push(self.binary.as_os_str().to_os_string());
        argv.push(OsString::from("run"));
        argv.push(OsString::from("--socket"));
        argv.push(self.socket.as_os_str().to_os_string());
        argv.push(OsString::from("--bind-token"));
        argv.push(OsString::from(&self.bind_token));
        argv.push(OsString::from("--label"));
        argv.push(OsString::from(&self.label));
        argv.push(OsString::from("--stdio"));
        argv.push(OsString::from(self.stdio.as_str()));
        if let Some(timeout) = self.orphan_timeout {
            argv.push(OsString::from("--orphan-timeout-secs"));
            argv.push(OsString::from(timeout.as_secs().to_string()));
        }
        argv.push(OsString::from("--ring-bytes"));
        argv.push(OsString::from(self.ring_bytes.to_string()));
        if let Some(stderr_log) = &self.stderr_log {
            argv.push(OsString::from("--stderr-log"));
            argv.push(stderr_log.as_os_str().to_os_string());
        }
        argv.push(OsString::from("--"));
        argv
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamKind {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SignalKind {
    Term,
    Int,
    Kill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ExitStatusInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusInfo {
    pub version: u32,
    pub mode: StdioMode,
    pub shim_pid: u32,
    pub child_pid: Option<u32>,
    pub child_alive: bool,
    pub attached: bool,
    pub bind_token: String,
    pub label: String,
    pub exited: Option<ExitStatusInfo>,
}

impl From<StatusInfo> for ShimFrame {
    fn from(info: StatusInfo) -> Self {
        Self::Status {
            version: info.version,
            mode: info.mode,
            shim_pid: info.shim_pid,
            child_pid: info.child_pid,
            child_alive: info.child_alive,
            attached: info.attached,
            bind_token: info.bind_token,
            label: info.label,
            exited: info.exited,
        }
    }
}

/// Input that will never be written; with [`STDIN_CLOSED`] as reason, none of it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdinFailure {
    pub tag: String,
    pub reason: String,
}

impl From<StdinFailure> for ShimFrame {
    fn from(failure: StdinFailure) -> Self {
        Self::StdinError {
            tag: failure.tag,
            reason: failure.reason,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WelcomeInfo {
    pub version: u32,
    pub mode: StdioMode,
    pub shim_pid: u32,
    pub child_pid: Option<u32>,
    pub bind_token: String,
    pub label: String,
    pub acked_seq: u64,
    pub next_seq: u64,
    /// Input written and flushed to the child.
    pub stdin_tags: Vec<String>,
    /// Input whose result is still to come, on this connection.
    pub stdin_queued: Vec<String>,
    pub stdin_failed: Vec<StdinFailure>,
    pub exited: Option<ExitStatusInfo>,
}

impl From<WelcomeInfo> for ShimFrame {
    fn from(info: WelcomeInfo) -> Self {
        Self::Welcome {
            version: info.version,
            mode: info.mode,
            shim_pid: info.shim_pid,
            child_pid: info.child_pid,
            bind_token: info.bind_token,
            label: info.label,
            acked_seq: info.acked_seq,
            next_seq: info.next_seq,
            stdin_tags: info.stdin_tags,
            stdin_queued: info.stdin_queued,
            stdin_failed: info.stdin_failed,
            exited: info.exited,
        }
    }
}

pub mod proto;

#[cfg(test)]
mod tests;
