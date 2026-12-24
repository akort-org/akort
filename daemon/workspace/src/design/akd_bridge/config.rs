use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_proto::v1;

use crate::design::binary::{AkortDesignBinaryResolution as BinRes, BinaryResolutionSource};
use crate::exec_path::is_executable_file;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_MAX_STDOUT_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_MAX_STDERR_BYTES: usize = 256 * 1024;
pub const DEFAULT_CACHE_CAPACITY: usize = 64;
pub const DEFAULT_MAX_SNAPSHOT_FILES: usize = 512;
pub const DEFAULT_MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;

pub type BinaryResolver = Arc<dyn Fn() -> BinRes + Send + Sync>;

#[derive(Clone)]
pub struct AkortDesignBridgeConfig {
    pub timeout: Duration,
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
    pub cache_capacity: usize,
    pub max_snapshot_files: usize,
    pub max_snapshot_bytes: usize,
    pub resolver: Option<BinaryResolver>,
}

impl std::fmt::Debug for AkortDesignBridgeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AkortDesignBridgeConfig")
            .field("timeout", &self.timeout)
            .field("max_stdout_bytes", &self.max_stdout_bytes)
            .field("max_stderr_bytes", &self.max_stderr_bytes)
            .field("cache_capacity", &self.cache_capacity)
            .field("max_snapshot_files", &self.max_snapshot_files)
            .field("max_snapshot_bytes", &self.max_snapshot_bytes)
            .field("custom_resolver", &self.resolver.is_some())
            .finish()
    }
}

impl Default for AkortDesignBridgeConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
            max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
            cache_capacity: DEFAULT_CACHE_CAPACITY,
            max_snapshot_files: DEFAULT_MAX_SNAPSHOT_FILES,
            max_snapshot_bytes: DEFAULT_MAX_SNAPSHOT_BYTES,
            resolver: None,
        }
    }
}

impl AkortDesignBridgeConfig {
    pub fn with_binary_path(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        self.resolver = Some(Arc::new(move || match is_executable_file(&path) {
            Ok(()) => BinRes::Available {
                path: path.clone(),
                source: BinaryResolutionSource::EnvOverride,
            },
            Err(reason) => BinRes::Unavailable { reason },
        }));
        self
    }

    pub fn with_resolver(mut self, resolver: BinaryResolver) -> Self {
        self.resolver = Some(resolver);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_output_caps(mut self, max_stdout_bytes: usize, max_stderr_bytes: usize) -> Self {
        self.max_stdout_bytes = max_stdout_bytes;
        self.max_stderr_bytes = max_stderr_bytes;
        self
    }

    pub fn with_cache_capacity(mut self, cache_capacity: usize) -> Self {
        self.cache_capacity = cache_capacity;
        self
    }
}

#[doc(hidden)]
pub fn unavail(
    content_sha256: String,
    title: String,
    unavailable_reason: String,
) -> v1::RenderDesignPreviewResponse {
    v1::RenderDesignPreviewResponse {
        content_sha256,
        title,
        unavailable_reason,
        ..Default::default()
    }
}

#[doc(hidden)]
pub fn os_args(parts: &[&OsStr]) -> Vec<OsString> {
    parts.iter().map(|s| (*s).to_os_string()).collect()
}

#[doc(hidden)]
pub fn jailed_args(root: &Path, subcmd: &str, rel_file: &str, extra: &[&str]) -> Vec<OsString> {
    let mut args = os_args(&[
        OsStr::new("--root"),
        root.as_os_str(),
        OsStr::new("--json"),
        OsStr::new(subcmd),
        OsStr::new(rel_file),
    ]);
    args.extend(extra.iter().map(OsString::from));
    args
}

#[doc(hidden)]
pub fn build_render_args(
    jailed_root: &Path,
    rel_file: &str,
    scale_s: &str,
    edge_s: &str,
    out_png: &Path,
    node_id: &str,
) -> Vec<OsString> {
    let mut args = jailed_args(
        jailed_root,
        "render",
        rel_file,
        &["-f", "png", "-s", scale_s, "--max-edge", edge_s],
    );
    args.extend([OsString::from("-o"), out_png.as_os_str().to_os_string()]);
    if !node_id.is_empty() {
        args.extend([OsString::from("--node"), OsString::from(node_id)]);
    }
    args
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub struct PreviewScope {
    #[doc(hidden)]
    pub mission_id: Option<String>,
    #[doc(hidden)]
    pub project_id: Option<String>,
}
