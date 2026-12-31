//! Messages that were not sent: back into their composer, or kept as a row until the owner decides.

use std::collections::BTreeSet;

use akort_client::{ClientError, DraftContent, HeldMessage};
use gpui::{App, AppContext as _, Context};

use super::super::draft_book::ComposerContent;
use super::super::{DesktopSession, drafts::join_drafts, drafts::now_ms, failures::Failure};
use super::outgoing::{OutgoingMessage, Stage};
use crate::composer::attachments::{self, StagedComposerAttachment};
use crate::composer::{citations, delivery, draft_quotes};

impl OutgoingMessage {
    /// A message of an earlier run, as device storage kept it.
    fn from_stored(held: HeldMessage, stage: Stage) -> Self {
        let DraftContent {
            text,
            citations,
            attachments,
            edited_at_ms,
        } = held.content;
        let outbound = draft_quotes::outbound_text(&text);
        let body = match delivery::parse_slash_command(&outbound) {
            Some(delivery::ComposerSlashCommand::SendFresh { body }) => body,
            Some(delivery::ComposerSlashCommand::ClearOnly) | None => outbound,
        };
        let (attachments, lost_files) = attachments::from_stored(&attachments);
        Self {
            request_id: held.request_id,
            thread_id: held.thread_id,
            body,
            citations,
            attachments,
            lost_files,
            created_at: edited_at_ms / 1000,
            draft: text,
            stage,
        }
    }

    /// The whole draft in an empty composer, else the message below what is there.
    fn text_below(&self, current: String) -> String {
        if current.trim().is_empty() {
            self.draft.clone()
        } else {
            join_drafts(current, self.body.clone())
        }
    }

    /// What a composer that holds `current` holds with this message put back.
    fn added_to(&self, current: ComposerContent) -> ComposerContent {
        let mut quotes = current.quotes;
        quotes.extend(self.citations.iter().cloned());
        let own = self.attachments.iter();
        let mut files: Vec<_> = own.map(StagedComposerAttachment::draft_file).collect();
        files.extend(current.files);
        ComposerContent {
            text: self.text_below(current.text),
            quotes,
            files,
        }
    }
}

impl DesktopSession {
    /// Brings back what the last run left on this device: drafts, unsent messages and open requests.
    pub(in crate::session) fn restore_drafts(&mut self, cx: &mut Context<Self>) {
        let Some(stored) = self.store.take_loaded_drafts() else {
            return;
        };
        for (thread_id, draft) in stored.drafts {
            // Text typed since the start wins.
            if self.composer_content(&thread_id, cx).is_empty() {
                self.restore_draft(&thread_id, draft, cx);
            }
        }
        let open = stored.handed_over.into_iter();
        let open = open.map(|held| OutgoingMessage::from_stored(held, Stage::Unanswered));
        let unsent = stored.sending.into_iter();
        let unsent = unsent.map(|held| OutgoingMessage::from_stored(held, Stage::Unsent));
        let mut messages: Vec<_> = open.chain(unsent).collect();
        messages.sort_by(|a, b| a.request_id.cmp(&b.request_id));

        let mut seen = BTreeSet::new();
        let mut returning = Vec::new();
        for message in &messages {
            let is_unsent = matches!(message.stage, Stage::Unsent);
            if is_unsent && seen.insert(message.thread_id.clone()) {
                returning.push(message.request_id.clone());
            }
        }
        self.outgoing.0.extend(messages);
        for request_id in returning {
            self.return_if_empty(&request_id, cx);
        }
    }

    fn restore_draft(&mut self, thread_id: &str, draft: DraftContent, cx: &mut Context<Self>) {
        let (chips, lost) = attachments::from_stored(&draft.attachments);
        self.put_draft_text(thread_id, draft.text);
        citations::restore(thread_id, draft.citations, cx);
        attachments::restore_staged_attachments(thread_id, chips, cx);
        let content = self.composer_content(thread_id, cx);
        self.draft_book.adopt(thread_id, content, lost);
    }

    /// Gives an unsent message back: to an empty composer, else to its row in the conversation.
    pub(in crate::session) fn fail_outgoing(
        &mut self,
        request_id: &str,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(position) = self.outgoing.position(request_id) {
            self.outgoing.0[position].stage = Stage::Failed(reason.to_owned());
            self.return_if_empty(request_id, cx);
            cx.notify();
        }
    }

    fn return_if_empty(&mut self, request_id: &str, cx: &mut Context<Self>) {
        let Some(position) = self.outgoing.position(request_id) else {
            return;
        };
        let thread_id = &self.outgoing.0[position].thread_id;
        if !self.draft_book.is_moving(thread_id) && self.is_composer_empty(thread_id, cx) {
            self.return_to_composer(position, cx);
        }
    }

    /// "Put back" on an unsent message: adds it below what the composer holds now.
    #[doc(hidden)]
    pub fn put_back_outgoing(&mut self, request_id: &str, cx: &mut Context<Self>) {
        let Some(position) = self.unsent_position(request_id) else {
            return;
        };
        let message = &self.outgoing.0[position];
        let thread_id = &message.thread_id;
        if self.draft_book.is_moving(thread_id) {
            self.push_info_toast("Another message is still being saved…", None, cx);
            return;
        }
        let quotes = citations::snapshot_proto_citations_for_thread(thread_id, cx).len();
        let staged = attachments::staged_attachments(thread_id, cx).len()
            + attachments::reading_attachments(thread_id, cx).len();
        let blocked = if staged + message.attachments.len() > attachments::MAX_STAGED_ATTACHMENTS {
            Some("Too many attachments to put this message back")
        } else if quotes + message.citations.len() > akort_proto::MAX_CITATIONS_PER_MESSAGE {
            Some("Too many quotes to put this message back")
        } else {
            None
        };
        if let Some(title) = blocked {
            let detail = "Remove some from the composer first".into();
            self.push_info_toast(title, Some(detail), cx);
            return;
        }
        self.return_to_composer(position, cx);
    }

    /// "Dismiss" on an unsent message: the owner gives it up.
    #[doc(hidden)]
    pub fn dismiss_outgoing(&mut self, request_id: &str, cx: &mut Context<Self>) {
        let Some(position) = self.unsent_position(request_id) else {
            return;
        };
        let (thread_id, request_id) = (
            self.outgoing.0[position].thread_id.clone(),
            request_id.to_owned(),
        );
        let ended = cx.background_spawn(self.store.end_send(&thread_id, &request_id, None));
        cx.spawn(async move |this, cx| {
            let ended = ended.await;
            this.update(cx, |session, cx| match ended {
                Ok(()) => {
                    if let Some(position) = session.outgoing.position(&request_id) {
                        session.outgoing.0.remove(position);
                        cx.notify();
                    }
                }
                Err(error) => session.keep_unsent("Could not dismiss this message", &error, cx),
            })
            .ok();
        })
        .detach();
    }

    /// Saves the composer with the message in it; only once that is on the device does the message change places.
    fn return_to_composer(&mut self, position: usize, cx: &mut Context<Self>) {
        let message = &self.outgoing.0[position];
        let (thread_id, request_id) = (message.thread_id.clone(), message.request_id.clone());
        let merged = message.added_to(self.composer_content(&thread_id, cx));
        let mut lost = self.draft_book.lost_files(&thread_id).to_vec();
        lost.extend(message.lost_files.iter().cloned());
        let draft = merged.to_draft(&lost, now_ms());
        self.draft_book.begin_return(&thread_id);
        let ended = cx.background_spawn(self.store.end_send(&thread_id, &request_id, Some(draft)));
        cx.spawn(async move |this, cx| {
            let ended = ended.await;
            this.update(cx, |session, cx| {
                session.finish_return(&thread_id, &request_id, &merged, ended, cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn finish_return(
        &mut self,
        thread_id: &str,
        request_id: &str,
        merged: &ComposerContent,
        ended: Result<(), ClientError>,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = &ended {
            self.draft_book.end_return(thread_id, None);
            self.keep_unsent("Could not put this message back", error, cx);
        } else {
            if let Some(position) = self.outgoing.position(request_id) {
                let message = self.outgoing.0.remove(position);
                self.fill_composer(message, cx);
            }
            let content = self.composer_content(thread_id, cx);
            self.draft_book.note(thread_id, content);
            self.draft_book.end_return(thread_id, Some(merged));
        }
        self.save_changed_draft(thread_id, cx);
        cx.notify();
    }

    /// The row stays, on screen and on the device.
    fn keep_unsent(&mut self, title: &'static str, error: &ClientError, cx: &mut Context<Self>) {
        tracing::warn!(code = "unsent_message_not_moved", %error, "{title}");
        self.report_failure(Failure::action(title, Some(error.to_string())), cx);
    }

    fn unsent_position(&self, request_id: &str) -> Option<usize> {
        let position = self.outgoing.position(request_id)?;
        let stage = &self.outgoing.0[position].stage;
        matches!(stage, Stage::Failed(_) | Stage::Unsent).then_some(position)
    }

    fn is_composer_empty(&self, thread_id: &str, cx: &App) -> bool {
        let content = self.composer_content(thread_id, cx);
        content.text.trim().is_empty()
            && content.quotes.is_empty()
            && content.files.is_empty()
            && attachments::reading_attachments(thread_id, cx).is_empty()
    }

    fn fill_composer(&mut self, message: OutgoingMessage, cx: &mut Context<Self>) {
        let thread_id = message.thread_id.clone();
        let text = message.text_below(self.thread_draft(&thread_id));
        citations::restore(&thread_id, message.citations, cx);
        attachments::restore_staged_attachments(&thread_id, message.attachments, cx);
        self.draft_book.lose_files(&thread_id, message.lost_files);
        self.replace_draft_text(&thread_id, text, cx);
    }
}
