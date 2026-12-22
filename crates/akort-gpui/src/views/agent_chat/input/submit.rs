//! Turns a composer draft into one submission: slash commands, staged uploads, then the shared send path.

use super::*;

enum AttachmentSource {
    Uploaded(v1::Ref),
    Staged {
        id: String,
        format: SupportedImageFormat,
        filename: String,
        bytes: Vec<u8>,
    },
}

struct UploadPlan {
    generation: u64,
    items: Vec<AttachmentSource>,
}

impl StagedComposerAttachment {
    pub fn submit_for_target(
        session: &mut DesktopSession,
        target: &AgentTarget,
        draft: &str,
        cx: &mut Context<DesktopSession>,
    ) {
        let mode = session.delivery_mode(&target.thread_id, cx);
        Self::submit_with_mode(session, target, draft, mode, cx);
    }

    pub fn steer_for_target(
        session: &mut DesktopSession,
        target: &AgentTarget,
        draft: &str,
        cx: &mut Context<DesktopSession>,
    ) {
        let mode = session.steer_delivery_mode();
        Self::submit_with_mode(session, target, draft, mode, cx);
    }

    fn submit_with_mode(
        session: &mut DesktopSession,
        target: &AgentTarget,
        draft: &str,
        mode: v1::SendDeliveryMode,
        cx: &mut Context<DesktopSession>,
    ) {
        let thread_id = target.thread_id.as_str();
        if session.retry_unanswered(thread_id, cx) {
            return;
        }
        let stored = session.thread_draft(thread_id);
        let expected = if stored.trim() == draft.trim() {
            stored
        } else {
            draft.to_owned()
        };
        let outbound = draft_quotes::outbound_text(draft);
        let command = delivery::parse_slash_command(&outbound);
        if command.is_some() && mode == v1::SendDeliveryMode::Steer {
            session.push_error_toast(
                "Cannot combine /clear with Steer — switch to Queue or Restart",
                None,
                cx,
            );
            return;
        }
        let (body, fresh_context) = match command {
            Some(delivery::ComposerSlashCommand::ClearOnly) => {
                delivery::set_slash_popup_dismissed(thread_id, false, cx);
                session.clear_context_from_composer(thread_id, expected, cx);
                return;
            }
            Some(delivery::ComposerSlashCommand::SendFresh { body }) => (body, true),
            None => (outbound, false),
        };
        let staged = staged_attachments(thread_id, cx);
        let reading = !reading_attachments(thread_id, cx).is_empty();
        if mode == v1::SendDeliveryMode::Steer && (reading || !staged.is_empty()) {
            session.push_info_toast(
                "Steer doesn't support attachments — use Send or remove staged attachments",
                None,
                cx,
            );
            return;
        }
        if reading {
            session.push_info_toast("Waiting for attachments to be read…", None, cx);
            return;
        }
        if staged.is_empty() && body.is_empty() {
            return;
        }
        if session.refuse_blocked_mode(thread_id, mode, cx) {
            return;
        }
        let Some(mut submission) = session.begin_submission(thread_id, expected, cx) else {
            return;
        };
        if staged.iter().any(Self::is_uploading) {
            session.push_info_toast("Waiting for attachments to finish uploading…", None, cx);
            return;
        }
        if let Some(failed) = staged.iter().find(|entry| entry.is_failed()) {
            let detail = failed
                .upload_error()
                .unwrap_or("Retry or remove failed attachments before sending");
            report_upload_failure(session, detail.to_owned(), cx);
            return;
        }
        delivery::set_slash_popup_dismissed(thread_id, false, cx);
        submission.citations = citations::snapshot_proto_citations_for_thread(thread_id, cx);
        submission.attachment_ids = staged.into_iter().map(|entry| entry.id).collect();
        let mut options = akort_client::SendOptions {
            citations: submission.citations.clone(),
            delivery_mode: Some(mode),
            fresh_context,
            ..Default::default()
        };
        if submission.attachment_ids.is_empty() {
            session.dispatch_submission(submission, body, options, cx);
            return;
        }

        let plan = plan_uploads(thread_id, &submission.attachment_ids, cx);
        let target = target.clone();
        let mission_id = resolve_upload_mission_id(session, &target);
        cx.spawn(async move |this, cx| {
            let generation = plan.generation;
            let uploaded = upload_all(&this, plan, &target.thread_id, mission_id, cx).await;
            let _ = this.update(cx, |session, cx| {
                let current = is_current_upload(
                    &target.thread_id,
                    generation,
                    &submission.attachment_ids,
                    cx,
                );
                match uploaded {
                    Some(refs) if current => {
                        options.attachment_refs = refs;
                        session.dispatch_submission(submission, body, options, cx);
                    }
                    _ => {
                        drop(submission);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}

fn report_upload_failure(
    session: &mut DesktopSession,
    reason: String,
    cx: &mut Context<DesktopSession>,
) {
    session.status_notice = None;
    session.last_error = Some(format!("upload attachment: {reason}"));
    session.push_error_toast("Attachment upload failed", Some(reason.into()), cx);
    cx.notify();
}

fn plan_uploads(thread_id: &str, ids: &[String], cx: &mut App) -> UploadPlan {
    let state = cx.default_global::<ComposerAttachmentsState>();
    let generation = *state
        .upload_generations
        .entry(thread_id.to_owned())
        .or_insert(1);
    let mut items = Vec::with_capacity(ids.len());
    for entry in state.by_thread.get_mut(thread_id).into_iter().flatten() {
        if !ids.contains(&entry.id) {
            continue;
        }
        match &entry.upload_state {
            AttachmentUploadState::Uploaded { artifact_ref, .. } => {
                items.push(AttachmentSource::Uploaded(artifact_ref.clone()));
            }
            AttachmentUploadState::Pending => {
                entry.upload_state = AttachmentUploadState::Uploading;
                items.push(AttachmentSource::Staged {
                    id: entry.id.clone(),
                    format: entry.format,
                    filename: sanitize_upload_filename(&entry.name, entry.format),
                    bytes: (*entry.bytes).clone(),
                });
            }
            AttachmentUploadState::Uploading | AttachmentUploadState::Failed(_) => {}
        }
    }
    UploadPlan { generation, items }
}

fn is_current_upload(thread_id: &str, generation: u64, ids: &[String], cx: &mut App) -> bool {
    let state = cx.default_global::<ComposerAttachmentsState>();
    let staged = state.by_thread.get(thread_id);
    state.upload_generations.get(thread_id) == Some(&generation)
        && ids
            .iter()
            .all(|id| staged.is_some_and(|entries| entries.iter().any(|entry| entry.id == *id)))
}

/// Uploads what is not uploaded yet, in order; `None` after a failure (reported) or a cancellation.
async fn upload_all(
    session: &gpui::WeakEntity<DesktopSession>,
    plan: UploadPlan,
    thread_id: &str,
    mission_id: Option<String>,
    cx: &mut gpui::AsyncApp,
) -> Option<Vec<v1::Ref>> {
    let generation = plan.generation;
    let mut refs = Vec::with_capacity(plan.items.len());
    for item in plan.items {
        let (id, format, filename, bytes) = match item {
            AttachmentSource::Uploaded(reference) => {
                refs.push(reference);
                continue;
            }
            AttachmentSource::Staged {
                id,
                format,
                filename,
                bytes,
            } => (id, format, filename, bytes),
        };
        let handle = session
            .update(cx, |session, cx| {
                let state = cx.default_global::<ComposerAttachmentsState>();
                if state.upload_generations.get(thread_id) != Some(&generation) {
                    return None;
                }
                let rpc = session.store.upload_artifact(
                    format.media_type(),
                    &filename,
                    bytes,
                    Some(thread_id.to_owned()),
                    mission_id.clone(),
                );
                let handle = session.rt.spawn(rpc);
                state
                    .active_uploads
                    .entry(thread_id.to_owned())
                    .or_default()
                    .insert(id.clone(), handle.abort_handle());
                Some(handle)
            })
            .ok()??;
        let outcome = handle.await;
        let reference = session
            .update(cx, |session, cx| {
                match apply_upload_outcome(thread_id, &id, generation, outcome, cx) {
                    UploadApplyResult::Uploaded(reference) => {
                        cx.notify();
                        Some(reference)
                    }
                    UploadApplyResult::Failed(reason) => {
                        report_upload_failure(session, reason, cx);
                        None
                    }
                    UploadApplyResult::Stale => None,
                }
            })
            .ok()??;
        refs.push(reference);
    }
    Some(refs)
}
