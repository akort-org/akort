// SPDX-License-Identifier: AGPL-3.0-only
//! Design gate of the workspace crate and the preview settings of the runtime crate.

pub mod gate;

pub mod preview {
    pub use akort_daemon_runtime::design::preview::{
        DEFAULT_CACHE_CAPACITY, DEFAULT_SLOTS, DEFAULT_TIMEOUT, DesignPreviewConfig,
    };
}
