//! Turns dropped and pasted files into staged attachments off the UI thread, with a "Reading…" chip meanwhile.

use std::io::Read as _;
use std::path::Path;

use tokio::sync::oneshot;

use super::*;

/// One dropped or pasted item that has not been read yet.
#[derive(Debug, Clone)]
pub enum IncomingAttachment {
    Image(gpui::Image),
    File(PathBuf),
}

/// Chip shown while an item is read; removing it drops the item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadingAttachment {
    pub id: String,
    pub name: String,
}

/// A chip and the read behind it: dropping the entry tells the intake to stop waiting.
#[derive(Debug)]
pub(super) struct ReadingEntry {
    chip: ReadingAttachment,
    _wanted: oneshot::Sender<()>,
}

struct ReadImage {
    image: decode::ValidatedImage,
    name: String,
}

fn path_format(path: &Path) -> Option<SupportedImageFormat> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .and_then(SupportedImageFormat::from_extension)
}

fn gpui_format_to_supported(format: gpui::ImageFormat) -> Option<SupportedImageFormat> {
    match format {
        gpui::ImageFormat::Png => Some(SupportedImageFormat::Png),
        gpui::ImageFormat::Jpeg => Some(SupportedImageFormat::Jpeg),
        gpui::ImageFormat::Webp => Some(SupportedImageFormat::Webp),
        gpui::ImageFormat::Svg => Some(SupportedImageFormat::Svg),
        _ => None,
    }
}

fn pasted_image_name(image: &gpui::Image) -> String {
    format!("pasted-image.{}", image.format.extension())
}

fn read_image(image: &gpui::Image) -> Result<ReadImage, DecodeError> {
    let format = gpui_format_to_supported(image.format).ok_or_else(|| {
        DecodeError::UnsupportedFormat(format!("{:?}", image.format).to_ascii_lowercase())
    })?;
    Ok(ReadImage {
        image: decode::validate_image_bytes(format, &image.bytes)?,
        name: pasted_image_name(image),
    })
}

fn read_bounded_file(path: &Path) -> Result<Vec<u8>, DecodeError> {
    let file = std::fs::File::open(path)
        .map_err(|err| DecodeError::DecodeFailed(format!("{}: {err}", path.display())))?;
    let mut buf = Vec::new();
    file.take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|err| DecodeError::DecodeFailed(format!("{}: {err}", path.display())))?;
    if buf.len() > MAX_IMAGE_BYTES {
        return Err(DecodeError::ByteCapExceeded {
            actual: buf.len(),
            max: MAX_IMAGE_BYTES,
        });
    }
    Ok(buf)
}

/// `Ok(None)` for a folder or an unreadable file that does not look like an image.
fn read_file(path: &Path) -> Result<Option<ReadImage>, DecodeError> {
    if path.is_dir() {
        return Ok(None);
    }
    let extension_format = path_format(path);
    let bytes = match read_bounded_file(path) {
        Ok(bytes) => bytes,
        Err(_) if extension_format.is_none() => return Ok(None),
        Err(error) => return Err(error),
    };
    let format = extension_format
        .or_else(|| SupportedImageFormat::sniff_magic(&bytes))
        .ok_or_else(|| {
            DecodeError::UnsupportedFormat(path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().to_string(),
            ))
        })?;
    let cap = max_bytes_for_format(format);
    if bytes.len() > cap {
        return Err(DecodeError::ByteCapExceeded {
            actual: bytes.len(),
            max: cap,
        });
    }
    let name = path.file_name().map_or_else(
        || format!("image.{}", format.to_gpui_format().extension()),
        |n| n.to_string_lossy().to_string(),
    );
    Ok(Some(ReadImage {
        image: decode::validate_image_bytes(format, &bytes)?,
        name,
    }))
}

impl IncomingAttachment {
    /// What a clipboard item offers as attachments, judged by name only; empty for plain text.
    pub fn from_clipboard(item: gpui::ClipboardItem) -> Vec<Self> {
        item.into_entries()
            .flat_map(|entry| match entry {
                ClipboardEntry::Image(image) => vec![Self::Image(image)],
                ClipboardEntry::ExternalPaths(paths) => paths
                    .paths()
                    .iter()
                    .filter(|path| path_format(path).is_some())
                    .cloned()
                    .map(Self::File)
                    .collect(),
                ClipboardEntry::String(_) => Vec::new(),
            })
            .collect()
    }

    fn display_name(&self) -> String {
        match self {
            Self::Image(image) => pasted_image_name(image),
            Self::File(path) => path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().to_string(),
            ),
        }
    }

    fn read(&self) -> Result<Option<ReadImage>, DecodeError> {
        match self {
            Self::Image(image) => read_image(image).map(Some),
            Self::File(path) => read_file(path),
        }
    }
}

/// Validates and stages an in-memory image at once.
pub fn stage_pasted_image(
    thread_id: &str,
    image: &gpui::Image,
    cx: &mut App,
) -> Result<StagedComposerAttachment, DecodeError> {
    let read = read_image(image)?;
    push_staged_attachment(thread_id, read.image, read.name, cx)
}

pub fn reading_attachments(thread_id: &str, cx: &App) -> Vec<ReadingAttachment> {
    cx.try_global::<ComposerAttachmentsState>()
        .and_then(|state| state.reading.get(thread_id))
        .map(|entries| entries.iter().map(|entry| entry.chip.clone()).collect())
        .unwrap_or_default()
}

/// Drops an item that is still being read; `false` when it already landed or was removed.
pub fn remove_reading_attachment(thread_id: &str, reading_id: &str, cx: &mut App) -> bool {
    let state = cx.default_global::<ComposerAttachmentsState>();
    let Some(entries) = state.reading.get_mut(thread_id) else {
        return false;
    };
    let before = entries.len();
    entries.retain(|entry| entry.chip.id != reading_id);
    let removed = entries.len() < before;
    if entries.is_empty() {
        state.reading.remove(thread_id);
    }
    removed
}

/// What came of one drop or paste, reported once all of it is read.
#[derive(Default)]
struct IntakeOutcome {
    staged: usize,
    skipped: usize,
    errors: Vec<DecodeError>,
}

impl IntakeOutcome {
    fn report(
        self,
        rejected_title: &'static str,
        session: &mut DesktopSession,
        cx: &mut Context<DesktopSession>,
    ) {
        if let Some(first) = self.errors.first() {
            let detail = match self.errors.len() {
                1 => first.to_string(),
                n => format!("{first} (and {} more)", n - 1),
            };
            session.push_error_toast(rejected_title, Some(detail.into()), cx);
        } else if self.staged == 0 && self.skipped > 0 {
            session.push_info_toast(
                "Nothing to attach",
                Some("Folders and unreadable files are skipped".into()),
                cx,
            );
        }
    }
}

/// Shows a chip per item at once, then reads them in order and stages each on `target`'s thread.
pub fn stage_in_background(
    target: &AgentTarget,
    items: Vec<IncomingAttachment>,
    rejected_title: &'static str,
    cx: &mut Context<DesktopSession>,
) {
    if items.is_empty() {
        return;
    }
    let (entries, queue): (Vec<_>, Vec<_>) = items
        .into_iter()
        .map(|item| {
            let (wanted, removed) = oneshot::channel();
            let id = next_staged_id();
            let chip = ReadingAttachment {
                id: id.clone(),
                name: item.display_name(),
            };
            let entry = ReadingEntry {
                chip,
                _wanted: wanted,
            };
            (entry, (id, item, removed))
        })
        .unzip();
    cx.default_global::<ComposerAttachmentsState>()
        .reading
        .entry(target.thread_id.clone())
        .or_default()
        .extend(entries);
    cx.notify();

    let target = target.clone();
    cx.spawn(async move |this, cx| {
        let mut outcome = IntakeOutcome::default();
        let ids: Vec<String> = queue.iter().map(|(id, ..)| id.clone()).collect();
        for (id, item, removed) in queue {
            let read = async {
                cx.background_executor()
                    .spawn(async move { item.read() })
                    .await
            };
            let Some(read) = unless_removed(removed, read).await else {
                continue;
            };
            let landed = this.update(cx, |session, cx| {
                if remove_reading_attachment(&target.thread_id, &id, cx) {
                    land(session, &target, read, &mut outcome, cx)
                } else {
                    Landing::Continue
                }
            });
            match landed {
                Ok(Landing::Continue) => {}
                Ok(Landing::Full) => break,
                Err(_) => return,
            }
        }
        let _ = this.update(cx, |session, cx| {
            for id in &ids {
                remove_reading_attachment(&target.thread_id, id, cx);
            }
            outcome.report(rejected_title, session, cx);
            cx.notify();
        });
    })
    .detach();
}

/// `None` once the chip is removed, even while a stalled disk still holds the read.
async fn unless_removed<T>(
    removed: oneshot::Receiver<()>,
    read: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = removed => None,
        read = read => Some(read),
    }
}

enum Landing {
    Continue,
    /// The thread holds as many attachments as it may; the rest of the batch is not read.
    Full,
}

fn land(
    session: &DesktopSession,
    target: &AgentTarget,
    read: Result<Option<ReadImage>, DecodeError>,
    outcome: &mut IntakeOutcome,
    cx: &mut Context<DesktopSession>,
) -> Landing {
    cx.notify();
    let read = match read {
        Ok(Some(read)) => read,
        Ok(None) => {
            outcome.skipped += 1;
            return Landing::Continue;
        }
        Err(error) => {
            outcome.errors.push(error);
            return Landing::Continue;
        }
    };
    match push_staged_attachment(&target.thread_id, read.image, read.name, cx) {
        Ok(_) => {
            outcome.staged += 1;
            StagedComposerAttachment::start_uploads_for_target(session, target, cx);
            Landing::Continue
        }
        Err(limit) => {
            outcome.errors.push(limit);
            Landing::Full
        }
    }
}

#[cfg(test)]
#[path = "intake_tests.rs"]
mod tests;
