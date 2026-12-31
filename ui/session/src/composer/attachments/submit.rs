//! Turns a composer draft into one submission: slash commands, attachment uploads, then the shared send path.

use super::*;
use crate::session::ComposerSubmission;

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
        let outbound = draft_quotes::outbound_text(draft);
        let command = delivery::parse_slash_command(&outbound);
        if command.is_some() && mode == v1::SendDeliveryMode::Steer {
            let refusal = "Cannot combine /clear with Steer — switch to Queue or Restart";
            session.report_failure(Failure::input(refusal).with_toast(), cx);
            return;
        }
        let (body, fresh_context) = match command {
            Some(delivery::ComposerSlashCommand::ClearOnly) => {
                delivery::set_slash_popup_dismissed(thread_id, false, cx);
                session.clear_context_from_composer(thread_id, draft.to_owned(), cx);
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
        let Some(submission) = session.begin_submission(thread_id, cx) else {
            return;
        };
        delivery::set_slash_popup_dismissed(thread_id, false, cx);
        session.show_as_draft(thread_id, draft, cx);
        let message = session.compose_all(thread_id, body.clone(), cx);
        let options = akort_client::SendOptions {
            citations: message.citations().to_vec(),
            delivery_mode: Some(mode),
            fresh_context,
            ..Default::default()
        };
        let target = target.clone();
        session.save_then_send(
            submission,
            message,
            cx,
            move |session, submission, files, cx| {
                Self::upload_and_dispatch(session, &target, submission, body, options, files, cx);
            },
        );
    }

    /// Runs only for a message that is saved as sent, so a stop in between loses nothing.
    fn upload_and_dispatch(
        session: &mut DesktopSession,
        target: &AgentTarget,
        submission: ComposerSubmission,
        body: String,
        mut options: akort_client::SendOptions,
        staged: Vec<Self>,
        cx: &mut Context<DesktopSession>,
    ) {
        if staged.is_empty() {
            session.dispatch_submission(submission, body, options, cx);
            return;
        }
        let thread_id = target.thread_id.clone();
        let mission_id = resolve_upload_mission_id(session, target);
        let request_id = submission.request_id.clone();
        cx.spawn(async move |this, cx| {
            let uploaded = upload_all(&this, staged, &request_id, &thread_id, mission_id, cx).await;
            let applied = this.update(cx, |session, cx| match uploaded {
                Ok(refs) => {
                    options.attachment_refs = refs;
                    session.dispatch_submission(submission, body, options, cx);
                }
                Err(reason) => {
                    session.abandon_submission(submission, &reason, cx);
                    report_upload_failure(session, reason, cx);
                }
            });
            if let Err(error) = applied {
                tracing::warn!(%error, request = %request_id, "session closed before its message was sent");
            }
        })
        .detach();
    }
}

fn report_upload_failure(
    session: &mut DesktopSession,
    reason: String,
    cx: &mut Context<DesktopSession>,
) {
    session.report_failure(
        Failure::action("Attachment upload failed", Some(reason)),
        cx,
    );
}

/// Uploads what is not uploaded yet, in order, and records each result on the message itself.
async fn upload_all(
    session: &gpui::WeakEntity<DesktopSession>,
    attachments: Vec<StagedComposerAttachment>,
    request_id: &str,
    thread_id: &str,
    mission_id: Option<String>,
    cx: &mut gpui::AsyncApp,
) -> Result<Vec<v1::Ref>, String> {
    let mut refs = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        if let Some(reference) = attachment.artifact_ref() {
            refs.push(reference.clone());
            continue;
        }
        let handle = session
            .update(cx, |session, _| {
                let rpc = session.store.upload_artifact(
                    attachment.kind.media_type(),
                    &sanitize_upload_filename(&attachment.name, &attachment.kind),
                    attachment.bytes().to_vec(),
                    Some(thread_id.to_owned()),
                    mission_id.clone(),
                );
                session.rt.spawn(rpc)
            })
            .map_err(|error| error.to_string())?;
        let outcome = handle.await;
        let result = session
            .update(cx, |session, _| {
                let sent = session.outgoing_attachment_mut(request_id, &attachment.id)?;
                Some(sent.finish_upload(outcome))
            })
            .map_err(|error| error.to_string())?;
        match result {
            Some(UploadApplyResult::Uploaded(reference)) => refs.push(reference),
            Some(UploadApplyResult::Failed(reason)) => return Err(reason),
            Some(UploadApplyResult::Stale) => return Err("the upload was cancelled".to_owned()),
            None => return Err("the message is no longer being sent".to_owned()),
        }
    }
    Ok(refs)
}
