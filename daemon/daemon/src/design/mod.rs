// SPDX-License-Identifier: AGPL-3.0-only
//! Design engine and gate of the workspace crate, plus the preview bridge of the runtime crate.

pub mod gate;

pub use akort_daemon_workspace::design::{binary, engine};

pub mod akd_bridge {
    pub use akort_daemon_runtime::design::akd_bridge::{
        AkortDesignBridge, AkortDesignBridgeConfig, BinaryResolver, DEFAULT_CACHE_CAPACITY,
        DEFAULT_MAX_SNAPSHOT_BYTES, DEFAULT_MAX_SNAPSHOT_FILES, DEFAULT_MAX_STDERR_BYTES,
        DEFAULT_MAX_STDOUT_BYTES, DEFAULT_TIMEOUT,
    };
}
