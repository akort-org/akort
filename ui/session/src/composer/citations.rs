//! The passages of a conversation quoted in a draft, with their comments.

use std::collections::HashMap;

use akort_proto::{MAX_CITATION_COMMENT_BYTES, MAX_CITATIONS_PER_MESSAGE};
use gpui::{App, Entity, Global};

use crate::v1;
use akort_ui_kit::text_input::{TextInput, clamp_utf8_boundary};

#[derive(Clone)]
pub struct DraftCitation {
    pub id: String,
    pub source_item_id: String,
    pub quoted_text: String,
    pub comment: String,
    pub start_offset: u32,
    pub end_offset: u32,
    pub prefix: String,
    pub suffix: String,
    pub comment_input: Option<Entity<TextInput>>,
}

impl DraftCitation {
    fn to_proto(&self, comment: &str) -> v1::MessageCitation {
        v1::MessageCitation {
            id: self.id.clone(),
            source_item_id: self.source_item_id.clone(),
            quoted_text: self.quoted_text.clone(),
            comment: clamp_comment(comment),
            start_offset: self.start_offset,
            end_offset: self.end_offset,
            prefix: self.prefix.clone(),
            suffix: self.suffix.clone(),
        }
    }

    fn current_proto(&self, cx: &App) -> v1::MessageCitation {
        let live = self.comment_input.as_ref().map(|e| e.read(cx).text());
        self.to_proto(live.unwrap_or(&self.comment))
    }
}

/// How a quote is named in its draft: this, then its number.
const QUOTE_ID_PREFIX: &str = "assistant-quote-";

pub struct ThreadDraftCitations {
    pub next_seq: u32,
    pub items: Vec<DraftCitation>,
}

impl Default for ThreadDraftCitations {
    fn default() -> Self {
        Self {
            next_seq: 1,
            items: Vec::new(),
        }
    }
}

#[derive(Default)]
pub struct ComposerCitationsState {
    pub by_thread: HashMap<String, ThreadDraftCitations>,
}

impl Global for ComposerCitationsState {}

impl ComposerCitationsState {
    pub fn attach_citation(&mut self, thread_id: &str, c: v1::MessageCitation) -> Option<String> {
        let entry = self.by_thread.entry(thread_id.to_owned()).or_default();
        if entry.items.len() >= MAX_CITATIONS_PER_MESSAGE {
            return None;
        }
        let id = format!("{QUOTE_ID_PREFIX}{}", entry.next_seq);
        entry.next_seq = entry.next_seq.saturating_add(1);
        entry.items.push(DraftCitation {
            id: id.clone(),
            source_item_id: c.source_item_id,
            quoted_text: c.quoted_text,
            comment: clamp_comment(&c.comment),
            start_offset: c.start_offset,
            end_offset: c.end_offset,
            prefix: c.prefix,
            suffix: c.suffix,
            comment_input: None,
        });
        Some(id)
    }

    /// Puts a quote back under its own ID, which the message text may name, unless that is taken.
    pub(crate) fn restore(&mut self, thread_id: &str, c: v1::MessageCitation) {
        let entry = self.by_thread.entry(thread_id.to_owned()).or_default();
        if entry.items.iter().any(|item| item.id == c.id) {
            self.attach_citation(thread_id, c);
            return;
        }
        let number = c.id.strip_prefix(QUOTE_ID_PREFIX);
        if let Some(number) = number.and_then(|number| number.parse::<u32>().ok()) {
            entry.next_seq = entry.next_seq.max(number.saturating_add(1));
        }
        entry.items.push(DraftCitation {
            id: c.id,
            source_item_id: c.source_item_id,
            quoted_text: c.quoted_text,
            comment: c.comment,
            start_offset: c.start_offset,
            end_offset: c.end_offset,
            prefix: c.prefix,
            suffix: c.suffix,
            comment_input: None,
        });
    }

    pub fn remove_citation(&mut self, thread_id: &str, citation_id: &str) -> bool {
        self.by_thread.get_mut(thread_id).is_some_and(|e| {
            let n = e.items.len();
            e.items.retain(|i| i.id != citation_id);
            e.items.len() != n
        })
    }

    pub fn set_comment(&mut self, thread_id: &str, citation_id: &str, comment: String) -> bool {
        self.by_thread
            .get_mut(thread_id)
            .and_then(|e| e.items.iter_mut().find(|i| i.id == citation_id))
            .is_some_and(|i| {
                i.comment = clamp_comment(&comment);
                true
            })
    }

    pub fn take_proto_citations(&mut self, thread_id: &str) -> Vec<v1::MessageCitation> {
        self.by_thread.remove(thread_id).map_or_else(Vec::new, |e| {
            e.items
                .into_iter()
                .map(|i| i.to_proto(&i.comment))
                .collect()
        })
    }

    pub fn clear_thread(&mut self, thread_id: &str) {
        self.by_thread.remove(thread_id);
    }

    pub fn citations_for_thread(&self, thread_id: &str) -> &[DraftCitation] {
        self.by_thread
            .get(thread_id)
            .map_or(&[], |e| e.items.as_slice())
    }

    #[doc(hidden)]
    pub fn item_mut(&mut self, thread_id: &str, idx: usize) -> Option<&mut DraftCitation> {
        self.by_thread.get_mut(thread_id)?.items.get_mut(idx)
    }
}

pub fn snapshot_proto_citations_for_thread(thread_id: &str, cx: &App) -> Vec<v1::MessageCitation> {
    let Some(state) = cx.try_global::<ComposerCitationsState>() else {
        return Vec::new();
    };
    state
        .citations_for_thread(thread_id)
        .iter()
        .map(|i| i.current_proto(cx))
        .collect()
}

pub(crate) fn restore(thread_id: &str, citations: Vec<v1::MessageCitation>, cx: &mut App) {
    if citations.is_empty() {
        return;
    }
    let state = cx.default_global::<ComposerCitationsState>();
    for citation in citations {
        state.restore(thread_id, citation);
    }
}

pub(crate) fn clear_thread(thread_id: &str, cx: &mut App) {
    if cx.has_global::<ComposerCitationsState>() {
        cx.global_mut::<ComposerCitationsState>()
            .clear_thread(thread_id);
    }
}

fn quoted_threads(cx: &App) -> impl Iterator<Item = (&String, &ThreadDraftCitations)> {
    let state = cx.try_global::<ComposerCitationsState>();
    let threads = state.into_iter().flat_map(|state| &state.by_thread);
    threads.filter(|(_, draft)| !draft.items.is_empty())
}

pub(crate) fn threads_with_quotes(cx: &App) -> impl Iterator<Item = &String> {
    quoted_threads(cx).map(|(thread_id, _)| thread_id)
}

/// The comment input of every quote that was drawn, with its thread.
pub(crate) fn comment_inputs(cx: &App) -> Vec<(String, Entity<TextInput>)> {
    let quotes = quoted_threads(cx)
        .flat_map(|(thread_id, draft)| draft.items.iter().map(move |item| (thread_id, item)));
    quotes
        .filter_map(|(thread_id, item)| Some((thread_id.clone(), item.comment_input.clone()?)))
        .collect()
}

/// Takes the quotes of a message that was saved as sent out of its composer.
pub(crate) fn remove_sent_citations(thread_id: &str, sent: &[v1::MessageCitation], cx: &mut App) {
    if sent.is_empty() {
        return;
    }
    let state = cx.default_global::<ComposerCitationsState>();
    for citation in sent {
        state.remove_citation(thread_id, &citation.id);
    }
}

#[doc(hidden)]
pub fn clamp_comment(comment: &str) -> String {
    comment[..clamp_utf8_boundary(comment, MAX_CITATION_COMMENT_BYTES)].to_owned()
}

#[cfg(test)]
#[path = "citations_tests.rs"]
mod tests;
