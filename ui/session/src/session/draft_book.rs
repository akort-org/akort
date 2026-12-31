//! What each composer holds, how its changes are numbered, and what leaves it with a sent message.

use std::collections::{BTreeSet, HashMap};

use akort_client::{DraftAttachment, DraftContent, next_draft_seq};

use crate::composer::draft_quotes::{join_draft, split_draft};
use crate::v1;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FileUpload {
    Open,
    Failed,
    Done(Box<v1::Attachment>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct DraftFile {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) upload: FileUpload,
}

/// Text, quotes and files of one composer.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ComposerContent {
    pub(crate) text: String,
    pub(crate) quotes: Vec<v1::MessageCitation>,
    pub(crate) files: Vec<DraftFile>,
}

impl ComposerContent {
    pub(crate) fn is_empty(&self) -> bool {
        self.text.is_empty() && self.quotes.is_empty() && self.files.is_empty()
    }

    /// As device storage keeps it; `lost` names files whose upload an earlier run did not finish.
    pub(crate) fn to_draft(&self, lost: &[String], edited_at_ms: i64) -> DraftContent {
        let files = self.files.iter().map(|file| DraftAttachment {
            name: file.name.clone(),
            uploaded: match &file.upload {
                FileUpload::Done(uploaded) => Some((**uploaded).clone()),
                FileUpload::Open | FileUpload::Failed => None,
            },
        });
        let lost = lost.iter().map(|name| DraftAttachment {
            name: name.clone(),
            uploaded: None,
        });
        DraftContent {
            text: self.text.clone(),
            citations: self.quotes.clone(),
            attachments: files.chain(lost).collect(),
            edited_at_ms,
        }
    }
}

/// The part of a sent message that every change since the click has left in the composer.
struct Leaving {
    /// `None` once a change touched the sent text itself.
    text: Option<String>,
    markers: Vec<String>,
}

impl Leaving {
    fn new(sent: &str) -> Self {
        let (markers, body) = split_draft(sent);
        Self {
            text: Some(body),
            markers,
        }
    }

    fn follow(&mut self, draft: &str) {
        let (mut markers, body) = split_draft(draft);
        self.text.take_if(|sent| !body.starts_with(sent.as_str()));
        self.markers.retain(|sent| take_one(&mut markers, sent));
    }

    fn rest_of(self, draft: &str) -> SentRest {
        let (mut markers, body) = split_draft(draft);
        for sent in &self.markers {
            take_one(&mut markers, sent);
        }
        let typed = self
            .text
            .as_ref()
            .and_then(|sent| body.strip_prefix(sent.as_str()));
        SentRest {
            is_text_left: typed.is_none() && !body.is_empty(),
            text: join_draft(&markers, typed.unwrap_or(&body)),
        }
    }
}

fn take_one(markers: &mut Vec<String>, wanted: &str) -> bool {
    let at = markers.iter().position(|marker| marker == wanted);
    at.map(|at| markers.remove(at)).is_some()
}

/// What stays in the composer once a message has left it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SentRest {
    pub(crate) text: String,
    /// The owner changed the sent text while it was saved, so all of it stays.
    pub(crate) is_text_left: bool,
}

#[derive(Default)]
struct Draft {
    generation: u64,
    content: ComposerContent,
    lost_files: Vec<String>,
    leaving: Option<Leaving>,
    /// A message is on its way out of or back into this composer; no save starts meanwhile.
    is_moving: bool,
    is_unsaved: bool,
    is_too_long: bool,
}

/// One draft per thread; the numbers of its changes come from one counter for the whole process.
#[derive(Default)]
pub(crate) struct DraftBook(HashMap<String, Draft>);

impl DraftBook {
    fn entry(&mut self, thread_id: &str) -> &mut Draft {
        self.0.entry(thread_id.to_owned()).or_default()
    }

    /// Records what the composer holds now; `true` when that is a change, which gets a new generation.
    pub(crate) fn note(&mut self, thread_id: &str, content: ComposerContent) -> bool {
        let known = self.0.get(thread_id).map(|draft| &draft.content);
        if known.map_or(content.is_empty(), |known| *known == content) {
            return false;
        }
        let draft = self.entry(thread_id);
        draft.generation = next_draft_seq();
        draft.is_unsaved = true;
        if let Some(leaving) = &mut draft.leaving {
            leaving.follow(&content.text);
        }
        let is_attached = |name: &String| content.files.iter().any(|file| file.name == *name);
        draft.lost_files.retain(|name| !is_attached(name));
        if content.is_empty() {
            draft.lost_files.clear();
        }
        draft.content = content;
        true
    }

    /// Takes over a draft that device storage has already.
    pub(crate) fn adopt(&mut self, thread_id: &str, content: ComposerContent, lost: Vec<String>) {
        let draft = self.entry(thread_id);
        draft.generation = next_draft_seq();
        draft.content = content;
        draft.lost_files = lost;
        draft.is_unsaved = false;
    }

    pub(crate) fn generation(&self, thread_id: &str) -> u64 {
        self.0.get(thread_id).map_or(0, |draft| draft.generation)
    }

    /// What has to be saved now, once; nothing while a message moves.
    pub(crate) fn take_unsaved(
        &mut self,
        thread_id: &str,
        now_ms: i64,
    ) -> Option<(u64, DraftContent)> {
        let draft = self.0.get_mut(thread_id)?;
        if draft.is_moving || !std::mem::take(&mut draft.is_unsaved) {
            return None;
        }
        let content = draft.content.to_draft(&draft.lost_files, now_ms);
        Some((draft.generation, content))
    }

    /// The composer keeps the message until `take_sent` or `cancel_send`; `text` is its part of the draft.
    pub(crate) fn begin_send(&mut self, thread_id: &str, text: &str) {
        let draft = self.entry(thread_id);
        draft.is_moving = true;
        draft.leaving = Some(Leaving::new(text));
    }

    /// The message is saved as sent: what of the draft's text stays.
    pub(crate) fn take_sent(&mut self, thread_id: &str) -> SentRest {
        let draft = self.entry(thread_id);
        draft.is_moving = false;
        draft.is_too_long = false;
        draft.lost_files.clear();
        let text = draft.content.text.as_str();
        match draft.leaving.take() {
            Some(leaving) => leaving.rest_of(text),
            None => SentRest {
                text: text.to_owned(),
                is_text_left: false,
            },
        }
    }

    /// Saving the message as sent removed the stored draft, so an empty composer needs no write of its own.
    pub(crate) fn skip_empty_save(&mut self, thread_id: &str) {
        if let Some(draft) = self.0.get_mut(thread_id)
            && draft.content.is_empty()
        {
            draft.is_unsaved = false;
        }
    }

    pub(crate) fn cancel_send(&mut self, thread_id: &str) {
        if let Some(draft) = self.0.get_mut(thread_id) {
            draft.is_moving = false;
            draft.leaving = None;
        }
    }

    pub(crate) fn begin_return(&mut self, thread_id: &str) {
        self.entry(thread_id).is_moving = true;
    }

    /// `stored` is the draft that was saved with the message put back, or `None` when that failed.
    pub(crate) fn end_return(&mut self, thread_id: &str, stored: Option<&ComposerContent>) {
        let draft = self.entry(thread_id);
        draft.is_moving = false;
        if let Some(stored) = stored {
            draft.is_unsaved = draft.content != *stored;
            if draft.is_unsaved {
                // The write of `stored` was numbered after the last change, so that change needs a newer number.
                draft.generation = next_draft_seq();
            }
        }
    }

    pub(crate) fn is_moving(&self, thread_id: &str) -> bool {
        self.0.get(thread_id).is_some_and(|draft| draft.is_moving)
    }

    pub(crate) fn is_sending(&self, thread_id: &str) -> bool {
        let draft = self.0.get(thread_id);
        draft.is_some_and(|draft| draft.leaving.is_some())
    }

    pub(crate) fn lose_files(&mut self, thread_id: &str, names: Vec<String>) {
        if !names.is_empty() {
            self.entry(thread_id).lost_files.extend(names);
        }
    }

    pub(crate) fn lost_files(&self, thread_id: &str) -> &[String] {
        self.0
            .get(thread_id)
            .map_or(&[], |draft| draft.lost_files.as_slice())
    }

    pub(crate) fn set_too_long(&mut self, thread_id: &str, is_too_long: bool) {
        if let Some(draft) = self.0.get_mut(thread_id) {
            draft.is_too_long = is_too_long;
        }
    }

    pub(crate) fn is_too_long(&self, thread_id: &str) -> bool {
        self.0.get(thread_id).is_some_and(|draft| draft.is_too_long)
    }

    pub(crate) fn threads(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }

    /// Threads whose draft has quotes or files.
    pub(crate) fn threads_with_extras(&self) -> BTreeSet<String> {
        let with_extras = self.0.iter().filter(|(_, draft)| {
            !draft.content.quotes.is_empty() || !draft.content.files.is_empty()
        });
        with_extras.map(|(id, _)| id.clone()).collect()
    }

    pub(crate) fn forget(&mut self, thread_id: &str) {
        self.0.remove(thread_id);
    }
}

#[cfg(test)]
mod tests;
