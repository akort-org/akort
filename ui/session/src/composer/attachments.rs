//! Images staged beside a draft: reading, uploading, and sending them with the message.

mod intake;
mod submit;

pub use intake::{
    IncomingAttachment, ReadingAttachment, reading_attachments, remove_reading_attachment,
    stage_in_background, stage_pasted_image,
};

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{App, ClipboardEntry, Context, Global};

use super::{citations, delivery, draft_quotes};
use crate::session::{AgentTarget, DesktopSession};
use crate::v1;
use akort_ui_kit::images::decode::{
    self, DecodeError, MAX_IMAGE_BYTES, SupportedImageFormat, max_bytes_for_format,
};

pub const MAX_STAGED_ATTACHMENTS: usize = 8;
const MAX_UPLOAD_FILENAME_BYTES: usize = 512;

static NEXT_STAGED_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentUploadState {
    Pending,
    Uploading,
    Uploaded {
        artifact_ref: v1::Ref,
        sha256: String,
        size_bytes: u64,
    },
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct StagedComposerAttachment {
    pub id: String,
    pub name: String,
    pub format: SupportedImageFormat,
    pub width: u32,
    pub height: u32,
    pub byte_size: usize,
    bytes: Arc<Vec<u8>>,
    #[doc(hidden)]
    pub upload_state: AttachmentUploadState,
}

impl StagedComposerAttachment {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn is_pending(&self) -> bool {
        matches!(self.upload_state, AttachmentUploadState::Pending)
    }

    pub fn is_uploading(&self) -> bool {
        matches!(self.upload_state, AttachmentUploadState::Uploading)
    }

    pub fn is_uploaded(&self) -> bool {
        matches!(self.upload_state, AttachmentUploadState::Uploaded { .. })
    }

    pub fn is_failed(&self) -> bool {
        matches!(self.upload_state, AttachmentUploadState::Failed(_))
    }

    pub fn artifact_ref(&self) -> Option<&v1::Ref> {
        match &self.upload_state {
            AttachmentUploadState::Uploaded { artifact_ref, .. } => Some(artifact_ref),
            _ => None,
        }
    }

    pub fn upload_error(&self) -> Option<&str> {
        match &self.upload_state {
            AttachmentUploadState::Failed(err) => Some(err.as_str()),
            _ => None,
        }
    }

    pub fn upload_status_label(&self) -> &'static str {
        match self.upload_state {
            AttachmentUploadState::Pending => "Pending",
            AttachmentUploadState::Uploading => "Uploading…",
            AttachmentUploadState::Uploaded { .. } => "Ready",
            AttachmentUploadState::Failed(_) => "Retry",
        }
    }

    /// Records how its upload ended; the bytes are kept until the host has them.
    fn finish_upload(&mut self, outcome: UploadOutcome) -> UploadApplyResult {
        let reason = match outcome {
            Ok(Ok(response)) => match response.artifact_ref {
                Some(artifact_ref)
                    if artifact_ref.kind == "artifacts" && !artifact_ref.id.trim().is_empty() =>
                {
                    self.upload_state = AttachmentUploadState::Uploaded {
                        artifact_ref: artifact_ref.clone(),
                        sha256: response.sha256,
                        size_bytes: response.size_bytes,
                    };
                    self.bytes = Arc::new(Vec::new());
                    return UploadApplyResult::Uploaded(artifact_ref);
                }
                _ => "upload response missing valid artifact reference".to_owned(),
            },
            Ok(Err(error)) => error.to_string(),
            Err(join) if join.is_cancelled() => {
                self.upload_state = AttachmentUploadState::Pending;
                return UploadApplyResult::Stale;
            }
            Err(join) => join.to_string(),
        };
        self.upload_state = AttachmentUploadState::Failed(reason.clone());
        UploadApplyResult::Failed(reason)
    }

    pub fn start_uploads_for_target(
        session: &DesktopSession,
        target: &AgentTarget,
        cx: &mut Context<DesktopSession>,
    ) {
        let thread_id = target.thread_id.clone();
        let mission_id = resolve_upload_mission_id(session, target);
        struct PendingUploadWork {
            id: String,
            format: SupportedImageFormat,
            filename: String,
            bytes: Vec<u8>,
        }
        let (generation, pending) = {
            let state = cx.default_global::<ComposerAttachmentsState>();
            let generation = *state
                .upload_generations
                .entry(thread_id.clone())
                .or_insert(1);
            let Some(entries) = state.by_thread.get_mut(&thread_id) else {
                return;
            };
            let mut work = Vec::new();
            for entry in entries.iter_mut() {
                if matches!(entry.upload_state, AttachmentUploadState::Pending) {
                    entry.upload_state = AttachmentUploadState::Uploading;
                    let filename = sanitize_upload_filename(&entry.name, entry.format);
                    work.push(PendingUploadWork {
                        id: entry.id.clone(),
                        format: entry.format,
                        filename,
                        bytes: (*entry.bytes).clone(),
                    });
                }
            }
            (generation, work)
        };
        if pending.is_empty() {
            return;
        }
        cx.notify();

        for item in pending {
            let rpc = session.upload_artifact(
                item.format.media_type(),
                &item.filename,
                item.bytes,
                Some(thread_id.clone()),
                mission_id.clone(),
            );
            let handle = session.rt.spawn(rpc);
            cx.default_global::<ComposerAttachmentsState>()
                .active_uploads
                .entry(thread_id.clone())
                .or_default()
                .insert(item.id.clone(), handle.abort_handle());

            let tid = thread_id.clone();
            let aid = item.id;
            cx.spawn(async move |this, cx| {
                let outcome = handle.await;
                let _ = this.update(cx, |session, cx| {
                    let applied = apply_upload_outcome(&tid, &aid, generation, outcome, cx);
                    match applied {
                        UploadApplyResult::Uploaded(_) => cx.notify(),
                        UploadApplyResult::Failed(reason) => {
                            let message = format!("upload attachment: {reason}");
                            session.status_notice = None;
                            session.last_error = Some(message);
                            session.push_error_toast(
                                "Attachment upload failed",
                                Some(reason.into()),
                                cx,
                            );
                            cx.notify();
                        }
                        UploadApplyResult::Stale => {}
                    }
                });
            })
            .detach();
        }
    }

    pub fn retry_failed_upload(
        session: &DesktopSession,
        target: &AgentTarget,
        attachment_id: &str,
        cx: &mut Context<DesktopSession>,
    ) {
        let reset = {
            let state = cx.default_global::<ComposerAttachmentsState>();
            state
                .by_thread
                .get_mut(&target.thread_id)
                .and_then(|entries| entries.iter_mut().find(|e| e.id == attachment_id))
                .is_some_and(|entry| {
                    if matches!(entry.upload_state, AttachmentUploadState::Failed(_)) {
                        entry.upload_state = AttachmentUploadState::Pending;
                        true
                    } else {
                        false
                    }
                })
        };
        if reset {
            Self::start_uploads_for_target(session, target, cx);
        }
    }
}

type UploadOutcome =
    Result<Result<v1::UploadArtifactResponse, akort_client::ClientError>, tokio::task::JoinError>;

enum UploadApplyResult {
    Uploaded(v1::Ref),
    Failed(String),
    Stale,
}

fn apply_upload_outcome(
    thread_id: &str,
    attachment_id: &str,
    expected_gen: u64,
    outcome: UploadOutcome,
    cx: &mut App,
) -> UploadApplyResult {
    let state = cx.default_global::<ComposerAttachmentsState>();
    if let Some(handles) = state.active_uploads.get_mut(thread_id) {
        handles.remove(attachment_id);
        if handles.is_empty() {
            state.active_uploads.remove(thread_id);
        }
    }
    if state.upload_generations.get(thread_id).copied() != Some(expected_gen) {
        return UploadApplyResult::Stale;
    }
    let Some(entry) = state
        .by_thread
        .get_mut(thread_id)
        .and_then(|entries| entries.iter_mut().find(|entry| entry.id == attachment_id))
    else {
        return UploadApplyResult::Stale;
    };
    entry.finish_upload(outcome)
}

fn resolve_upload_mission_id(session: &DesktopSession, target: &AgentTarget) -> Option<String> {
    if !target.mission_id.is_empty() {
        return Some(target.mission_id.clone());
    }
    let by_agent = session.mission_id_for_agent(&target.agent_id);
    if !by_agent.is_empty() {
        return Some(by_agent);
    }
    (!session.active_mission_id.is_empty()).then(|| session.active_mission_id.clone())
}

fn sanitize_upload_filename(raw: &str, format: SupportedImageFormat) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace("..", "_");
    let trimmed = base.trim();
    if trimmed.is_empty() {
        return format!("attachment.{}", format.to_gpui_format().extension());
    }
    if trimmed.len() <= MAX_UPLOAD_FILENAME_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_UPLOAD_FILENAME_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let truncated = trimmed[..end].trim();
    if truncated.is_empty() {
        format!("attachment.{}", format.to_gpui_format().extension())
    } else {
        truncated.to_owned()
    }
}

#[derive(Default)]
pub struct ComposerAttachmentsState {
    by_thread: HashMap<String, Vec<StagedComposerAttachment>>,
    reading: HashMap<String, Vec<intake::ReadingEntry>>,
    upload_generations: HashMap<String, u64>,
    pub(super) active_uploads: HashMap<String, HashMap<String, tokio::task::AbortHandle>>,
}

impl Global for ComposerAttachmentsState {}

#[doc(hidden)]
pub fn cancel_uploads_for_thread(thread_id: &str, cx: &mut App) {
    let state = cx.default_global::<ComposerAttachmentsState>();
    let generation = state
        .upload_generations
        .entry(thread_id.to_owned())
        .or_insert(1);
    *generation = generation.wrapping_add(1).max(1);
    if let Some(handles) = state.active_uploads.remove(thread_id) {
        for (_, handle) in handles {
            handle.abort();
        }
    }
    if let Some(entries) = state.by_thread.get_mut(thread_id) {
        for entry in entries.iter_mut() {
            if matches!(entry.upload_state, AttachmentUploadState::Uploading) {
                entry.upload_state = AttachmentUploadState::Pending;
            }
        }
    }
}

fn next_staged_id() -> String {
    format!(
        "staged-att-{}",
        NEXT_STAGED_ID.fetch_add(1, Ordering::SeqCst)
    )
}

fn push_staged_attachment(
    thread_id: &str,
    validated: decode::ValidatedImage,
    fallback_name: String,
    cx: &mut App,
) -> Result<StagedComposerAttachment, DecodeError> {
    let state = cx.default_global::<ComposerAttachmentsState>();
    let entries = state.by_thread.entry(thread_id.to_owned()).or_default();
    if entries.len() >= MAX_STAGED_ATTACHMENTS {
        return Err(DecodeError::DecodeFailed(format!(
            "attachment limit of {MAX_STAGED_ATTACHMENTS} reached"
        )));
    }
    let id = next_staged_id();
    let attachment = StagedComposerAttachment {
        id,
        name: fallback_name,
        format: validated.format,
        width: validated.width,
        height: validated.height,
        byte_size: validated.byte_size,
        bytes: Arc::new(validated.sanitized_bytes),
        upload_state: AttachmentUploadState::Pending,
    };
    entries.push(attachment.clone());
    Ok(attachment)
}

pub fn staged_attachments(thread_id: &str, cx: &App) -> Vec<StagedComposerAttachment> {
    cx.try_global::<ComposerAttachmentsState>()
        .and_then(|state| state.by_thread.get(thread_id).cloned())
        .unwrap_or_default()
}

pub fn remove_staged_attachment(thread_id: &str, attachment_id: &str, cx: &mut App) {
    let state = cx.default_global::<ComposerAttachmentsState>();
    if let Some(handles) = state.active_uploads.get_mut(thread_id) {
        if let Some(handle) = handles.remove(attachment_id) {
            handle.abort();
        }
        if handles.is_empty() {
            state.active_uploads.remove(thread_id);
        }
    }
    if let Some(entries) = state.by_thread.get_mut(thread_id) {
        entries.retain(|entry| entry.id != attachment_id);
        if entries.is_empty() {
            state.by_thread.remove(thread_id);
        }
    }
}

/// Takes the staged attachments of a message being sent out of its composer.
fn take_staged_attachments(thread_id: &str, cx: &mut App) -> Vec<StagedComposerAttachment> {
    let state = cx.default_global::<ComposerAttachmentsState>();
    state.by_thread.remove(thread_id).unwrap_or_default()
}

/// Puts the attachments of an unsent message back in front of what is staged now.
pub(crate) fn restore_staged_attachments(
    thread_id: &str,
    mut taken: Vec<StagedComposerAttachment>,
    cx: &mut App,
) {
    if taken.is_empty() {
        return;
    }
    let state = cx.default_global::<ComposerAttachmentsState>();
    let entries = state.by_thread.entry(thread_id.to_owned()).or_default();
    taken.append(entries);
    *entries = taken;
}

pub fn clear_staged_attachments(thread_id: &str, cx: &mut App) {
    cancel_uploads_for_thread(thread_id, cx);
    let state = cx.default_global::<ComposerAttachmentsState>();
    state.by_thread.remove(thread_id);
    state.reading.remove(thread_id);
}
