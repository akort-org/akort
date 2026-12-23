//! Bounded image validation and off-UI-thread decoding for agent-produced media.

use std::fmt;
use std::sync::Arc;

use gpui::{
    BackgroundExecutor, DevicePixels, Image, ImageFormat, RenderImage, SvgRenderer, SvgSize, Task,
    size,
};

use super::sanitize::{MAX_SVG_BYTES, SanitizeViolation, sanitize_svg};

pub const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_IMAGE_DIMENSION: u32 = 8192;
pub const MAX_IMAGE_PIXELS: u64 = 33_554_432;
pub const MAX_FAVICON_DIMENSION: u32 = 1024;
pub const MAX_FAVICON_PIXELS: u64 = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SupportedImageFormat {
    Png,
    Jpeg,
    Webp,
    Svg,
    Ico,
}

impl SupportedImageFormat {
    pub fn from_media_type(media_type: &str) -> Option<Self> {
        let base = media_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match base.as_str() {
            "image/png" => Some(Self::Png),
            "image/jpeg" | "image/jpg" => Some(Self::Jpeg),
            "image/webp" => Some(Self::Webp),
            "image/svg+xml" | "image/svg" => Some(Self::Svg),
            "image/x-icon" | "image/vnd.microsoft.icon" | "image/ico" => Some(Self::Ico),
            _ => None,
        }
    }

    pub fn from_extension(ext: &str) -> Option<Self> {
        let trimmed = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match trimmed.as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            "svg" => Some(Self::Svg),
            "ico" => Some(Self::Ico),
            _ => None,
        }
    }

    pub fn sniff_magic(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Some(Self::Png);
        }
        if bytes.starts_with(&[0xFF, 0xD8]) {
            return Some(Self::Jpeg);
        }
        if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            return Some(Self::Webp);
        }
        if bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]) {
            return Some(Self::Ico);
        }
        if is_likely_svg(bytes) {
            return Some(Self::Svg);
        }
        None
    }

    pub fn to_gpui_format(self) -> ImageFormat {
        match self {
            Self::Png => ImageFormat::Png,
            Self::Jpeg => ImageFormat::Jpeg,
            Self::Webp => ImageFormat::Webp,
            Self::Svg => ImageFormat::Svg,
            Self::Ico => ImageFormat::Ico,
        }
    }

    pub fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Svg => "image/svg+xml",
            Self::Ico => "image/x-icon",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
            Self::Webp => "WebP",
            Self::Svg => "SVG",
            Self::Ico => "ICO",
        }
    }
}

fn is_likely_svg(bytes: &[u8]) -> bool {
    let prefix = &bytes[..bytes.len().min(512)];
    let Ok(text) = std::str::from_utf8(prefix) else {
        return false;
    };
    let lower = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    lower.starts_with("<svg") || (lower.starts_with("<?xml") && lower.contains("<svg"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    UnsupportedFormat(String),
    ByteCapExceeded {
        actual: usize,
        max: usize,
    },
    InvalidHeader(String),
    ZeroDimensions,
    DimensionCapExceeded {
        width: u32,
        height: u32,
        max_dim: u32,
    },
    PixelCapExceeded {
        width: u32,
        height: u32,
        pixels: u64,
        max_pixels: u64,
    },
    AnimatedMediaDisallowed(String),
    SanitizeDenied(SanitizeViolation),
    DecodeFailed(String),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormat(what) => write!(f, "unsupported image format: {what}"),
            Self::ByteCapExceeded { actual, max } => {
                write!(f, "image is {actual} bytes, exceeding the {max} byte cap")
            }
            Self::InvalidHeader(reason) => write!(f, "invalid image header: {reason}"),
            Self::ZeroDimensions => write!(f, "image has zero width or height"),
            Self::DimensionCapExceeded {
                width,
                height,
                max_dim,
            } => write!(
                f,
                "image is {width}x{height}, exceeding the {max_dim}px dimension cap"
            ),
            Self::PixelCapExceeded {
                width,
                height,
                pixels,
                max_pixels,
            } => write!(
                f,
                "image is {width}x{height} ({pixels} pixels), exceeding the {max_pixels} pixel cap"
            ),
            Self::AnimatedMediaDisallowed(what) => {
                write!(f, "animated media is disallowed: {what}")
            }
            Self::SanitizeDenied(v) => write!(f, "sanitizer denied media: {v}"),
            Self::DecodeFailed(reason) => write!(f, "image decode failed: {reason}"),
        }
    }
}

impl std::error::Error for DecodeError {}

#[derive(Debug, Clone)]
pub struct ValidatedImage {
    pub format: SupportedImageFormat,
    pub width: u32,
    pub height: u32,
    pub byte_size: usize,
    pub sanitized_bytes: Vec<u8>,
}

pub fn max_bytes_for_format(format: SupportedImageFormat) -> usize {
    match format {
        SupportedImageFormat::Svg => MAX_SVG_BYTES,
        _ => MAX_IMAGE_BYTES,
    }
}

fn invalid(reason: impl Into<String>) -> DecodeError {
    DecodeError::InvalidHeader(reason.into())
}

fn be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn be_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn le_u24(bytes: &[u8], offset: usize) -> Option<u32> {
    let s = bytes.get(offset..offset.checked_add(3)?)?;
    Some(u32::from(s[0]) | (u32::from(s[1]) << 8) | (u32::from(s[2]) << 16))
}

fn le_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn le_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn le_i32(bytes: &[u8], offset: usize) -> Option<i32> {
    Some(i32::from_le_bytes(
        bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn parse_ico_dib(payload: &[u8], max_dim: u32, max_pixels: u64) -> Result<(u32, u32), DecodeError> {
    // ICO BMP/DIB entries store BITMAPINFOHEADER with biHeight = 2 * height (XOR + AND masks).
    if payload.len() < 40 {
        return Err(invalid("truncated ICO DIB header"));
    }
    let bi_size = le_u32(payload, 0).unwrap_or(0) as usize;
    if bi_size < 40 || bi_size > payload.len() {
        return Err(invalid("invalid ICO DIB header size"));
    }
    let (bi_width, bi_height) = (
        le_i32(payload, 4).unwrap_or(0),
        le_i32(payload, 8).unwrap_or(0),
    );
    if bi_width == 0 || bi_height == 0 {
        return Err(DecodeError::ZeroDimensions);
    }
    if bi_width < 0 {
        return Err(invalid("negative ICO DIB width"));
    }
    let dib_w = bi_width as u32;
    let abs_h = bi_height.unsigned_abs();
    let dib_h = (abs_h / 2).max(1);
    if abs_h > max_dim.saturating_mul(2) {
        return Err(DecodeError::DimensionCapExceeded {
            width: dib_w,
            height: dib_h,
            max_dim,
        });
    }
    check_dimensions_with_limits(dib_w, dib_h, max_dim, max_pixels)?;
    Ok((dib_w, dib_h))
}

fn parse_ico(bytes: &[u8], max_dim: u32, max_pixels: u64) -> Result<(u32, u32), DecodeError> {
    if bytes.len() < 6 {
        return Err(invalid("truncated ICO header"));
    }
    let count = usize::from(le_u16(bytes, 4).unwrap_or(0));
    if le_u16(bytes, 0) != Some(0) || le_u16(bytes, 2) != Some(1) || count == 0 {
        return Err(invalid("invalid ICO header fields"));
    }
    let dir_end = count
        .checked_mul(16)
        .and_then(|n| 6usize.checked_add(n))
        .ok_or_else(|| invalid("ICO directory overflow"))?;
    if dir_end > bytes.len() {
        return Err(invalid("truncated ICO directory entries"));
    }
    let (mut max_w, mut max_h) = (0u32, 0u32);
    for i in 0..count {
        let entry = 6 + i * 16;
        let dir_w = if bytes[entry] == 0 {
            256
        } else {
            u32::from(bytes[entry])
        };
        let dir_h = if bytes[entry + 1] == 0 {
            256
        } else {
            u32::from(bytes[entry + 1])
        };
        check_dimensions_with_limits(dir_w, dir_h, max_dim, max_pixels)?;
        let data_size = le_u32(bytes, entry + 8).unwrap_or(0) as usize;
        let data_offset = le_u32(bytes, entry + 12).unwrap_or(0) as usize;
        let data_end = data_offset
            .checked_add(data_size)
            .ok_or_else(|| invalid("ICO entry payload overflow"))?;
        if data_size == 0 || data_offset < dir_end || data_end > bytes.len() {
            return Err(invalid("ICO entry payload out of bounds"));
        }
        let payload = &bytes[data_offset..data_end];
        let (width, height) = if payload.starts_with(b"\x89PNG\r\n\x1a\n") {
            let (pw, ph) = parse_png(payload)?;
            check_dimensions_with_limits(pw, ph, max_dim, max_pixels)?;
            (pw, ph)
        } else {
            parse_ico_dib(payload, max_dim, max_pixels)?
        };
        max_w = max_w.max(dir_w).max(width);
        max_h = max_h.max(dir_h).max(height);
    }
    Ok((max_w, max_h))
}

fn parse_png(bytes: &[u8]) -> Result<(u32, u32), DecodeError> {
    const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if !bytes.starts_with(SIG) {
        return Err(invalid("missing PNG signature"));
    }
    let mut offset = SIG.len();
    let mut dimensions: Option<(u32, u32)> = None;
    let mut first = true;
    while offset + 8 <= bytes.len() {
        let length =
            be_u32(bytes, offset).ok_or_else(|| invalid("truncated PNG chunk length"))? as usize;
        let chunk_type = bytes
            .get(offset + 4..offset + 8)
            .ok_or_else(|| invalid("truncated PNG chunk type"))?;
        let data_start = offset + 8;
        let data_end = data_start
            .checked_add(length)
            .ok_or_else(|| invalid("PNG chunk overflow"))?;
        if data_end + 4 > bytes.len() {
            return Err(invalid("PNG chunk extends past end of data"));
        }
        if first {
            if chunk_type != b"IHDR" || length < 8 {
                return Err(invalid("first PNG chunk is not IHDR"));
            }
            let width = be_u32(bytes, data_start).ok_or_else(|| invalid("truncated IHDR"))?;
            let height = be_u32(bytes, data_start + 4).ok_or_else(|| invalid("truncated IHDR"))?;
            dimensions = Some((width, height));
            first = false;
        }
        match chunk_type {
            b"acTL" => {
                return Err(DecodeError::AnimatedMediaDisallowed(
                    "animated PNG (acTL)".into(),
                ));
            }
            b"IEND" => break,
            _ => {}
        }
        offset = data_end + 4;
    }
    dimensions.ok_or_else(|| invalid("missing PNG IHDR"))
}

fn parse_jpeg(bytes: &[u8]) -> Result<(u32, u32), DecodeError> {
    if bytes.len() < 4 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return Err(invalid("missing JPEG SOI"));
    }
    let mut pos = 2usize;
    while pos < bytes.len() {
        if bytes[pos] != 0xFF {
            pos += 1;
            continue;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        let length = be_u16(bytes, pos).ok_or_else(|| invalid("truncated JPEG segment"))? as usize;
        if length < 2 {
            return Err(invalid("invalid JPEG segment length"));
        }
        let segment_end = pos
            .checked_add(length)
            .ok_or_else(|| invalid("JPEG segment overflow"))?;
        if segment_end > bytes.len() {
            return Err(invalid("JPEG segment extends past end"));
        }
        if (0xC0..=0xCF).contains(&marker) && marker != 0xC4 && marker != 0xC8 && marker != 0xCC {
            if length < 7 {
                return Err(invalid("short JPEG SOF segment"));
            }
            let height =
                be_u16(bytes, pos + 3).ok_or_else(|| invalid("truncated SOF height"))? as u32;
            let width =
                be_u16(bytes, pos + 5).ok_or_else(|| invalid("truncated SOF width"))? as u32;
            return Ok((width, height));
        }
        pos = segment_end;
    }
    Err(invalid("missing JPEG SOF frame header"))
}

fn parse_webp(bytes: &[u8]) -> Result<(u32, u32, bool), DecodeError> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return Err(invalid("missing WebP RIFF header"));
    }
    let chunk = bytes
        .get(12..16)
        .ok_or_else(|| invalid("truncated WebP chunk"))?;
    match chunk {
        b"VP8X" => {
            let flags = *bytes
                .get(20)
                .ok_or_else(|| invalid("truncated VP8X flags"))?;
            let width = le_u24(bytes, 24).ok_or_else(|| invalid("truncated VP8X width"))? + 1;
            let height = le_u24(bytes, 27).ok_or_else(|| invalid("truncated VP8X height"))? + 1;
            Ok((width, height, flags & 0x02 != 0))
        }
        b"VP8L" => {
            if bytes.get(20) != Some(&0x2F) {
                return Err(invalid("invalid VP8L signature"));
            }
            let bits = le_u32(bytes, 21).ok_or_else(|| invalid("truncated VP8L header"))?;
            Ok(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1, false))
        }
        b"VP8 " => {
            let payload = bytes
                .get(20..)
                .ok_or_else(|| invalid("truncated VP8 frame"))?;
            if payload.len() >= 10 && payload[0] & 0x01 == 0 && &payload[3..6] == b"\x9d\x01\x2a" {
                let width = u32::from(u16::from_le_bytes([payload[6], payload[7]])) & 0x3FFF;
                let height = u32::from(u16::from_le_bytes([payload[8], payload[9]])) & 0x3FFF;
                Ok((width, height, false))
            } else {
                Err(invalid("missing VP8 keyframe start code"))
            }
        }
        other => Err(invalid(format!(
            "unsupported WebP chunk {:?}",
            String::from_utf8_lossy(other)
        ))),
    }
}

fn check_dimensions_with_limits(
    width: u32,
    height: u32,
    max_dim: u32,
    max_pixels: u64,
) -> Result<(), DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::ZeroDimensions);
    }
    if width > max_dim || height > max_dim {
        return Err(DecodeError::DimensionCapExceeded {
            width,
            height,
            max_dim,
        });
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if pixels > max_pixels {
        return Err(DecodeError::PixelCapExceeded {
            width,
            height,
            pixels,
            max_pixels,
        });
    }
    Ok(())
}

pub fn validate_image_bytes(
    format: SupportedImageFormat,
    bytes: &[u8],
) -> Result<ValidatedImage, DecodeError> {
    validate_image_bytes_with_limits(format, bytes, MAX_IMAGE_DIMENSION, MAX_IMAGE_PIXELS)
}

pub fn validate_image_bytes_with_limits(
    format: SupportedImageFormat,
    bytes: &[u8],
    max_dim: u32,
    max_pixels: u64,
) -> Result<ValidatedImage, DecodeError> {
    let max = max_bytes_for_format(format);
    if bytes.len() > max {
        return Err(DecodeError::ByteCapExceeded {
            actual: bytes.len(),
            max,
        });
    }
    let (width, height, sanitized_bytes) = match format {
        SupportedImageFormat::Png => {
            let (w, h) = parse_png(bytes)?;
            (w, h, bytes.to_vec())
        }
        SupportedImageFormat::Jpeg => {
            let (w, h) = parse_jpeg(bytes)?;
            (w, h, bytes.to_vec())
        }
        SupportedImageFormat::Webp => {
            let (w, h, animated) = parse_webp(bytes)?;
            if animated {
                return Err(DecodeError::AnimatedMediaDisallowed("animated WebP".into()));
            }
            (w, h, bytes.to_vec())
        }
        SupportedImageFormat::Ico => {
            let (w, h) = parse_ico(bytes, max_dim, max_pixels)?;
            (w, h, bytes.to_vec())
        }
        SupportedImageFormat::Svg => {
            let sanitized = sanitize_svg(bytes).map_err(DecodeError::SanitizeDenied)?;
            (
                sanitized.width.unwrap_or(512),
                sanitized.height.unwrap_or(384),
                sanitized.bytes,
            )
        }
    };
    check_dimensions_with_limits(width, height, max_dim, max_pixels)?;
    Ok(ValidatedImage {
        format,
        width,
        height,
        byte_size: bytes.len(),
        sanitized_bytes,
    })
}

pub fn decode_validated_image(
    validated: ValidatedImage,
    svg_renderer: SvgRenderer,
) -> Result<(Arc<RenderImage>, u32, u32), DecodeError> {
    decode_validated_image_with_limits(
        validated,
        svg_renderer,
        MAX_IMAGE_DIMENSION,
        MAX_IMAGE_PIXELS,
    )
}

pub fn decode_validated_image_with_limits(
    validated: ValidatedImage,
    svg_renderer: SvgRenderer,
    max_dim: u32,
    max_pixels: u64,
) -> Result<(Arc<RenderImage>, u32, u32), DecodeError> {
    check_dimensions_with_limits(validated.width, validated.height, max_dim, max_pixels)?;
    let render_image = if validated.format == SupportedImageFormat::Svg {
        let parsed = svg_renderer
            .parse_svg(&validated.sanitized_bytes)
            .map_err(|err| DecodeError::DecodeFailed(format!("SVG parse failed: {err}")))?;
        let target_size = size(
            DevicePixels(validated.width as i32),
            DevicePixels(validated.height as i32),
        );
        svg_renderer
            .render_parsed(&parsed, SvgSize::ExactSize(target_size))
            .map_err(|err| DecodeError::DecodeFailed(format!("SVG rasterize failed: {err}")))?
    } else {
        Image::from_bytes(validated.format.to_gpui_format(), validated.sanitized_bytes)
            .to_image_data(svg_renderer)
            .map_err(|err| DecodeError::DecodeFailed(err.to_string()))?
    };
    if render_image.frame_count() != 1 {
        return Err(DecodeError::AnimatedMediaDisallowed(format!(
            "{} frames decoded",
            render_image.frame_count()
        )));
    }
    let size = render_image.size(0);
    let (width, height) = (size.width.0.max(0) as u32, size.height.0.max(0) as u32);
    check_dimensions_with_limits(width, height, max_dim, max_pixels)?;
    Ok((render_image, width, height))
}

#[allow(clippy::type_complexity)]
fn decode_image_off_thread_with_limits(
    format: SupportedImageFormat,
    bytes: Vec<u8>,
    svg_renderer: SvgRenderer,
    executor: &BackgroundExecutor,
    max_dim: u32,
    max_pixels: u64,
) -> Task<Result<(Arc<RenderImage>, u32, u32), DecodeError>> {
    executor.spawn(async move {
        let validated = validate_image_bytes_with_limits(format, &bytes, max_dim, max_pixels)?;
        decode_validated_image_with_limits(validated, svg_renderer, max_dim, max_pixels)
    })
}

#[allow(clippy::type_complexity)]
pub fn decode_image_off_thread(
    format: SupportedImageFormat,
    bytes: Vec<u8>,
    svg_renderer: SvgRenderer,
    executor: &BackgroundExecutor,
) -> Task<Result<(Arc<RenderImage>, u32, u32), DecodeError>> {
    decode_image_off_thread_with_limits(
        format,
        bytes,
        svg_renderer,
        executor,
        MAX_IMAGE_DIMENSION,
        MAX_IMAGE_PIXELS,
    )
}

#[allow(clippy::type_complexity)]
pub fn decode_favicon_image_off_thread(
    format: SupportedImageFormat,
    bytes: Vec<u8>,
    svg_renderer: SvgRenderer,
    executor: &BackgroundExecutor,
) -> Task<Result<(Arc<RenderImage>, u32, u32), DecodeError>> {
    decode_image_off_thread_with_limits(
        format,
        bytes,
        svg_renderer,
        executor,
        MAX_FAVICON_DIMENSION,
        MAX_FAVICON_PIXELS,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_4X3: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 3, 8, 2,
        0, 0, 0, 59, 150, 57, 145, 0, 0, 0, 17, 73, 68, 65, 84, 120, 156, 99, 252, 207, 128, 0, 76,
        72, 108, 84, 14, 0, 38, 118, 1, 5, 147, 94, 205, 58, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66,
        96, 130,
    ];
    fn mk_jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut out = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
        out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&[0x03, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1, 0xFF, 0xD9]);
        out
    }

    const WEBP_4X3: &[u8] = &[
        82, 73, 70, 70, 28, 0, 0, 0, 87, 69, 66, 80, 86, 80, 56, 76, 15, 0, 0, 0, 47, 3, 128, 0, 0,
        7, 16, 253, 143, 254, 7, 34, 162, 255, 1, 0,
    ];
    const SVG: &[u8] =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="24"><rect width="32" height="24" /></svg>"#;

    #[test]
    fn format_parsing_sniffing_and_labels() {
        for (raw, want) in [
            (
                "image/svg+xml; charset=utf-8",
                Some(SupportedImageFormat::Svg),
            ),
            ("IMAGE/JPG", Some(SupportedImageFormat::Jpeg)),
            ("image/gif", None),
        ] {
            assert_eq!(SupportedImageFormat::from_media_type(raw), want);
        }
        for (ext, want) in [
            ("webp", Some(SupportedImageFormat::Webp)),
            (".PNG", Some(SupportedImageFormat::Png)),
            ("gif", None),
        ] {
            assert_eq!(SupportedImageFormat::from_extension(ext), want);
        }
        let jpg = mk_jpeg(4, 3);
        for (bytes, want) in [
            (PNG_4X3, Some(SupportedImageFormat::Png)),
            (jpg.as_slice(), Some(SupportedImageFormat::Jpeg)),
            (WEBP_4X3, Some(SupportedImageFormat::Webp)),
            (SVG, Some(SupportedImageFormat::Svg)),
            (b"plain text".as_slice(), None),
        ] {
            assert_eq!(SupportedImageFormat::sniff_magic(bytes), want);
        }
        assert_eq!(SupportedImageFormat::Svg.to_gpui_format(), ImageFormat::Svg);
        assert_eq!(SupportedImageFormat::Png.media_type(), "image/png");
        assert_eq!(SupportedImageFormat::Jpeg.label(), "JPEG");
        assert_eq!(
            max_bytes_for_format(SupportedImageFormat::Svg),
            MAX_SVG_BYTES
        );
        assert_eq!(
            max_bytes_for_format(SupportedImageFormat::Webp),
            MAX_IMAGE_BYTES
        );
    }

    #[test]
    fn validates_static_png_jpeg_webp_and_svg_dimensions() {
        let png = validate_image_bytes(SupportedImageFormat::Png, PNG_4X3).expect("png valid");
        assert_eq!((png.width, png.height), (4, 3));
        let jpg =
            validate_image_bytes(SupportedImageFormat::Jpeg, &mk_jpeg(4, 3)).expect("jpeg valid");
        assert_eq!((jpg.width, jpg.height), (4, 3));
        let webp = validate_image_bytes(SupportedImageFormat::Webp, WEBP_4X3).expect("webp valid");
        assert_eq!((webp.width, webp.height), (4, 3));
        let svg = validate_image_bytes(SupportedImageFormat::Svg, SVG).expect("svg valid");
        assert_eq!((svg.width, svg.height), (32, 24));
        for (raw, expected) in [
            (r#"<svg width="1in" height="1in"><rect /></svg>"#, (96, 96)),
            (
                r#"<svg width="2.54cm" height="25.4mm"><rect /></svg>"#,
                (96, 96),
            ),
            (r#"<svg width="72pt" height="6pc"><rect /></svg>"#, (96, 96)),
            (r#"<svg width="4q" height="1in"><rect /></svg>"#, (4, 96)),
            (
                r#"<svg width="50%" height="2em" viewBox="0 0 40 30"><rect /></svg>"#,
                (40, 30),
            ),
        ] {
            let validated = validate_image_bytes(SupportedImageFormat::Svg, raw.as_bytes())
                .unwrap_or_else(|err| panic!("{raw}: {err}"));
            assert_eq!((validated.width, validated.height), expected, "{raw}");
        }
        assert!(matches!(
            validate_image_bytes(
                SupportedImageFormat::Svg,
                br#"<svg width="86in" height="10"><rect /></svg>"#,
            ),
            Err(DecodeError::DimensionCapExceeded { .. })
        ));
        assert!(matches!(
            validate_image_bytes(
                SupportedImageFormat::Svg,
                br#"<svg width="300cm" height="10"><rect /></svg>"#,
            ),
            Err(DecodeError::DimensionCapExceeded { .. })
        ));
        let fallback = validate_image_bytes(
            SupportedImageFormat::Svg,
            br#"<svg xmlns="http://www.w3.org/2000/svg"><rect /></svg>"#,
        )
        .expect("unsized svg falls back");
        assert_eq!((fallback.width, fallback.height), (512, 384));
    }

    #[test]
    fn rejects_animated_bad_headers_and_caps() {
        let mut apng = PNG_4X3.to_vec();
        let mut actl = b"acTL".to_vec();
        actl.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 2]);
        // insert a zero-length acTL chunk before IEND (after IDAT)
        let iend_pos = apng.len() - 12;
        let mut chunk = Vec::new();
        chunk.extend_from_slice(&8u32.to_be_bytes());
        chunk.extend_from_slice(&actl);
        chunk.extend_from_slice(&0u32.to_be_bytes());
        apng.splice(iend_pos..iend_pos, chunk);
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Png, &apng),
            Err(DecodeError::AnimatedMediaDisallowed(_))
        ));

        let mut anim_webp = WEBP_4X3.to_vec();
        // rewrite as VP8X with animation flag set
        let animated: Vec<u8> = vec![
            82, 73, 70, 70, 22, 0, 0, 0, 87, 69, 66, 80, 86, 80, 56, 88, 10, 0, 0, 0, 2, 0, 0, 0,
            3, 0, 0, 0, 3, 0, 0,
        ];
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Webp, &animated),
            Err(DecodeError::AnimatedMediaDisallowed(_))
        ));
        anim_webp.clear();
        assert!(validate_image_bytes(SupportedImageFormat::Webp, &anim_webp).is_err());

        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Png, b"not a png"),
            Err(DecodeError::InvalidHeader(_))
        ));
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Jpeg, &[0xFF, 0xD8, 0xFF, 0xD9]),
            Err(DecodeError::InvalidHeader(_))
        ));

        let huge = vec![0u8; MAX_IMAGE_BYTES + 1];
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Png, &huge),
            Err(DecodeError::ByteCapExceeded {
                actual,
                max
            }) if actual == MAX_IMAGE_BYTES + 1 && max == MAX_IMAGE_BYTES
        ));
        let over_svg = vec![b' '; MAX_SVG_BYTES + 1];
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Svg, &over_svg),
            Err(DecodeError::ByteCapExceeded { .. })
        ));

        let zero_png = mk_png(0, 10);
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Png, &zero_png),
            Err(DecodeError::ZeroDimensions)
        ));
        let wide_png = mk_png(MAX_IMAGE_DIMENSION + 1, 10);
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Png, &wide_png),
            Err(DecodeError::DimensionCapExceeded { .. })
        ));
        let tall_png = mk_png(8192, 8192);
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Png, &tall_png),
            Err(DecodeError::PixelCapExceeded { .. })
        ));

        let unsafe_svg = br#"<svg><script>x()</script></svg>"#;
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Svg, unsafe_svg),
            Err(DecodeError::SanitizeDenied(
                SanitizeViolation::ScriptElement
            ))
        ));
    }

    fn mk_png(width: u32, height: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&[8, 2, 0, 0, 0]);
        out.extend_from_slice(&0u32.to_be_bytes());
        out
    }

    #[test]
    fn error_display_covers_all_variants() {
        let cases = [
            DecodeError::UnsupportedFormat("gif".to_owned()),
            DecodeError::ByteCapExceeded { actual: 2, max: 1 },
            DecodeError::InvalidHeader("x".to_owned()),
            DecodeError::ZeroDimensions,
            DecodeError::DimensionCapExceeded {
                width: 1,
                height: 1,
                max_dim: 1,
            },
            DecodeError::PixelCapExceeded {
                width: 1,
                height: 1,
                pixels: 1,
                max_pixels: 1,
            },
            DecodeError::AnimatedMediaDisallowed("x".to_owned()),
            DecodeError::SanitizeDenied(SanitizeViolation::ScriptElement),
            DecodeError::DecodeFailed("x".to_owned()),
        ];
        for case in cases {
            assert!(!case.to_string().is_empty());
        }
    }

    #[gpui::test]
    fn decodes_valid_image_off_thread(cx: &mut gpui::TestAppContext) {
        let executor = cx.executor();
        let svg_renderer = cx.update(|cx| cx.svg_renderer());
        let png_task = decode_image_off_thread(
            SupportedImageFormat::Png,
            PNG_4X3.to_vec(),
            svg_renderer.clone(),
            &executor,
        );
        let png_result = cx.foreground_executor().block_on(png_task);
        let (image, width, height) = png_result.expect("png decodes");
        assert_eq!(image.frame_count(), 1);
        assert_eq!((width, height), (4, 3));

        let svg_task = decode_image_off_thread(
            SupportedImageFormat::Svg,
            SVG.to_vec(),
            svg_renderer,
            &executor,
        );
        let (svg_image, svg_w, svg_h) = cx
            .foreground_executor()
            .block_on(svg_task)
            .expect("svg decodes");
        assert_eq!(svg_image.frame_count(), 1);
        assert_eq!((svg_w, svg_h), (32, 24));

        let ico_bytes = mk_1x1_ico();
        let ico_task = decode_image_off_thread(
            SupportedImageFormat::Ico,
            ico_bytes,
            cx.update(|cx| cx.svg_renderer()),
            &executor,
        );
        let (ico_image, ico_w, ico_h) = cx
            .foreground_executor()
            .block_on(ico_task)
            .expect("ico decodes");
        assert_eq!(ico_image.frame_count(), 1);
        assert_eq!((ico_w, ico_h), (1, 1));
    }

    fn mk_1x1_ico() -> Vec<u8> {
        let mut out = vec![
            0, 0, 1, 0, 1, 0, 1, 1, 0, 0, 1, 0, 32, 0, 48, 0, 0, 0, 22, 0, 0, 0,
        ];
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&1i32.to_le_bytes());
        out.extend_from_slice(&2i32.to_le_bytes());
        out.extend_from_slice(&[1, 0, 32, 0, 0, 0, 0, 0, 8, 0, 0, 0]);
        out.extend_from_slice(&[0; 16]);
        out.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00, 0x00]);
        out
    }

    #[test]
    fn validates_ico_headers_and_rejects_invalid_ico() {
        let valid = mk_1x1_ico();
        for (raw, expected) in [
            ("image/x-icon", Some(SupportedImageFormat::Ico)),
            ("image/vnd.microsoft.icon", Some(SupportedImageFormat::Ico)),
        ] {
            assert_eq!(SupportedImageFormat::from_media_type(raw), expected);
        }
        assert_eq!(
            SupportedImageFormat::from_extension("ico"),
            Some(SupportedImageFormat::Ico)
        );
        assert_eq!(
            SupportedImageFormat::sniff_magic(&valid),
            Some(SupportedImageFormat::Ico)
        );
        assert_eq!(SupportedImageFormat::Ico.to_gpui_format(), ImageFormat::Ico);
        let validated = validate_image_bytes(SupportedImageFormat::Ico, &valid).expect("ico valid");
        assert_eq!((validated.width, validated.height), (1, 1));
        for bad in [[0, 0, 2, 0, 1, 0], [0, 0, 1, 0, 0, 0], [1, 0, 1, 0, 1, 0]] {
            assert!(matches!(
                validate_image_bytes(SupportedImageFormat::Ico, &bad),
                Err(DecodeError::InvalidHeader(_))
            ));
        }
    }

    #[test]
    fn rejects_ico_dib_dimension_bomb_and_oob_entries_before_decode() {
        let mut bomb = mk_1x1_ico();
        (bomb[6], bomb[7]) = (16, 16);
        bomb[26..30].copy_from_slice(&65536i32.to_le_bytes());
        bomb[30..34].copy_from_slice(&65536i32.to_le_bytes());
        assert!(matches!(
            validate_image_bytes(SupportedImageFormat::Ico, &bomb),
            Err(DecodeError::DimensionCapExceeded { .. })
        ));
        for mutate in [
            |b: &mut Vec<u8>| b[18..22].copy_from_slice(&9999u32.to_le_bytes()),
            |b: &mut Vec<u8>| {
                b[14..18].copy_from_slice(&u32::MAX.to_le_bytes());
                b[18..22].copy_from_slice(&22u32.to_le_bytes());
            },
            |b: &mut Vec<u8>| b[22..26].copy_from_slice(&12u32.to_le_bytes()),
        ] {
            let mut bad = mk_1x1_ico();
            mutate(&mut bad);
            assert!(matches!(
                validate_image_bytes(SupportedImageFormat::Ico, &bad),
                Err(DecodeError::InvalidHeader(_))
            ));
        }
        let big_png = mk_png(2048, 2048);
        assert!(validate_image_bytes(SupportedImageFormat::Png, &big_png).is_ok());
        assert!(matches!(
            validate_image_bytes_with_limits(
                SupportedImageFormat::Png,
                &big_png,
                MAX_FAVICON_DIMENSION,
                MAX_FAVICON_PIXELS,
            ),
            Err(DecodeError::DimensionCapExceeded {
                max_dim: MAX_FAVICON_DIMENSION,
                ..
            })
        ));
    }
}
