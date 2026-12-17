// SPDX-License-Identifier: AGPL-3.0-only
//! Parses, validates, lays out and renders `.akort.design.json` artifacts.
//!
//! Pure Rust with no sidecar: strict serde parsing with hard limits, f64 absolute and taffy-backed
//! row/column stack layout, deterministic SVG, budgeted deterministic PNG rasterization through resvg,
//! and the content digest the `DesignGate` binds approvals to. Nothing here fetches a network
//! resource or executes artifact content.

mod glyphs;
mod layout;
mod model;
mod path;
mod png;
mod svg;
mod validate;

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub use layout::{Bounds, Inspection, LayerKind, LayerNode, inspect, try_inspect};
pub use model::{Artboard, Design, FigRef, Frame, Image, Layer, Rect, Stack, Text, Tokens};
pub use path::{
    ArtifactPathError, read_artifact, read_artifact_with_hook, read_artifact_with_step_hook,
};
pub use png::{PngInfo, render_png, validate_png_asset};
pub use svg::render_svg;

/// The only schema version this engine understands.
pub const SCHEMA_VERSION: u32 = 1;
/// Maximum artifact size in bytes, checked before any parsing.
pub const MAX_ARTIFACT_BYTES: usize = 1024 * 1024;
/// Maximum number of artboards.
pub const MAX_ARTBOARDS: usize = 64;
/// Maximum number of layers across all artboards (artboards themselves not counted).
pub const MAX_LAYERS: usize = 5_000;
/// Maximum layer nesting; a layer directly on an artboard has depth 1.
pub const MAX_DEPTH: usize = 16;
/// Maximum UTF-8 bytes in one text layer.
pub const MAX_TEXT_BYTES: usize = 4096;
/// Maximum entries in each token group.
pub const MAX_TOKENS_PER_GROUP: usize = 256;
/// Maximum size of an attached PNG asset.
pub const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;
/// Maximum PNG width or height in pixels.
pub const MAX_PNG_DIMENSION: u32 = 16_384;
/// Maximum rendered canvas width or height in pixels.
pub const MAX_RENDER_DIMENSION: u32 = 4_096;
/// Maximum rendered pixel area (2048 x 2048), bounding the pixmap and PNG encode buffers.
pub const MAX_RENDER_PIXELS: u64 = 4_194_304;
/// Maximum cumulative viewport-clipped paint area (4x overdraw of [`MAX_RENDER_PIXELS`]) per render.
pub const MAX_RENDER_PAINT_PIXELS: u64 = 4 * MAX_RENDER_PIXELS;
/// Maximum visible glyph rectangle subpaths across all text layers in one PNG render (~160 B each
/// through SVG, usvg and tiny-skia, so about 5 MiB), counted before any path is built.
pub const MAX_RENDER_GLYPH_SEGMENTS: usize = 32_768;
/// Maximum bytes of the SVG handed to the rasterizer.
pub const MAX_RENDER_SVG_BYTES: usize = 4 * 1024 * 1024;
/// Every coordinate, size, gap and padding must lie within `-MAX_COORD..=MAX_COORD`.
pub const MAX_COORD: f64 = 1_000_000.0;

/// Why a design artifact or asset was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DesignError {
    #[error("malformed design json: {0}")]
    Json(String),
    #[error("unsupported design schema version {0}")]
    UnsupportedSchema(u32),
    #[error("{bytes} bytes exceeds the {limit} byte limit")]
    TooLarge { bytes: usize, limit: usize },
    #[error("{what} exceeds the limit of {limit}")]
    Limit { what: &'static str, limit: usize },
    #[error("invalid design at {at}: {reason}")]
    Invalid { at: String, reason: String },
}

/// Strictly parses and validates artifact bytes. Cost is bounded by [`MAX_ARTIFACT_BYTES`] and the
/// layer, depth and token limits, so hostile input cannot force unbounded work.
pub fn parse_design(bytes: &[u8]) -> Result<Design, DesignError> {
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(DesignError::TooLarge {
            bytes: bytes.len(),
            limit: MAX_ARTIFACT_BYTES,
        });
    }
    #[derive(Deserialize)]
    struct Probe {
        schema_version: u32,
    }
    let probe: Probe =
        serde_json::from_slice(bytes).map_err(|e| DesignError::Json(e.to_string()))?;
    if probe.schema_version != SCHEMA_VERSION {
        return Err(DesignError::UnsupportedSchema(probe.schema_version));
    }
    let design: Design =
        serde_json::from_slice(bytes).map_err(|e| DesignError::Json(e.to_string()))?;
    validate::validate(&design)?;
    Ok(design)
}

/// Lowercase sha256 hex of the artifact bytes: the `artifact_sha256` approvals are bound to.
pub fn artifact_sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
