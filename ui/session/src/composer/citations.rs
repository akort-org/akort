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

fn citations_equal(a: &v1::MessageCitation, b: &v1::MessageCitation) -> bool {
    a.id == b.id
        && a.source_item_id == b.source_item_id
        && a.quoted_text == b.quoted_text
        && a.comment == b.comment
        && a.start_offset == b.start_offset
        && a.end_offset == b.end_offset
        && a.prefix == b.prefix
        && a.suffix == b.suffix
}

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
        let id = format!("assistant-quote-{}", entry.next_seq);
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

pub fn remove_matching_citations(thread_id: &str, submitted: &[v1::MessageCitation], cx: &mut App) {
    if submitted.is_empty() || !cx.has_global::<ComposerCitationsState>() {
        return;
    }
    let keep: Vec<bool> = cx
        .global::<ComposerCitationsState>()
        .citations_for_thread(thread_id)
        .iter()
        .map(|draft| {
            let live = draft.current_proto(cx);
            !submitted.iter().any(|sent| citations_equal(&live, sent))
        })
        .collect();
    if let Some(e) = cx
        .global_mut::<ComposerCitationsState>()
        .by_thread
        .get_mut(thread_id)
    {
        let mut iter = keep.into_iter();
        e.items.retain(|_| iter.next().unwrap_or(true));
    }
}

pub fn take_proto_citations_for_thread(thread_id: &str, cx: &mut App) -> Vec<v1::MessageCitation> {
    let protos = snapshot_proto_citations_for_thread(thread_id, cx);
    remove_matching_citations(thread_id, &protos, cx);
    protos
}

#[doc(hidden)]
pub fn clamp_comment(comment: &str) -> String {
    comment[..clamp_utf8_boundary(comment, MAX_CITATION_COMMENT_BYTES)].to_owned()
}

#[cfg(test)]
#[path = "citations_tests.rs"]
mod tests;
