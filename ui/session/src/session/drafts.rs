//! Composer and thread drafts: text, quotes and files together, saved on the device with every change.

use akort_client::{AkortStore, StoreSnapshot, next_draft_seq};
use gpui::{App, Context, EntityId, SharedString};

use super::DesktopSession;
use super::draft_book::ComposerContent;
use crate::composer::{attachments, citations, inputs};
use akort_ui_kit::text_input::TextInputEvent;

pub(super) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl DesktopSession {
    /// Draft text is owned by thread ID in the store so every window and pop-out shares it.
    pub fn set_composer_draft(&mut self, text: String, cx: &mut Context<Self>) {
        if let Some(thread) = self.coordinator_thread_id() {
            self.set_thread_draft(&thread, text, cx);
        } else {
            self.composer_draft = text;
            cx.notify();
        }
    }

    pub fn thread_draft(&self, thread_id: &str) -> String {
        if self.coordinator_thread_id().as_deref() == Some(thread_id) {
            return self.composer_draft.clone();
        }
        self.store
            .snapshot()
            .drafts
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn set_thread_draft(&mut self, thread_id: &str, text: String, cx: &mut Context<Self>) {
        self.put_draft_text(thread_id, text);
        self.note_draft(thread_id, cx);
        cx.notify();
    }

    pub(super) fn put_draft_text(&mut self, thread_id: &str, text: String) {
        self.store.set_draft(thread_id, &text);
        if self.coordinator_thread_id().as_deref() == Some(thread_id) {
            self.composer_draft = text;
        }
    }

    /// Changes the text from outside the inputs; every mounted composer of the thread shows it at once.
    pub(super) fn replace_draft_text(
        &mut self,
        thread_id: &str,
        text: String,
        cx: &mut Context<Self>,
    ) {
        self.put_draft_text(thread_id, text.clone());
        inputs::show_draft(thread_id, &text, cx);
    }

    /// Makes `draft` what the composer holds, unless it only differs in outer blanks.
    pub(crate) fn show_as_draft(&mut self, thread_id: &str, draft: &str, cx: &mut Context<Self>) {
        if self.thread_draft(thread_id).trim() != draft.trim() {
            self.put_draft_text(thread_id, draft.to_owned());
        }
        self.note_draft(thread_id, cx);
    }

    pub(super) fn composer_content(&self, thread_id: &str, cx: &App) -> ComposerContent {
        ComposerContent {
            text: self.thread_draft(thread_id),
            quotes: citations::snapshot_proto_citations_for_thread(thread_id, cx),
            files: attachments::draft_files(thread_id, cx),
        }
    }

    /// Gives a changed composer its next generation and saves it.
    pub(super) fn note_draft(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        if thread_id.is_empty() {
            return;
        }
        let content = self.composer_content(thread_id, cx);
        if self.draft_book.note(thread_id, content) {
            self.save_changed_draft(thread_id, cx);
        }
    }

    /// Queues what is not saved yet; while a message moves, its end does this.
    pub(super) fn save_changed_draft(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        let Some((seq, content)) = self.draft_book.take_unsaved(thread_id, now_ms()) else {
            return;
        };
        let was_too_long = self.draft_book.is_too_long(thread_id);
        let saved = self.store.save_draft(thread_id, seq, Some(content));
        if let Err(error) = &saved
            && !was_too_long
        {
            tracing::warn!(code = "draft_too_long", %error, thread = thread_id, "draft not saved");
        }
        if was_too_long != saved.is_err() {
            self.draft_book.set_too_long(thread_id, saved.is_err());
            cx.notify();
        }
    }

    /// Quotes and files change without the session, so each change of them is compared here.
    pub(super) fn note_extras(&mut self, cx: &mut Context<Self>) {
        self.follow_comments(cx);
        let mut threads = self.draft_book.threads_with_extras();
        threads.extend(citations::threads_with_quotes(cx).cloned());
        threads.extend(attachments::threads_with_files(cx).cloned());
        for thread_id in threads {
            self.note_draft(&thread_id, cx);
        }
    }

    /// Typing a comment changes its input only.
    fn follow_comments(&mut self, cx: &mut Context<Self>) {
        let comments = citations::comment_inputs(cx);
        let is_shown = |id: EntityId| comments.iter().any(|(_, input)| input.entity_id() == id);
        self.comment_inputs.retain(|id, _| is_shown(*id));
        for (thread_id, input) in comments {
            let id = input.entity_id();
            if self.comment_inputs.contains_key(&id) {
                continue;
            }
            let typed = cx.subscribe(&input, move |session, _, event: &TextInputEvent, cx| {
                if matches!(event, TextInputEvent::Change(_)) {
                    session.note_draft(&thread_id, cx);
                }
            });
            self.comment_inputs.insert(id, typed);
        }
    }

    /// Empties a composer after its command was accepted, if nothing in it changed since `generation`.
    pub(super) fn clear_accepted_command(
        &mut self,
        thread_id: &str,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if self.draft_book.generation(thread_id) == generation {
            self.replace_draft_text(thread_id, String::new(), cx);
            self.note_draft(thread_id, cx);
            cx.notify();
        }
    }

    /// Whether the message of `thread_id` is being saved; until that is done, its composer keeps it.
    pub fn is_saving_message(&self, thread_id: &str) -> bool {
        self.draft_book.is_sending(thread_id)
    }

    /// What the composer of `thread_id` has to say about its draft.
    pub fn draft_notices(&self, thread_id: &str) -> Vec<SharedString> {
        let lost = self.draft_book.lost_files(thread_id).iter();
        let mut notices: Vec<SharedString> = lost
            .map(|name| format!("`{name}` was not uploaded. Attach it again.").into())
            .collect();
        if self.draft_book.is_too_long(thread_id) {
            notices.push("This draft is too long to be saved on this device".into());
        }
        if let Some(reason) = &self.drafts_not_saved {
            notices.push(format!("Drafts are not being saved: {reason}").into());
        }
        notices
    }

    /// Removes the drafts of threads whose agent the host deleted since `previous`.
    pub(super) fn drop_gone_drafts(&mut self, previous: &StoreSnapshot, cx: &mut Context<Self>) {
        let (before, now) = (&previous.agents, &self.snapshot.agents);
        if std::sync::Arc::ptr_eq(before, now) || self.draft_book.threads().next().is_none() {
            return;
        }
        let deleted = before.iter().filter(|(id, _)| !now.contains_key(*id));
        let gone: Vec<String> = deleted
            .map(|(_, agent)| agent.thread_id.clone())
            .filter(|thread_id| self.draft_book.threads().any(|id| id == thread_id))
            .filter(|thread_id| self.snapshot.agent_by_thread(thread_id).is_none())
            .collect();
        for thread_id in gone {
            self.drop_draft(&thread_id, cx);
        }
    }

    fn drop_draft(&mut self, thread_id: &str, cx: &mut Context<Self>) {
        self.replace_draft_text(thread_id, String::new(), cx);
        citations::clear_thread(thread_id, cx);
        attachments::clear_staged_attachments(thread_id, cx);
        self.draft_book.forget(thread_id);
        if let Err(error) = self.store.save_draft(thread_id, next_draft_seq(), None) {
            tracing::warn!(code = "draft_not_removed", %error, thread = thread_id, "draft of a deleted thread stays");
        }
        cx.notify();
    }

    /// Appends `quote` to `mission_id`'s coordinator draft without clobbering another active mission.
    pub fn append_quote_for_mission(
        &mut self,
        mission_id: &str,
        quote: &str,
        cx: &mut Context<Self>,
    ) {
        apply_quote_for_mission(
            &self.store,
            &self.snapshot,
            &self.active_mission_id,
            &mut self.composer_draft,
            mission_id,
            quote,
        );
        if let Some(thread_id) = self.coordinator_thread_id_for_mission(mission_id) {
            self.note_draft(&thread_id, cx);
        }
        cx.notify();
    }
}

pub(super) fn coordinator_thread_id_in_snapshot(
    snapshot: &StoreSnapshot,
    mission_id: &str,
) -> Option<String> {
    let root = &snapshot.missions.get(mission_id)?.root_id;
    snapshot.agents.get(root).map(|a| a.thread_id.clone())
}

/// `added` below `current`, a blank line apart; a blank side is left out.
pub(super) fn join_drafts(current: String, added: String) -> String {
    if current.trim().is_empty() {
        added
    } else if added.trim().is_empty() {
        current
    } else {
        format!("{}\n\n{added}", current.trim_end())
    }
}

fn append_quote_text(existing: &str, quote: &str) -> String {
    if existing.trim().is_empty() {
        quote.to_owned()
    } else {
        format!("{} {quote}", existing.trim_end())
    }
}

pub(super) fn apply_quote_for_mission(
    store: &AkortStore,
    snapshot: &StoreSnapshot,
    active_mission_id: &str,
    composer_draft: &mut String,
    mission_id: &str,
    quote: &str,
) {
    let is_active = mission_id == active_mission_id;
    let coord_thread = coordinator_thread_id_in_snapshot(snapshot, mission_id);
    let store_draft = if is_active {
        None
    } else {
        coord_thread
            .as_deref()
            .and_then(|t| store.snapshot().drafts.get(t).cloned())
    };
    let existing = if is_active {
        composer_draft.as_str()
    } else {
        store_draft.as_deref().unwrap_or("")
    };
    let next = append_quote_text(existing, quote);
    if let Some(thread) = coord_thread {
        store.set_draft(&thread, &next);
    }
    if is_active {
        *composer_draft = next;
    }
}
