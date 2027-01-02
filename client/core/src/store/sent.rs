//! What became of each command that left this device, until its result is in the snapshot.
//!
//! `owner` acts on a command; this file only says what readers see of it.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{PendingCommand, PendingPhase, State, StoreSnapshot};
use crate::command::Command;
use crate::outbox::HeldMessage;
use crate::{ClientError, v1};

pub(super) mod owner;
mod task;

/// Refused commands kept until they are dismissed.
const MAX_REFUSED: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub enum SentPhase {
    /// An attempt runs; the first one begins as soon as the device has saved the intent.
    Sending,
    /// It may have reached the host; the store looks for its receipt. Repeat it with `retry`, never under a new id.
    Unknown,
    /// The host has it, which does not say that it worked; its result is not in the snapshot yet.
    Accepted,
    /// The host refused it or it failed there. The code is missing if the host gave none.
    Refused(Box<v1::Issue>),
}

impl SentPhase {
    /// What `receipt` says; `None` if its phase is not known.
    fn of_receipt(receipt: &v1::Receipt) -> Option<Self> {
        use v1::ReceiptPhase::{Accepted, Completed, Failed, Rejected};
        match v1::ReceiptPhase::try_from(receipt.phase?).ok()? {
            Accepted | Completed => Some(Self::Accepted),
            Rejected | Failed => Some(Self::refused_by(receipt)),
        }
    }

    fn refused_by(receipt: &v1::Receipt) -> Self {
        Self::Refused(Box::new(receipt.issue.clone().unwrap_or_default()))
    }

    pub(super) fn is_refused(&self) -> bool {
        matches!(self, Self::Refused(_))
    }

    /// A refusal without a receipt; a cause that has no code of its own gets none.
    fn of_error(error: &ClientError) -> Self {
        let code = match error {
            ClientError::InvalidArgument(_) => Some(v1::IssueCode::InvalidArgument),
            ClientError::Unauthorized(_) | ClientError::OwnerOnly(_) => {
                Some(v1::IssueCode::PermissionDenied)
            }
            ClientError::NotFound(_) => Some(v1::IssueCode::NotFound),
            ClientError::IncompatibleProtocol(_) => Some(v1::IssueCode::Unsupported),
            _ => None,
        };
        Self::Refused(Box::new(v1::Issue {
            code: code.map(|code| code as i32),
            ..Default::default()
        }))
    }
}

/// A command whose intent the device has saved. A sent request without one is shown already.
#[derive(Debug, Clone, PartialEq)]
pub struct SentCommand {
    pub command: Arc<Command>,
    pub phase: SentPhase,
    /// The message as it left its composer, if it came from one.
    pub message: Option<Arc<HeldMessage>>,
}

/// Whether the host refused the id because it was first used for another payload.
pub(super) fn is_conflict(receipt: &v1::Receipt) -> bool {
    let code = receipt.issue.as_ref().and_then(|issue| issue.code);
    receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)
        && code == Some(v1::IssueCode::IdempotencyConflict as i32)
}

/// Writes only a change, so that an unchanged collection keeps its address.
fn replace<T: Clone + PartialEq>(
    rows: &mut Arc<BTreeMap<String, T>>,
    id: &str,
    next: Option<T>,
) -> bool {
    if rows.get(id) == next.as_ref() {
        return false;
    }
    let rows = Arc::make_mut(rows);
    match next {
        Some(next) => rows.insert(id.to_owned(), next),
        None => rows.remove(id),
    };
    true
}

impl StoreSnapshot {
    /// The only writer of `pending` and `sent`, so that they cannot drift. Returns whether one of them changed.
    pub(super) fn change_sent(
        &mut self,
        id: &str,
        change: impl FnOnce(&mut Option<PendingCommand>, &mut Option<SentCommand>),
    ) -> bool {
        let mut row = self.pending.get(id).cloned();
        let mut record = self.sent.get(id).cloned();
        change(&mut row, &mut record);
        let is_row_new = replace(&mut self.pending, id, row);
        let is_refused = record.as_ref().is_some_and(|sent| sent.phase.is_refused());
        let is_record_new = replace(&mut self.sent, id, record);
        if is_record_new && is_refused {
            self.drop_oldest_refused();
        }
        is_row_new || is_record_new
    }

    /// Request ids are UUIDv7, so the first one is the oldest.
    fn drop_oldest_refused(&mut self) {
        let is_refused = |(_, sent): &(&String, &SentCommand)| sent.phase.is_refused();
        if self.sent.iter().filter(is_refused).count() <= MAX_REFUSED {
            return;
        }
        let oldest = self.sent.iter().find(is_refused).map(|(id, _)| id.clone());
        if let Some(id) = oldest {
            tracing::warn!(code = "refused_command_dropped", client_request_id = %id, "too many refused commands; the oldest one is no longer shown");
            Arc::make_mut(&mut self.sent).remove(&id);
        }
    }

    /// The host's receipt of this very request, if it is known and says something.
    pub(super) fn answer(&self, id: &str) -> Option<&v1::Receipt> {
        let receipt = self.receipts.get(id)?;
        let is_answer = !is_conflict(receipt) && SentPhase::of_receipt(receipt).is_some();
        is_answer.then_some(receipt)
    }

    fn shows_result(&self, result: Option<&v1::Ref>) -> bool {
        // `confirmed` takes a queue item that is not here for one that is gone again; it may not have come yet.
        let is_missing_item = result.is_some_and(|r| {
            matches!(r.kind.as_str(), "queue" | "queue_item") && !self.queue.contains_key(&r.id)
        });
        !is_missing_item && self.confirmed(result)
    }
}

impl State {
    /// Brings what readers see of `id` in line with its receipt and its intent. Returns whether something changed.
    pub(super) fn show_sent(&mut self, id: &str) -> bool {
        let answer = self.view.answer(id).and_then(SentPhase::of_receipt);
        let saved = self.intents.get(id).filter(|intent| intent.is_saved);
        self.view.change_sent(id, |row, record| {
            if let Some(intent) = saved {
                *record = Some(SentCommand {
                    command: intent.command.clone(),
                    phase: intent.phase(answer),
                    message: intent.message.clone(),
                });
            } else if let (Some(record), Some(phase)) = (record.as_mut(), answer)
                && record.phase == SentPhase::Accepted
            {
                record.phase = phase;
            }
            match record.as_ref().map(|record| &record.phase) {
                Some(SentPhase::Refused(_)) => *row = None,
                Some(SentPhase::Unknown) => {
                    if let Some(row) = row {
                        row.phase = PendingPhase::Unknown;
                    }
                }
                Some(SentPhase::Accepted) => {
                    if let Some(row) = row {
                        row.phase = PendingPhase::Accepted;
                    }
                }
                _ => {}
            }
        })
    }

    /// Lets the records go whose result is published now, and their tentative rows, which would hide later changes.
    pub(super) fn retire_visible(&mut self) {
        let visible: Vec<String> = self.visible_requests().cloned().collect();
        for id in visible {
            self.view.change_sent(&id, |row, record| {
                *row = None;
                *record = None;
            });
        }
    }

    /// Accepted commands whose result the view shows by now.
    pub(super) fn visible_requests(&self) -> impl Iterator<Item = &String> {
        let sent = self.view.sent.iter();
        sent.filter(|(id, sent)| matches!(sent.phase, SentPhase::Accepted) && self.is_visible(id))
            .map(|(id, _)| id)
    }

    fn is_visible(&self, id: &str) -> bool {
        if self.view.request_rows.get(id).is_some() {
            return true;
        }
        self.view.answer(id).is_some_and(|receipt| {
            let committed_at = receipt.committed_at.as_ref();
            self.view.shows_result(receipt.result.as_ref())
                || committed_at.is_some_and(|at| self.has_applied(at))
        })
    }

    /// Whether an interest that follows the whole environment holds every change up to `at`.
    fn has_applied(&self, at: &v1::Cursor) -> bool {
        self.table.statuses().iter().any(|interest| {
            let id = &interest.interest_id;
            let spec = self.table.spec(id);
            interest.applied_cursor >= Some(at.cursor)
                && spec.is_some_and(|spec| spec.follows_everything())
                && self.table.subscribed_epoch(id) == Some(at.stream_epoch.as_str())
        })
    }
}
