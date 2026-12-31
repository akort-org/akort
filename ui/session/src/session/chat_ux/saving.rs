//! A message is saved on the device before it leaves its composer; only then is anything uploaded or sent.

use akort_client::{ClientError, HeldMessage, v1::MessageCitation};
use gpui::{App, AppContext as _, Context};

use super::super::{
    DesktopSession, draft_book::ComposerContent, drafts::now_ms, failures::Failure,
};
use super::outgoing::{OutgoingMessage, Stage};
use super::submission::ComposerSubmission;
use crate::composer::attachments::{self, StagedComposerAttachment};
use crate::composer::citations;
use crate::open_chats;

/// What one click on Send takes out of a composer.
pub(crate) struct ComposedMessage {
    /// What is sent, which can leave out a command of the composer's own text.
    body: String,
    content: ComposerContent,
    attachments: Vec<StagedComposerAttachment>,
}

impl ComposedMessage {
    /// Text alone; quotes and files stay in the composer.
    pub(super) fn text_only(draft: String, body: String) -> Self {
        Self {
            body,
            content: ComposerContent {
                text: draft,
                ..Default::default()
            },
            attachments: Vec::new(),
        }
    }

    pub(crate) fn citations(&self) -> &[MessageCitation] {
        &self.content.quotes
    }
}

impl DesktopSession {
    /// Everything the composer of `thread_id` holds, to be sent as `body`.
    pub(crate) fn compose_all(&self, thread_id: &str, body: String, cx: &App) -> ComposedMessage {
        ComposedMessage {
            body,
            content: self.composer_content(thread_id, cx),
            attachments: attachments::staged_attachments(thread_id, cx),
        }
    }

    /// Saves `message` as sent, then moves it from the composer to the conversation and runs `send` with its files.
    pub(crate) fn save_then_send(
        &mut self,
        submission: ComposerSubmission,
        message: ComposedMessage,
        cx: &mut Context<Self>,
        send: impl FnOnce(
            &mut Self,
            ComposerSubmission,
            Vec<StagedComposerAttachment>,
            &mut Context<Self>,
        ) + 'static,
    ) {
        let thread_id = submission.thread_id().to_owned();
        self.draft_book
            .begin_send(&thread_id, &message.content.text);
        let saved = cx.background_spawn(self.store.begin_send(HeldMessage {
            request_id: submission.request_id.clone(),
            thread_id,
            content: message.content.to_draft(&[], now_ms()),
        }));
        cx.spawn(async move |this, cx| {
            let saved = saved.await;
            let request_id = submission.request_id.clone();
            let applied = this.update(cx, |session, cx| match saved {
                Ok(()) => {
                    let files = session.publish_outgoing(&submission, message, cx);
                    send(session, submission, files, cx);
                }
                Err(error) => session.keep_unsaved(submission, &error, cx),
            });
            if let Err(error) = applied {
                tracing::warn!(%error, request = %request_id, "session closed before its message was sent");
            }
        })
        .detach();
        cx.notify();
    }

    /// Shows a saved message as sent and takes exactly that out of its composers, in one frame.
    fn publish_outgoing(
        &mut self,
        submission: &ComposerSubmission,
        message: ComposedMessage,
        cx: &mut Context<Self>,
    ) -> Vec<StagedComposerAttachment> {
        let thread_id = submission.thread_id();
        let ComposedMessage {
            body,
            content,
            attachments,
        } = message;
        let rest = self.draft_book.take_sent(thread_id);
        citations::remove_sent_citations(thread_id, &content.quotes, cx);
        let attachments = attachments::take_sent(thread_id, attachments, cx);
        self.replace_draft_text(thread_id, rest.text, cx);
        let left = self.composer_content(thread_id, cx);
        self.draft_book.note(thread_id, left);
        self.draft_book.skip_empty_save(thread_id);
        self.save_changed_draft(thread_id, cx);
        if rest.is_text_left {
            let notice = "Your message was sent. You changed the text while it was being saved, so it is still here.";
            self.push_info_toast(notice, None, cx);
        }
        self.outgoing.0.push(OutgoingMessage {
            request_id: submission.request_id.clone(),
            thread_id: thread_id.to_owned(),
            body,
            citations: content.quotes,
            attachments: attachments.clone(),
            lost_files: Vec::new(),
            created_at: chrono::Utc::now().timestamp(),
            draft: content.text,
            stage: Stage::Sending,
        });
        open_chats::show_latest(thread_id, cx);
        cx.notify();
        attachments
    }

    /// Nothing was cleared, uploaded or sent: the composer still holds the message.
    fn keep_unsaved(
        &mut self,
        submission: ComposerSubmission,
        error: &ClientError,
        cx: &mut Context<Self>,
    ) {
        let thread_id = submission.thread_id().to_owned();
        drop(submission);
        self.draft_book.cancel_send(&thread_id);
        self.save_changed_draft(&thread_id, cx);
        tracing::warn!(code = "message_not_saved", %error, thread = %thread_id, "message not sent");
        let title = "Could not save this message on this device, so it was not sent";
        self.report_failure(Failure::action(title, Some(error.to_string())), cx);
    }
}
