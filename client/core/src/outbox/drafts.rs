//! Where a message is on the device: in a composer, being sent, or with the outbox. The same rules for every storage.

use std::collections::{BTreeMap, BTreeSet};

use prost::Message;

use super::{DraftContent, DraftOp, HeldMessage, LocalBatch, LocalState};
use crate::{ClientError, v1};

/// The most one stored draft may take, quotes and files included.
pub const MAX_DRAFT_BYTES: usize = 256 * 1024;
const MAX_DRAFTS: usize = 200;
const MAX_DRAFTS_BYTES: usize = 2 * 1024 * 1024;

/// The number of the last draft write of each thread; kept in memory only, beside the stored state.
#[derive(Debug, Clone, Default)]
pub struct DraftFence(BTreeMap<String, u64>);

impl DraftFence {
    /// Whether `seq` is newer than every draft write of the thread so far; if so it is the last one now.
    fn admit(&mut self, thread_id: &str, seq: u64) -> bool {
        let last = self.0.entry(thread_id.to_owned()).or_default();
        let is_newer = seq > *last;
        *last = seq.max(*last);
        is_newer
    }
}

impl DraftContent {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.citations.is_empty() && self.attachments.is_empty()
    }

    /// The size that counts against `MAX_DRAFT_BYTES`.
    pub fn byte_size(&self) -> usize {
        let quotes = self.citations.iter().map(Message::encoded_len);
        let files = self.attachments.iter().map(|file| {
            let uploaded = file.uploaded.as_ref().map_or(0, Message::encoded_len);
            file.name.len() + uploaded
        });
        self.text.len() + quotes.sum::<usize>() + files.sum::<usize>()
    }

    pub(crate) fn check_size(&self) -> Result<(), ClientError> {
        let size = self.byte_size();
        if size <= MAX_DRAFT_BYTES {
            return Ok(());
        }
        Err(ClientError::InvalidArgument(format!(
            "the draft is too long to be saved: {size} bytes (max {MAX_DRAFT_BYTES})"
        )))
    }
}

impl LocalState {
    /// Applies the draft writes of `batch` and moves messages along with its outbox changes; an error changes nothing.
    pub fn move_messages(
        &mut self,
        fence: &mut DraftFence,
        batch: &LocalBatch,
    ) -> Result<bool, ClientError> {
        for op in &batch.draft_ops {
            self.check_draft_op(op)?;
        }
        let mut changed = false;
        let mut saved = BTreeSet::new();
        for op in &batch.draft_ops {
            match op {
                DraftOp::Save {
                    thread_id,
                    seq,
                    content,
                } => {
                    if fence.admit(thread_id, *seq) {
                        changed |= self.set_draft(thread_id, content.as_ref());
                        saved.insert(thread_id.as_str());
                    }
                }
                DraftOp::BeginSend { seq, message } => {
                    changed |= self.hold(message);
                    if fence.admit(&message.thread_id, *seq) {
                        changed |= self.set_draft(&message.thread_id, None);
                    }
                }
                DraftOp::EndSend {
                    seq,
                    thread_id,
                    request_id,
                    draft,
                } => {
                    changed |= self.sending.remove(request_id).is_some();
                    // Without a draft the number must not count: it would shut out typing that still waits to be saved.
                    if draft.is_some() && fence.admit(thread_id, *seq) {
                        changed |= self.set_draft(thread_id, draft.as_ref());
                        saved.insert(thread_id.as_str());
                    }
                }
            }
        }
        for intent in &batch.put_intents {
            if let Some(message) = self.sending.remove(&intent.client_request_id) {
                self.handed_over.insert(message.request_id.clone(), message);
                changed = true;
            }
        }
        for id in &batch.remove_intents {
            changed |= self.settle_message(id, &batch.settled);
        }
        if !saved.is_empty() {
            changed |= self.drop_oldest_drafts(&saved);
        }
        Ok(changed)
    }

    fn check_draft_op(&self, op: &DraftOp) -> Result<(), ClientError> {
        let (thread_id, request_id, draft) = match op {
            DraftOp::Save {
                thread_id, content, ..
            } => (thread_id, None, content.as_ref()),
            DraftOp::BeginSend { message, .. } => {
                (&message.thread_id, Some(&message.request_id), None)
            }
            DraftOp::EndSend {
                thread_id,
                request_id,
                draft,
                ..
            } => (thread_id, Some(request_id), draft.as_ref()),
        };
        if thread_id.is_empty() || request_id.is_some_and(String::is_empty) {
            return Err(ClientError::InvalidArgument(
                "a draft needs its thread, and a message its request".into(),
            ));
        }
        if let DraftOp::EndSend { request_id, .. } = op
            && self.handed_over.contains_key(request_id)
        {
            return Err(ClientError::Conflict(format!(
                "message {request_id} is with the outbox, so it cannot be put back or dismissed yet"
            )));
        }
        draft.map_or(Ok(()), DraftContent::check_size)
    }

    fn set_draft(&mut self, thread_id: &str, content: Option<&DraftContent>) -> bool {
        match content.filter(|content| !content.is_empty()) {
            Some(content) => {
                let is_new = self.drafts.get(thread_id) != Some(content);
                self.drafts.insert(thread_id.to_owned(), content.clone());
                is_new
            }
            None => self.drafts.remove(thread_id).is_some(),
        }
    }

    fn hold(&mut self, message: &HeldMessage) -> bool {
        let id = &message.request_id;
        if self.handed_over.contains_key(id) || self.sending.get(id) == Some(message) {
            return false;
        }
        self.sending.insert(id.clone(), message.clone());
        true
    }

    /// The outbox let go of `id`: only a receipt that says the host took it ends the message.
    fn settle_message(&mut self, id: &str, settled: &[v1::Receipt]) -> bool {
        let is_taken = settled.iter().any(|receipt| {
            let phase = receipt.phase.map(v1::ReceiptPhase::try_from);
            receipt.client_request_id == id
                && matches!(
                    phase,
                    Some(Ok(v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed))
                )
        });
        let handed_over = self.handed_over.remove(id);
        if is_taken {
            return self.sending.remove(id).is_some() || handed_over.is_some();
        }
        let Some(message) = handed_over else {
            return false;
        };
        self.sending.insert(id.to_owned(), message);
        true
    }

    /// Keeps `drafts` within its limits; those of this very write go last.
    fn drop_oldest_drafts(&mut self, saved: &BTreeSet<&str>) -> bool {
        let mut bytes: usize = self.drafts.values().map(DraftContent::byte_size).sum();
        let mut dropped = false;
        while self.drafts.len() > MAX_DRAFTS || bytes > MAX_DRAFTS_BYTES {
            let oldest = self
                .drafts
                .iter()
                .min_by_key(|(id, draft)| (saved.contains(id.as_str()), draft.edited_at_ms))
                .map(|(id, _)| id.clone());
            let Some((thread_id, draft)) = oldest.and_then(|id| self.drafts.remove_entry(&id))
            else {
                break;
            };
            bytes -= draft.byte_size();
            dropped = true;
            tracing::warn!(
                code = "draft_dropped",
                %thread_id,
                "too many stored drafts; the oldest one was dropped"
            );
        }
        dropped
    }
}

#[cfg(test)]
mod tests;
