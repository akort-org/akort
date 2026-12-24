// SPDX-License-Identifier: AGPL-3.0-only
//! Design engine and gate of the workspace crate, plus the preview bridge of the runtime crate.

pub mod gate;

pub mod akd_bridge {
    pub use akort_daemon_runtime::design::akd_bridge::{
        AkortDesignBridge, AkortDesignBridgeConfig, BinaryResolver, DEFAULT_CACHE_CAPACITY,
        DEFAULT_MAX_SNAPSHOT_BYTES, DEFAULT_MAX_SNAPSHOT_FILES, DEFAULT_MAX_STDERR_BYTES,
        DEFAULT_MAX_STDOUT_BYTES, DEFAULT_TIMEOUT,
    };
}

pub mod binary {
    pub use akort_daemon_workspace::design::binary::{
        AKORT_DESIGN_BIN_ENV, AkortDesignBinaryResolution, BinaryResolutionSource,
        canonical_executable_file, is_executable_file, resolve_akort_design_binary,
        resolve_akort_design_binary_with,
    };
}

pub mod engine {
    pub use akort_daemon_workspace::design::engine::{
        Artboard, ArtifactPathError, Bounds, Design, DesignError, FigRef, Frame, Image, Inspection,
        Layer, LayerKind, LayerNode, MAX_ARTBOARDS, MAX_ARTIFACT_BYTES, MAX_COORD, MAX_DEPTH,
        MAX_LAYERS, MAX_PNG_BYTES, MAX_PNG_DIMENSION, MAX_RENDER_DIMENSION,
        MAX_RENDER_GLYPH_SEGMENTS, MAX_RENDER_PAINT_PIXELS, MAX_RENDER_PIXELS,
        MAX_RENDER_SVG_BYTES, MAX_TEXT_BYTES, MAX_TOKENS_PER_GROUP, PngInfo, Rect, SCHEMA_VERSION,
        Stack, Text, Tokens, artifact_sha256, inspect, parse_design, read_artifact,
        read_artifact_with_hook, read_artifact_with_step_hook, render_png, render_svg, try_inspect,
        validate_png_asset,
    };
}
