// SPDX-License-Identifier: AGPL-3.0-only
//! PNG attached-asset validation. There is no rasterizer, so PNG is only ever an asset reference.

use super::{DesignError, MAX_PNG_BYTES, MAX_PNG_DIMENSION};

const MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const IHDR_END: usize = 24;

/// Pixel dimensions read from a validated PNG header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PngInfo {
    pub width: u32,
    pub height: u32,
}

fn invalid(reason: &str) -> DesignError {
    DesignError::Invalid {
        at: "png".to_owned(),
        reason: reason.to_owned(),
    }
}

/// Validates magic bytes, the leading `IHDR` chunk, the size cap and the dimension cap. It never decodes pixels.
pub fn validate_png_asset(bytes: &[u8]) -> Result<PngInfo, DesignError> {
    if bytes.len() > MAX_PNG_BYTES {
        return Err(DesignError::TooLarge {
            bytes: bytes.len(),
            limit: MAX_PNG_BYTES,
        });
    }
    if bytes.len() < IHDR_END || bytes[..8] != MAGIC {
        return Err(invalid("not a png"));
    }
    if bytes[8..12] != 13u32.to_be_bytes() || &bytes[12..16] != b"IHDR" {
        return Err(invalid("png must start with an IHDR chunk"));
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err(invalid("png dimensions must be non-zero"));
    }
    if width > MAX_PNG_DIMENSION || height > MAX_PNG_DIMENSION {
        return Err(DesignError::Limit {
            what: "png_dimension",
            limit: MAX_PNG_DIMENSION as usize,
        });
    }
    Ok(PngInfo { width, height })
}
