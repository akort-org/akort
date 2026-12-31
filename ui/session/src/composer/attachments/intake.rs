//! Turns dropped, pasted and picked files into staged attachments off the UI thread, with a "Reading…" chip meanwhile.

use akort_ui_kit::images::decode::{DecodeError, SupportedImageFormat};
use tokio::sync::oneshot;

use super::kind::{check_image, read_file};
use super::*;

/// Fewer than the toasts shown at once, so no refusal pushes another out.
const MAX_REFUSAL_TOASTS: usize = 4;

/// One dropped, pasted or picked item that has not been read yet.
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

fn read_image(image: &gpui::Image) -> Result<CheckedContent, RefusalReason> {
    let format = gpui_format_to_supported(image.format).ok_or_else(|| {
        let format = image.format.extension().to_owned();
        RefusalReason::Image(DecodeError::UnsupportedFormat(format))
    })?;
    check_image(format, &image.bytes)
}

impl IncomingAttachment {
    /// What a clipboard item offers as attachments, unchecked; empty for plain text.
    pub fn from_clipboard(item: gpui::ClipboardItem) -> Vec<Self> {
        item.into_entries()
            .flat_map(|entry| match entry {
                ClipboardEntry::Image(image) => vec![Self::Image(image)],
                ClipboardEntry::ExternalPaths(paths) => {
                    paths.paths().iter().cloned().map(Self::File).collect()
                }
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

    fn read(&self, name: &str) -> Result<CheckedContent, RefusalReason> {
        match self {
            Self::Image(image) => read_image(image),
            Self::File(path) => read_file(path, name),
        }
    }
}

/// Validates and stages an in-memory image at once.
pub fn stage_pasted_image(
    thread_id: &str,
    image: &gpui::Image,
    cx: &mut App,
) -> Result<StagedComposerAttachment, AttachmentRefusal> {
    let name = pasted_image_name(image);
    match read_image(image) {
        Ok(content) => push_staged_attachment(thread_id, name, content, cx),
        Err(reason) => Err(AttachmentRefusal { name, reason }),
    }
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

/// Shows a message per refused file; past the first few, one message names all the others.
fn report_refusals(
    refusals: &[AttachmentRefusal],
    rejected_title: &'static str,
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) {
    let own = match refusals.len() {
        0..=MAX_REFUSAL_TOASTS => refusals.len(),
        _ => MAX_REFUSAL_TOASTS - 1,
    };
    let (own, others) = refusals.split_at(own);
    for refusal in own {
        session.push_error_toast(rejected_title, Some(refusal.to_string().into()), cx);
    }
    if !others.is_empty() {
        let named: Vec<String> = others.iter().map(ToString::to_string).collect();
        let detail = format!("{} more files: {}", others.len(), named.join("; "));
        session.push_error_toast(rejected_title, Some(detail.into()), cx);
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
            let name = item.display_name();
            let chip = ReadingAttachment {
                id: id.clone(),
                name: name.clone(),
            };
            let entry = ReadingEntry {
                chip,
                _wanted: wanted,
            };
            (entry, (id, name, item, removed))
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
        let mut refusals = Vec::new();
        for (id, name, item, removed) in queue {
            let thread_id = &target.thread_id;
            let Ok(has_room) = this.update(cx, |_, cx| has_room(thread_id, cx)) else {
                return;
            };
            let read = if has_room {
                let file_name = name.clone();
                let reading = cx
                    .background_executor()
                    .spawn(async move { item.read(&file_name) });
                match unless_removed(removed, reading).await {
                    Some(read) => read,
                    None => continue,
                }
            } else {
                Err(RefusalReason::LimitReached)
            };
            let landed = this.update(cx, |session, cx| {
                if remove_reading_attachment(&target.thread_id, &id, cx) {
                    refusals.extend(land(session, &target, name, read, cx));
                }
            });
            if landed.is_err() {
                return;
            }
        }
        let _ = this.update(cx, |session, cx| {
            report_refusals(&refusals, rejected_title, session, cx);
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

/// Stages what was read and starts its upload, or says why not.
fn land(
    session: &DesktopSession,
    target: &AgentTarget,
    name: String,
    read: Result<CheckedContent, RefusalReason>,
    cx: &mut Context<DesktopSession>,
) -> Option<AttachmentRefusal> {
    cx.notify();
    let staged = match read {
        Ok(content) => push_staged_attachment(&target.thread_id, name, content, cx),
        Err(reason) => Err(AttachmentRefusal { name, reason }),
    };
    match staged {
        Ok(_) => {
            StagedComposerAttachment::start_uploads_for_target(session, target, cx);
            None
        }
        Err(refusal) => Some(refusal),
    }
}

#[cfg(test)]
#[path = "intake_tests.rs"]
mod tests;
