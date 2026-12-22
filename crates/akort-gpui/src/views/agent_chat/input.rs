//! Editable per-window, per-agent multi-line composer for inline and detached agent chat surfaces.

pub(super) mod staged;
mod view;

pub(crate) use staged::render_staged_handoff_pill;
use staged::render_staged_strip;
pub(super) use view::ROOMY_PANEL_W;
pub(crate) use view::render_composer;

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{
    AnyElement, App, ClickEvent, ClipboardEntry, Context, Entity, EntityId, ExternalPaths, Global,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, WindowId, div, px,
};

use crate::components;
use crate::layout::LayoutRects;
use crate::session::{
    AgentPresentation, AgentTarget, DesktopSession, HandoffContextMode, HandoffTiming,
    ReceiptOutcome, StagedHandoff, classify_receipt, resolve_agent_route_view,
};
use crate::text_input::{self, TextInput, TextInputConfig, TextInputEvent};
use crate::theme;
use crate::v1;
use crate::views::shortcuts::is_primary_mod;

use super::decode::{
    self, DecodeError, MAX_IMAGE_BYTES, SupportedImageFormat, max_bytes_for_format,
};
use super::{StopButtonSpec, citations, delivery, draft_quotes, links, stop_spec_for_session};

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
    upload_state: AttachmentUploadState,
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

    pub fn submit_for_target(
        session: &mut DesktopSession,
        target: &AgentTarget,
        text: &str,
        presentation: AgentPresentation,
        cx: &mut Context<DesktopSession>,
    ) {
        let mode = selected_delivery_mode(session, target, presentation, cx);
        Self::submit_for_target_with_mode(session, target, text, presentation, mode, cx);
    }

    fn submit_for_target_with_mode(
        session: &mut DesktopSession,
        target: &AgentTarget,
        text: &str,
        presentation: AgentPresentation,
        mode: v1::SendDeliveryMode,
        cx: &mut Context<DesktopSession>,
    ) {
        let trimmed = text.trim().to_owned();
        let thread_id = target.thread_id.clone();
        let current_draft = session.thread_draft(&thread_id);
        let expected_draft = if current_draft == text || current_draft.trim() == trimmed {
            current_draft
        } else {
            text.to_owned()
        };
        let (send_body, fresh_context) = match delivery::parse_slash_command(&trimmed) {
            Some(delivery::ComposerSlashCommand::ClearOnly) => {
                if mode == v1::SendDeliveryMode::Steer {
                    session.push_error_toast(
                        "Cannot combine /clear with Steer — switch to Queue or Restart",
                        None,
                        cx,
                    );
                    return;
                }
                delivery::set_slash_popup_dismissed(&thread_id, false, cx);
                session.clear_context_for_thread_with_draft(thread_id, Some(expected_draft), cx);
                return;
            }
            Some(delivery::ComposerSlashCommand::SendFresh { body }) => {
                if mode == v1::SendDeliveryMode::Steer {
                    session.push_error_toast(
                        "Cannot combine /clear with Steer — switch to Queue or Restart",
                        None,
                        cx,
                    );
                    return;
                }
                (body, true)
            }
            None => (trimmed.clone(), false),
        };
        let staged = staged_attachments(&thread_id, cx);
        if mode == v1::SendDeliveryMode::Steer && !staged.is_empty() {
            session.push_info_toast(
                "Steer doesn't support attachments — use Send or remove staged attachments",
                None,
                cx,
            );
            return;
        }

        if staged.is_empty() {
            if send_body.is_empty() {
                return;
            }
            delivery::set_slash_popup_dismissed(&thread_id, false, cx);
            let submitted_citations =
                citations::snapshot_proto_citations_for_thread(&thread_id, cx);
            let options = akort_client::SendOptions {
                citations: submitted_citations.clone(),
                delivery_mode: Some(mode),
                fresh_context,
                attachment_refs: Vec::new(),
            };
            session.send_message_with_ux_accepted(
                thread_id,
                send_body,
                options,
                Some(expected_draft),
                submitted_citations,
                cx,
            );
            return;
        }

        if cx
            .try_global::<ComposerAttachmentsState>()
            .is_some_and(|state| state.submitting_threads.contains(&thread_id))
        {
            return;
        }
        if staged.iter().any(Self::is_uploading) {
            session.push_info_toast("Waiting for attachments to finish uploading…", None, cx);
            return;
        }
        if let Some(failed) = staged.iter().find(|entry| entry.is_failed()) {
            let detail = failed
                .upload_error()
                .unwrap_or("Retry or remove failed attachments before sending");
            session.status_notice = None;
            session.last_error = Some(format!("upload attachment: {detail}"));
            session.push_error_toast(
                "Attachment upload failed",
                Some(detail.to_owned().into()),
                cx,
            );
            cx.notify();
            return;
        }

        let mission_id = resolve_upload_mission_id(session, target);
        let staged_ids: Vec<String> = staged.iter().map(|entry| entry.id.clone()).collect();
        let submitted_citations = citations::snapshot_proto_citations_for_thread(&thread_id, cx);

        enum SubmitPlanItem {
            Uploaded(v1::Ref),
            NeedsUpload {
                id: String,
                format: SupportedImageFormat,
                filename: String,
                bytes: Vec<u8>,
            },
        }

        let (generation, plan_items): (u64, Vec<SubmitPlanItem>) = {
            let state = cx.default_global::<ComposerAttachmentsState>();
            state.submitting_threads.insert(thread_id.clone());
            let generation = *state
                .upload_generations
                .entry(thread_id.clone())
                .or_insert(1);
            let mut items = Vec::with_capacity(staged_ids.len());
            if let Some(entries) = state.by_thread.get_mut(&thread_id) {
                for entry in entries.iter_mut() {
                    if !staged_ids.contains(&entry.id) {
                        continue;
                    }
                    match &entry.upload_state {
                        AttachmentUploadState::Uploaded { artifact_ref, .. } => {
                            items.push(SubmitPlanItem::Uploaded(artifact_ref.clone()));
                        }
                        AttachmentUploadState::Pending => {
                            entry.upload_state = AttachmentUploadState::Uploading;
                            items.push(SubmitPlanItem::NeedsUpload {
                                id: entry.id.clone(),
                                format: entry.format,
                                filename: sanitize_upload_filename(&entry.name, entry.format),
                                bytes: (*entry.bytes).clone(),
                            });
                        }
                        AttachmentUploadState::Uploading | AttachmentUploadState::Failed(_) => {}
                    }
                }
            }
            (generation, items)
        };
        cx.notify();

        let rt = session.rt.clone();
        let store = session.store.clone();
        let tid = thread_id.clone();
        cx.spawn(async move |this, cx| {
            let mut attachment_refs: Vec<v1::Ref> = Vec::with_capacity(plan_items.len());
            for item in plan_items {
                match item {
                    SubmitPlanItem::Uploaded(reference) => attachment_refs.push(reference),
                    SubmitPlanItem::NeedsUpload {
                        id,
                        format,
                        filename,
                        bytes,
                    } => {
                        let rpc = store.upload_artifact(
                            format.media_type(),
                            &filename,
                            bytes,
                            Some(tid.clone()),
                            mission_id.clone(),
                        );
                        let handle = rt.spawn(rpc);
                        let abort_handle = handle.abort_handle();
                        let registered = this
                            .update(cx, |_, cx| {
                                let state = cx.default_global::<ComposerAttachmentsState>();
                                if state.upload_generations.get(&tid).copied() != Some(generation) {
                                    abort_handle.abort();
                                    return false;
                                }
                                state
                                    .active_uploads
                                    .entry(tid.clone())
                                    .or_default()
                                    .insert(id.clone(), abort_handle);
                                true
                            })
                            .unwrap_or(false);
                        if !registered {
                            return;
                        }
                        let outcome = handle.await;
                        let uploaded_ref = this
                            .update(cx, |session, cx| {
                                match apply_upload_outcome(&tid, &id, generation, outcome, cx) {
                                    UploadApplyResult::Uploaded(reference) => {
                                        cx.notify();
                                        Ok(Some(reference))
                                    }
                                    UploadApplyResult::Failed(reason) => {
                                        cx.default_global::<ComposerAttachmentsState>()
                                            .submitting_threads
                                            .remove(&tid);
                                        session.status_notice = None;
                                        session.last_error =
                                            Some(format!("upload attachment: {reason}"));
                                        session.push_error_toast(
                                            "Attachment upload failed",
                                            Some(reason.into()),
                                            cx,
                                        );
                                        cx.notify();
                                        Err(())
                                    }
                                    UploadApplyResult::Stale => {
                                        cx.default_global::<ComposerAttachmentsState>()
                                            .submitting_threads
                                            .remove(&tid);
                                        Ok(None)
                                    }
                                }
                            })
                            .unwrap_or(Err(()));
                        match uploaded_ref {
                            Ok(Some(reference)) => attachment_refs.push(reference),
                            Ok(None) | Err(()) => return,
                        }
                    }
                }
            }

            let still_valid = this
                .update(cx, |_, cx| {
                    let state = cx.default_global::<ComposerAttachmentsState>();
                    let same_gen = state.upload_generations.get(&tid).copied() == Some(generation);
                    let all_present = state.by_thread.get(&tid).is_some_and(|entries| {
                        staged_ids
                            .iter()
                            .all(|id| entries.iter().any(|entry| entry.id == *id))
                    });
                    if !same_gen || !all_present {
                        state.submitting_threads.remove(&tid);
                        return false;
                    }
                    delivery::set_slash_popup_dismissed(&tid, false, cx);
                    true
                })
                .unwrap_or(false);
            if !still_valid {
                return;
            }

            let send_options = akort_client::SendOptions {
                citations: submitted_citations.clone(),
                delivery_mode: Some(mode),
                fresh_context,
                attachment_refs,
            };
            let send_rpc = store.send_message_with_options(&tid, &send_body, send_options);
            let send_outcome = rt.spawn(send_rpc).await;
            let _ = this.update(cx, |session, cx| {
                cx.default_global::<ComposerAttachmentsState>()
                    .submitting_threads
                    .remove(&tid);
                match send_outcome {
                    Ok(Ok(receipt)) => match classify_receipt("send with attachments", &receipt) {
                        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                            session.last_error = None;
                            if presentation == AgentPresentation::Inline
                                && session.inline_steer_armed
                            {
                                session.inline_steer_armed = false;
                            }
                            let state = cx.default_global::<ComposerAttachmentsState>();
                            if let Some(entries) = state.by_thread.get_mut(&tid) {
                                entries.retain(|entry| !staged_ids.contains(&entry.id));
                                if entries.is_empty() {
                                    state.by_thread.remove(&tid);
                                }
                            }
                            citations::remove_matching_citations(&tid, &submitted_citations, cx);
                            session.clear_thread_draft_if_unchanged(&tid, &expected_draft, cx);
                            clear_composer_inputs_if_unchanged(&tid, &expected_draft, cx);
                            crate::views::coordinator::clear_coordinator_inputs_if_unchanged(
                                &tid,
                                &expected_draft,
                                cx,
                            );
                        }
                        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                            tracing::warn!(
                                reason = %message,
                                action = "send with attachments",
                                "receipt rejected"
                            );
                            session.status_notice = None;
                            session.last_error = Some(message.clone());
                            session.push_error_toast(
                                "Failed to send attachments",
                                Some(message.into()),
                                cx,
                            );
                        }
                    },
                    Ok(Err(error)) => {
                        let message = format!("send with attachments: {error}");
                        tracing::warn!(%error, action = "send with attachments", "mutation failed");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(
                            "Failed to send attachments",
                            Some(message.into()),
                            cx,
                        );
                    }
                    Err(join) => {
                        let message = format!("send with attachments: {join}");
                        session.status_notice = None;
                        session.last_error = Some(message.clone());
                        session.push_error_toast(
                            "Failed to send attachments",
                            Some(message.into()),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn steer_for_target(
        session: &mut DesktopSession,
        target: &AgentTarget,
        text: &str,
        cx: &mut Context<DesktopSession>,
    ) {
        let mode = session.steer_delivery_mode();
        Self::submit_for_target_with_mode(
            session,
            target,
            text,
            AgentPresentation::Inline,
            mode,
            cx,
        );
    }
}

/// A context-menu "steer" request aimed at this thread's active turn; idle threads just send.
pub(super) fn steer_is_armed(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
) -> bool {
    presentation == AgentPresentation::Inline
        && session.inline_steer_armed
        && session
            .inline_agent
            .as_ref()
            .is_some_and(|inline| inline.thread_id == target.thread_id)
        && session.is_thread_running(&target.thread_id)
}

/// The mode the composer shows and that Send and Enter both perform.
pub(super) fn selected_delivery_mode(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    cx: &App,
) -> v1::SendDeliveryMode {
    if steer_is_armed(session, target, presentation) {
        return session.steer_delivery_mode();
    }
    let is_running = session.is_thread_running(&target.thread_id);
    delivery::effective_delivery_mode(&target.thread_id, is_running, cx)
}

enum UploadApplyResult {
    Uploaded(v1::Ref),
    Failed(String),
    Stale,
}

fn apply_upload_outcome(
    thread_id: &str,
    attachment_id: &str,
    expected_gen: u64,
    outcome: Result<
        Result<v1::UploadArtifactResponse, akort_client::ClientError>,
        tokio::task::JoinError,
    >,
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
    match outcome {
        Ok(Ok(response)) => match response.artifact_ref {
            Some(artifact_ref)
                if artifact_ref.kind == "artifacts" && !artifact_ref.id.trim().is_empty() =>
            {
                entry.upload_state = AttachmentUploadState::Uploaded {
                    artifact_ref: artifact_ref.clone(),
                    sha256: response.sha256,
                    size_bytes: response.size_bytes,
                };
                entry.bytes = Arc::new(Vec::new());
                UploadApplyResult::Uploaded(artifact_ref)
            }
            _ => {
                let reason = "upload response missing valid artifact reference".to_owned();
                entry.upload_state = AttachmentUploadState::Failed(reason.clone());
                UploadApplyResult::Failed(reason)
            }
        },
        Ok(Err(error)) => {
            let reason = error.to_string();
            entry.upload_state = AttachmentUploadState::Failed(reason.clone());
            UploadApplyResult::Failed(reason)
        }
        Err(join) => {
            if join.is_cancelled() {
                entry.upload_state = AttachmentUploadState::Pending;
                return UploadApplyResult::Stale;
            }
            let reason = join.to_string();
            entry.upload_state = AttachmentUploadState::Failed(reason.clone());
            UploadApplyResult::Failed(reason)
        }
    }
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
    upload_generations: HashMap<String, u64>,
    active_uploads: HashMap<String, HashMap<String, tokio::task::AbortHandle>>,
    submitting_threads: HashSet<String>,
}

impl Global for ComposerAttachmentsState {}

fn cancel_uploads_for_thread(thread_id: &str, cx: &mut App) {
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
    state.submitting_threads.remove(thread_id);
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

fn gpui_format_to_supported(format: gpui::ImageFormat) -> Option<SupportedImageFormat> {
    match format {
        gpui::ImageFormat::Png => Some(SupportedImageFormat::Png),
        gpui::ImageFormat::Jpeg => Some(SupportedImageFormat::Jpeg),
        gpui::ImageFormat::Webp => Some(SupportedImageFormat::Webp),
        gpui::ImageFormat::Svg => Some(SupportedImageFormat::Svg),
        _ => None,
    }
}

pub fn stage_pasted_image(
    thread_id: &str,
    image: &gpui::Image,
    cx: &mut App,
) -> Result<StagedComposerAttachment, DecodeError> {
    let format = gpui_format_to_supported(image.format).ok_or_else(|| {
        DecodeError::UnsupportedFormat(format!("{:?}", image.format).to_ascii_lowercase())
    })?;
    let validated = decode::validate_image_bytes(format, &image.bytes)?;
    let name = format!("pasted-image.{}", format.to_gpui_format().extension());
    push_staged_attachment(thread_id, validated, name, cx)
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

pub fn stage_dropped_paths(
    thread_id: &str,
    paths: &[PathBuf],
    cx: &mut App,
) -> Result<usize, DecodeError> {
    let mut staged = 0usize;
    for path in paths {
        if path.is_dir() {
            continue;
        }
        let extension_format = path
            .extension()
            .and_then(|ext| ext.to_str())
            .and_then(SupportedImageFormat::from_extension);
        let bytes = match read_bounded_file(path) {
            Ok(bytes) => bytes,
            Err(error) => {
                if extension_format.is_none() {
                    continue;
                }
                return Err(error);
            }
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
        let validated = decode::validate_image_bytes(format, &bytes)?;
        let name = path.file_name().map_or_else(
            || format!("image.{}", format.to_gpui_format().extension()),
            |n| n.to_string_lossy().to_string(),
        );
        push_staged_attachment(thread_id, validated, name, cx)?;
        staged += 1;
    }
    Ok(staged)
}

pub fn stage_clipboard_item(
    thread_id: &str,
    item: &gpui::ClipboardItem,
    cx: &mut App,
) -> Result<usize, DecodeError> {
    let mut staged = 0usize;
    for entry in item.entries() {
        match entry {
            ClipboardEntry::Image(image) => {
                stage_pasted_image(thread_id, image, cx)?;
                staged += 1;
            }
            ClipboardEntry::ExternalPaths(paths) => {
                let image_paths: Vec<PathBuf> = paths
                    .paths()
                    .iter()
                    .filter(|path| {
                        path.extension()
                            .and_then(|ext| ext.to_str())
                            .and_then(SupportedImageFormat::from_extension)
                            .is_some()
                            && !path.is_dir()
                    })
                    .cloned()
                    .collect();
                if !image_paths.is_empty() {
                    staged += stage_dropped_paths(thread_id, &image_paths, cx)?;
                }
            }
            ClipboardEntry::String(_) => {}
        }
    }
    Ok(staged)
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

pub fn clear_staged_attachments(thread_id: &str, cx: &mut App) {
    cancel_uploads_for_thread(thread_id, cx);
    cx.default_global::<ComposerAttachmentsState>()
        .by_thread
        .remove(thread_id);
}

pub(crate) fn composer_stop_spec(session: &DesktopSession, agent_id: &str) -> StopButtonSpec {
    stop_spec_for_session(session, agent_id)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ComposerKey {
    presentation: AgentPresentation,
    draft_key: String,
    thread_id: String,
}

#[derive(Default)]
struct AgentChatInputState {
    inputs: HashMap<ComposerKey, Entity<TextInput>>,
    subscriptions: HashMap<String, (EntityId, Subscription)>,
    last_synced_drafts: HashMap<String, String>,
}

impl Global for AgentChatInputState {}

pub(crate) fn composer_draft_key(
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    agent_id: &str,
) -> String {
    let pres_tag = match presentation {
        AgentPresentation::Inline => "inline",
        AgentPresentation::Detached => "detached",
    };
    match window_id {
        Some(id) => format!("agent-composer:{pres_tag}:{id:?}:{agent_id}"),
        None => format!("agent-composer:{pres_tag}:main:{agent_id}"),
    }
}

pub fn is_any_composer_focused(window: &Window, cx: &App) -> bool {
    cx.try_global::<AgentChatInputState>().is_some_and(|state| {
        state
            .inputs
            .values()
            .any(|entity| entity.read(cx).is_focused(window))
    })
}

pub fn is_any_composer_selecting(window: &Window, cx: &App) -> bool {
    cx.try_global::<AgentChatInputState>().is_some_and(|state| {
        state.inputs.values().any(|entity| {
            let ti = entity.read(cx);
            ti.is_focused(window) && !ti.selected_range().is_empty()
        })
    })
}

pub fn focus_composer_for_thread(thread_id: &str, window: &mut Window, cx: &mut App) -> bool {
    let input = cx.try_global::<AgentChatInputState>().and_then(|state| {
        state
            .inputs
            .iter()
            .find(|(k, _)| k.thread_id == thread_id)
            .map(|(_, entity)| entity.clone())
    });
    if let Some(input) = input {
        input.update(cx, |ti, cx| ti.focus(window, cx));
        return true;
    }
    false
}

pub(crate) fn clear_composer_inputs_if_unchanged(thread_id: &str, expected: &str, cx: &mut App) {
    let targets: Vec<(String, Entity<TextInput>)> = cx
        .try_global::<AgentChatInputState>()
        .map(|state| {
            state
                .inputs
                .iter()
                .filter(|(k, _)| k.thread_id == thread_id)
                .map(|(k, e)| (k.draft_key.clone(), e.clone()))
                .collect()
        })
        .unwrap_or_default();
    let (_, expected_body) = draft_quotes::split_draft(expected);
    for (draft_key, entity) in targets {
        if entity.read(cx).text() == expected_body {
            entity.update(cx, |ti, cx| ti.clear(cx));
            cx.default_global::<AgentChatInputState>()
                .last_synced_drafts
                .insert(draft_key, String::new());
        }
    }
}

pub fn prune_unmounted_composers(
    presentation: AgentPresentation,
    active_thread_id: Option<&str>,
    cx: &mut App,
) {
    let stale_keys: Vec<ComposerKey> = cx
        .try_global::<AgentChatInputState>()
        .map(|state| {
            state
                .inputs
                .keys()
                .filter(|key| {
                    key.presentation == presentation
                        && active_thread_id != Some(key.thread_id.as_str())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if !stale_keys.is_empty() {
        let state = cx.global_mut::<AgentChatInputState>();
        for key in &stale_keys {
            state.inputs.remove(key);
            state.subscriptions.remove(&key.draft_key);
            state.last_synced_drafts.remove(&key.draft_key);
        }
        if presentation == AgentPresentation::Inline && active_thread_id.is_none() {
            text_input::prune_text_inputs("agent-composer:inline:", None, cx);
        }
    }
    let mounted_threads: HashSet<String> = cx
        .try_global::<AgentChatInputState>()
        .map(|state| state.inputs.keys().map(|k| k.thread_id.clone()).collect())
        .unwrap_or_default();
    let stale_upload_threads: Vec<String> = cx
        .try_global::<ComposerAttachmentsState>()
        .map(|state| {
            state
                .active_uploads
                .keys()
                .filter(|tid| {
                    active_thread_id != Some(tid.as_str())
                        && !mounted_threads.contains(tid.as_str())
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for tid in stale_upload_threads {
        cancel_uploads_for_thread(&tid, cx);
    }
}

fn ensure_agent_composer_input(
    session: &DesktopSession,
    target: &AgentTarget,
    presentation: AgentPresentation,
    window_id: Option<WindowId>,
    placeholder: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> (String, Entity<TextInput>) {
    let draft_key = composer_draft_key(presentation, window_id, &target.agent_id);
    let mut config = TextInputConfig::composer(placeholder);
    config.font_size = theme::size::CONVERSATION + bump;
    config.line_height = 20.0 + bump;
    let input = text_input::input_for(&draft_key, config, cx);

    let composer_key = ComposerKey {
        presentation,
        draft_key: draft_key.clone(),
        thread_id: target.thread_id.clone(),
    };

    if presentation == AgentPresentation::Inline {
        let stale: Vec<ComposerKey> = cx
            .try_global::<AgentChatInputState>()
            .map(|state| {
                state
                    .inputs
                    .keys()
                    .filter(|k| k.presentation == AgentPresentation::Inline && *k != &composer_key)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        if !stale.is_empty() {
            let state = cx.global_mut::<AgentChatInputState>();
            for k in &stale {
                state.inputs.remove(k);
                state.subscriptions.remove(&k.draft_key);
                state.last_synced_drafts.remove(&k.draft_key);
            }
            let still_mounted: HashSet<String> = cx
                .try_global::<AgentChatInputState>()
                .map(|s| s.inputs.keys().map(|k| k.thread_id.clone()).collect())
                .unwrap_or_default();
            for k in stale {
                if k.thread_id != composer_key.thread_id && !still_mounted.contains(&k.thread_id) {
                    cancel_uploads_for_thread(&k.thread_id, cx);
                }
            }
        }
    }

    let ext_draft = session.thread_draft(&target.thread_id);
    let needs_sync = cx
        .try_global::<AgentChatInputState>()
        .and_then(|s| s.last_synced_drafts.get(&draft_key))
        .is_none_or(|prev| prev != &ext_draft);
    if needs_sync {
        let (_, body) = draft_quotes::split_draft(&ext_draft);
        input.update(cx, |ti, cx| ti.sync_external(&body, cx));
        cx.default_global::<AgentChatInputState>()
            .last_synced_drafts
            .insert(draft_key.clone(), ext_draft);
    }

    let entity_id = input.entity_id();
    let needs_sub = cx
        .try_global::<AgentChatInputState>()
        .and_then(|s| s.subscriptions.get(&draft_key))
        .is_none_or(|(id, _)| *id != entity_id);

    if needs_sub {
        let sub_target = target.clone();
        let sub_key = draft_key.clone();
        let sub = cx.subscribe(
            &input,
            move |session, entity, event: &TextInputEvent, cx| match event {
                TextInputEvent::Change(text) => {
                    delivery::set_slash_popup_dismissed(&sub_target.thread_id, false, cx);
                    let (draft, resync) =
                        draft_quotes::edited_draft(session, &sub_target.thread_id, text);
                    let synced = &mut cx
                        .default_global::<AgentChatInputState>()
                        .last_synced_drafts;
                    if resync {
                        synced.remove(&sub_key);
                    } else {
                        synced.insert(sub_key.clone(), draft.clone());
                    }
                    session.set_thread_draft(&sub_target.thread_id, draft, cx);
                }
                TextInputEvent::Submit => {
                    let current = draft_quotes::full_draft(
                        session,
                        &sub_target.thread_id,
                        entity.read(cx).text(),
                    );
                    StagedComposerAttachment::submit_for_target(
                        session,
                        &sub_target,
                        &current,
                        presentation,
                        cx,
                    );
                }
                TextInputEvent::SecondarySubmit => {
                    let current = draft_quotes::full_draft(
                        session,
                        &sub_target.thread_id,
                        entity.read(cx).text(),
                    );
                    StagedComposerAttachment::steer_for_target(session, &sub_target, &current, cx);
                }
                TextInputEvent::Tab(false) => {
                    let current = entity.read(cx).text().to_owned();
                    let dismissed = delivery::is_slash_popup_dismissed(&sub_target.thread_id, cx);
                    if delivery::should_show_slash_popup(&current, dismissed) {
                        let completed = "/clear ".to_owned();
                        entity.update(cx, |ti, cx| ti.set_text(completed.clone(), cx));
                        let completed =
                            draft_quotes::full_draft(session, &sub_target.thread_id, &completed);
                        cx.default_global::<AgentChatInputState>()
                            .last_synced_drafts
                            .insert(sub_key.clone(), completed.clone());
                        session.set_thread_draft(&sub_target.thread_id, completed, cx);
                    }
                }
                TextInputEvent::TertiarySubmit
                | TextInputEvent::Up
                | TextInputEvent::Down
                | TextInputEvent::Tab(true) => {}
            },
        );
        let state = cx.default_global::<AgentChatInputState>();
        state
            .subscriptions
            .insert(draft_key.clone(), (entity_id, sub));
    }

    cx.default_global::<AgentChatInputState>()
        .inputs
        .insert(composer_key, input.clone());

    (draft_key, input)
}

#[cfg(test)]
pub(crate) fn focus_handle_for_test(
    presentation: AgentPresentation,
    thread_id: &str,
    cx: &mut App,
) -> gpui::FocusHandle {
    use gpui::Focusable as _;
    if let Some(existing) = cx.try_global::<AgentChatInputState>().and_then(|state| {
        state
            .inputs
            .iter()
            .find(|(k, _)| k.presentation == presentation && k.thread_id == thread_id)
            .map(|(_, entity)| entity.focus_handle(cx))
    }) {
        return existing;
    }
    let draft_key = composer_draft_key(presentation, None, thread_id);
    let entity = text_input::input_for(&draft_key, TextInputConfig::composer("Message…"), cx);
    let handle = entity.focus_handle(cx);
    cx.default_global::<AgentChatInputState>().inputs.insert(
        ComposerKey {
            presentation,
            draft_key,
            thread_id: thread_id.to_owned(),
        },
        entity,
    );
    handle
}

#[cfg(test)]
pub(crate) fn tracked_composer_count_for_test(presentation: AgentPresentation, cx: &App) -> usize {
    cx.try_global::<AgentChatInputState>().map_or(0, |state| {
        state
            .inputs
            .keys()
            .filter(|k| k.presentation == presentation)
            .count()
    })
}
