//! What a file is, and whether the composer takes it.

use std::fmt;
use std::io::Read as _;
use std::path::Path;

use akort_proto::{DesignFileKind, MAX_RAW_DESIGN_BYTES, design_file_kind};
use akort_ui_kit::images::decode::{
    DecodeError, SupportedImageFormat, max_bytes_for_format, validate_image_bytes,
};

use super::MAX_STAGED_ATTACHMENTS;
use crate::v1;

/// The most the host renders of an `.akd` or `.akdesign` file.
const MAX_DESIGN_TEXT_BYTES: usize = 512 * 1024;
/// The host's own upload limit.
const MAX_PDF_BYTES: usize = 16 * 1024 * 1024;
const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// Enough of a file to tell its type.
const HEAD_BYTES: u64 = 512;

const PDF_MEDIA_TYPE: &str = "application/pdf";
const PDF_HEADER: &[u8] = b"%PDF-";
/// A Figma design, board or slides, or a ZIP archive around one.
const FIG_HEADERS: [&[u8]; 4] = [b"fig-kiwi", b"fig-jam.", b"fig-deck", b"PK\x03\x04"];

/// What a staged attachment is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StagedKind {
    Image {
        format: SupportedImageFormat,
        width: u32,
        height: u32,
    },
    File {
        media_type: String,
        /// A short name of the type, such as `PDF` or `RS`.
        label: String,
    },
}

impl StagedKind {
    /// What a file of a stored draft was when it was uploaded.
    pub(super) fn from_stored(name: &str, uploaded: &v1::Attachment) -> Self {
        let media_type = uploaded.media_type.as_str();
        let format = SupportedImageFormat::from_media_type(media_type);
        if let (Some(format), Some(width), Some(height)) = (format, uploaded.width, uploaded.height)
        {
            return Self::Image {
                format,
                width,
                height,
            };
        }
        if format.is_some() {
            tracing::warn!(code = "draft_image_without_size", name, "shown as a file");
        }
        let label = match media_type {
            PDF_MEDIA_TYPE => "PDF".to_owned(),
            _ => extension_label(name),
        };
        Self::File {
            media_type: media_type.to_owned(),
            label,
        }
    }

    pub fn media_type(&self) -> &str {
        match self {
            Self::Image { format, .. } => format.media_type(),
            Self::File { media_type, .. } => media_type,
        }
    }

    /// The type, and the dimensions of an image.
    pub fn summary(&self) -> String {
        match self {
            Self::Image {
                format,
                width,
                height,
            } => format!("{} · {width}×{height}", format.label()),
            Self::File { label, .. } => label.clone(),
        }
    }

    /// For a file whose own name has no usable character.
    pub(super) fn fallback_name(&self) -> String {
        match self {
            Self::Image { format, .. } => {
                format!("attachment.{}", format.to_gpui_format().extension())
            }
            Self::File { .. } => "attachment".to_owned(),
        }
    }
}

/// A file the composer does not take, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRefusal {
    pub name: String,
    pub reason: RefusalReason,
}

impl fmt::Display for AttachmentRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.name, self.reason)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalReason {
    Folder,
    NotRegular,
    Unreadable(String),
    TooLarge { max: usize },
    Image(DecodeError),
    NotPdf,
    NotFig,
    NotText,
    UnknownType,
    LimitReached,
}

impl fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Folder => write!(f, "folders cannot be attached"),
            Self::NotRegular => write!(f, "not a regular file"),
            Self::Unreadable(error) => write!(f, "cannot be read ({error})"),
            Self::TooLarge { max } => write!(f, "larger than {}", limit_label(*max)),
            Self::Image(error) => fmt::Display::fmt(error, f),
            Self::NotPdf => write!(f, "not a valid PDF"),
            Self::NotFig => write!(f, "not a valid Figma file"),
            Self::NotText => write!(f, "not UTF-8 text"),
            Self::UnknownType => write!(f, "not an image, PDF, design or text file"),
            Self::LimitReached => {
                write!(f, "attachment limit of {MAX_STAGED_ATTACHMENTS} reached")
            }
        }
    }
}

fn limit_label(bytes: usize) -> String {
    const MB: usize = 1024 * 1024;
    if bytes.is_multiple_of(MB) {
        format!("{} MB", bytes / MB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

/// Content that passed every check, ready to be staged.
#[derive(Debug)]
pub(super) struct CheckedContent {
    pub(super) kind: StagedKind,
    pub(super) byte_size: usize,
    pub(super) bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileType {
    Image(SupportedImageFormat),
    Design(DesignFileKind),
    Pdf,
    Text,
}

impl FileType {
    /// The name decides where it can; `head` is the start of the content.
    fn of(name: &str, head: &[u8]) -> Result<Self, RefusalReason> {
        if let Some(design) = design_file_kind(name) {
            return Ok(Self::Design(design));
        }
        let extension = extension(name);
        if let Some(format) = extension.and_then(SupportedImageFormat::from_extension) {
            return Ok(Self::Image(format));
        }
        let is_named_pdf = extension.is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
        if is_named_pdf || head.starts_with(PDF_HEADER) {
            return Ok(Self::Pdf);
        }
        match SupportedImageFormat::sniff_magic(head) {
            // Code such as `logo.astro` can start with an SVG element and must stay as it is.
            Some(SupportedImageFormat::Svg) if extension.is_some() => Ok(Self::Text),
            Some(format) => Ok(Self::Image(format)),
            None if head.contains(&0) => Err(RefusalReason::UnknownType),
            None => Ok(Self::Text),
        }
    }

    fn max_bytes(self) -> usize {
        match self {
            Self::Image(format) => max_bytes_for_format(format),
            Self::Design(DesignFileKind::Fig) => MAX_RAW_DESIGN_BYTES,
            Self::Design(DesignFileKind::Akd | DesignFileKind::Akdesign) => MAX_DESIGN_TEXT_BYTES,
            Self::Pdf => MAX_PDF_BYTES,
            Self::Text => MAX_TEXT_BYTES,
        }
    }

    fn check(self, name: &str, bytes: Vec<u8>) -> Result<CheckedContent, RefusalReason> {
        let (media_type, label, refusal) = match self {
            Self::Image(format) => return check_image(format, &bytes),
            Self::Design(DesignFileKind::Fig) => {
                let is_fig = FIG_HEADERS.iter().any(|header| bytes.starts_with(header));
                let refusal = (!is_fig).then_some(RefusalReason::NotFig);
                ("application/octet-stream", "FIG".to_owned(), refusal)
            }
            Self::Design(DesignFileKind::Akd) => (
                "application/vnd.akort.akd",
                "AKD".to_owned(),
                (!is_text(&bytes)).then_some(RefusalReason::NotText),
            ),
            Self::Design(DesignFileKind::Akdesign) => (
                "application/vnd.akort.akdesign",
                "AKDESIGN".to_owned(),
                (!is_text(&bytes)).then_some(RefusalReason::NotText),
            ),
            Self::Pdf => {
                let is_pdf = bytes.starts_with(PDF_HEADER);
                let refusal = (!is_pdf).then_some(RefusalReason::NotPdf);
                (PDF_MEDIA_TYPE, "PDF".to_owned(), refusal)
            }
            Self::Text => {
                let refusal = (!is_text(&bytes)).then_some(RefusalReason::UnknownType);
                ("text/plain", extension_label(name), refusal)
            }
        };
        if let Some(refusal) = refusal {
            return Err(refusal);
        }
        Ok(CheckedContent {
            kind: StagedKind::File {
                media_type: media_type.to_owned(),
                label,
            },
            byte_size: bytes.len(),
            bytes,
        })
    }
}

fn extension(name: &str) -> Option<&str> {
    Path::new(name).extension().and_then(|ext| ext.to_str())
}

fn extension_label(name: &str) -> String {
    extension(name).map_or_else(|| "Text".to_owned(), str::to_uppercase)
}

fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

pub(super) fn check_image(
    format: SupportedImageFormat,
    bytes: &[u8],
) -> Result<CheckedContent, RefusalReason> {
    let image = validate_image_bytes(format, bytes).map_err(RefusalReason::Image)?;
    Ok(CheckedContent {
        kind: StagedKind::Image {
            format: image.format,
            width: image.width,
            height: image.height,
        },
        byte_size: image.byte_size,
        bytes: image.sanitized_bytes,
    })
}

fn unreadable(error: std::io::Error) -> RefusalReason {
    RefusalReason::Unreadable(error.to_string())
}

/// Reads `path` whole only once its type and size are known to fit.
pub(super) fn read_file(path: &Path, name: &str) -> Result<CheckedContent, RefusalReason> {
    // Asked before opening, which would wait forever on a pipe.
    let found = std::fs::metadata(path).map_err(unreadable)?;
    if found.is_dir() {
        return Err(RefusalReason::Folder);
    }
    if !found.is_file() {
        return Err(RefusalReason::NotRegular);
    }
    let mut file = std::fs::File::open(path).map_err(unreadable)?;
    let size = file.metadata().map_err(unreadable)?.len();
    let mut bytes = Vec::new();
    file.by_ref()
        .take(HEAD_BYTES)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    let file_type = FileType::of(name, &bytes)?;
    let max = file_type.max_bytes();
    if size > max as u64 {
        return Err(RefusalReason::TooLarge { max });
    }
    // The file can grow meanwhile, so the read has its own limit.
    let room = (max + 1).saturating_sub(bytes.len());
    file.take(room as u64)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() > max {
        return Err(RefusalReason::TooLarge { max });
    }
    file_type.check(name, bytes)
}

#[cfg(test)]
#[path = "kind_tests.rs"]
mod tests;
