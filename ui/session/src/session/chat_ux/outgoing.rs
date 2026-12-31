//! Messages the owner sent, shown from the key press until the host's own row for them is loaded.

use akort_client::{StoreSnapshot, v1::MessageCitation};
use gpui::{App, Context};

use super::super::{DesktopSession, ReceiptOutcome, classify_receipt};
use super::settlement::is_accepted;
use super::submission::is_awaiting_reply;
use super::turns::{LiveInterest, ThreadTurns, is_stale};
use crate::composer::attachments::StagedComposerAttachment;
use crate::v1;

/// What the conversation says about a sent message that has no host row yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutgoingPhase<'a> {
    Sending,
    AwaitingReply,
    Sent,
    /// Not sent, and the composer had newer content, so the message stays here.
    Failed(&'a str),
    /// Like `Failed`, left by an earlier run that did not note why.
    Unsent,
}

pub(super) enum Stage {
    Sending,
    /// Handed over by an earlier run; the host has not answered yet.
    Unanswered,
    Accepted(Accepted),
    Failed(String),
    Unsent,
}

/// The host's receipt, and the interests open when it came: any later one loads what it committed.
pub(super) struct Accepted {
    receipt: Box<v1::Receipt>,
    open_interests: Vec<(String, u64)>,
}

impl Accepted {
    fn new(receipt: v1::Receipt, snapshot: &StoreSnapshot) -> Self {
        let open = snapshot.interests.iter();
        Self {
            receipt: Box::new(receipt),
            open_interests: open
                .map(|i| (i.interest_id.clone(), i.generation))
                .collect(),
        }
    }

    /// Whether `interest` has loaded everything up to this receipt.
    fn is_covered_by(&self, interest: &LiveInterest) -> bool {
        let is_new = !self
            .open_interests
            .iter()
            .any(|(id, generation)| *id == interest.id && *generation == interest.generation);
        let committed = self.receipt.committed_at.as_ref().map(|at| at.cursor);
        interest.caught_up && is_new || committed.is_some_and(|at| interest.applied >= at)
    }
}

/// One sent message; it owns the text, quotes and attachments until the host or the composer has them.
pub struct OutgoingMessage {
    pub request_id: String,
    pub thread_id: String,
    pub body: String,
    pub citations: Vec<MessageCitation>,
    pub attachments: Vec<StagedComposerAttachment>,
    /// Files an earlier run had not uploaded; only their names are left.
    pub lost_files: Vec<String>,
    /// Seconds since the epoch.
    pub created_at: i64,
    /// The composer's own text, which can hold a command that `body` leaves out.
    pub(super) draft: String,
    pub(super) stage: Stage,
}

/// Every sent message without a host row, in send order.
#[derive(Default)]
pub(in crate::session) struct OutgoingMessages(pub(super) Vec<OutgoingMessage>);

impl OutgoingMessages {
    pub(super) fn position(&self, request_id: &str) -> Option<usize> {
        self.0.iter().position(|m| m.request_id == request_id)
    }
}

/// Where the host put a message.
#[derive(Debug, PartialEq, Eq)]
enum HostRow<'a> {
    /// A row the client saw arrive for this request.
    Seen(&'a str),
    /// A row the receipt promises; it can still be on its way.
    Transcript(&'a str),
    Queue(&'a str),
    /// The receipt names nothing a conversation shows.
    Unshown(&'a str),
}

impl HostRow<'_> {
    fn is_loaded(&self, snapshot: &StoreSnapshot) -> bool {
        match self {
            Self::Seen(id) | Self::Transcript(id) => snapshot.transcript.contains_key(id),
            Self::Queue(id) => snapshot.queue.contains_key(*id),
            Self::Unshown(_) => false,
        }
    }
}

/// The only link from a sent message to its host row; text is never compared.
fn host_row_for<'a>(
    snapshot: &'a StoreSnapshot,
    message: &'a OutgoingMessage,
) -> Option<HostRow<'a>> {
    let id = &message.request_id;
    if let Some(row) = snapshot.request_rows.get(id) {
        return Some(HostRow::Seen(row));
    }
    let receipt = match &message.stage {
        Stage::Accepted(accepted) => &*accepted.receipt,
        _ => snapshot.receipts.get(id).filter(|r| is_accepted(r))?,
    };
    let result = receipt.result.as_ref();
    Some(
        match result.map_or(("", ""), |r| (r.kind.as_str(), r.id.as_str())) {
            ("transcript" | "transcript_item", id) => HostRow::Transcript(id),
            ("queue" | "queue_item", id) => HostRow::Queue(id),
            (kind, _) => HostRow::Unshown(kind),
        },
    )
}

impl DesktopSession {
    /// Sent messages of `thread_id` that have no host row yet, in send order.
    pub fn outgoing_in(&self, thread_id: &str) -> impl Iterator<Item = &OutgoingMessage> {
        let messages = self.outgoing.0.iter();
        messages.filter(move |message| message.thread_id == thread_id)
    }

    #[doc(hidden)]
    pub fn outgoing(&self, request_id: &str) -> Option<&OutgoingMessage> {
        Some(&self.outgoing.0[self.outgoing.position(request_id)?])
    }

    pub fn outgoing_phase<'a>(&self, message: &'a OutgoingMessage, cx: &App) -> OutgoingPhase<'a> {
        match &message.stage {
            Stage::Accepted(_) => OutgoingPhase::Sent,
            Stage::Failed(reason) => OutgoingPhase::Failed(reason),
            Stage::Sending if is_awaiting_reply(&message.thread_id, &message.request_id, cx) => {
                OutgoingPhase::AwaitingReply
            }
            Stage::Sending => OutgoingPhase::Sending,
            Stage::Unanswered => OutgoingPhase::AwaitingReply,
            Stage::Unsent => OutgoingPhase::Unsent,
        }
    }

    /// The attachment of a message that is still being uploaded.
    pub(crate) fn outgoing_attachment_mut(
        &mut self,
        request_id: &str,
        attachment_id: &str,
    ) -> Option<&mut StagedComposerAttachment> {
        let position = self.outgoing.position(request_id)?;
        let attachments = &mut self.outgoing.0[position].attachments;
        attachments.iter_mut().find(|a| a.id == attachment_id)
    }

    pub(super) fn accept_outgoing(
        &mut self,
        request_id: &str,
        receipt: v1::Receipt,
        cx: &mut Context<Self>,
    ) {
        if let Some(position) = self.outgoing.position(request_id) {
            let accepted = Accepted::new(receipt, &self.store.snapshot());
            self.outgoing.0[position].stage = Stage::Accepted(accepted);
            self.reconcile_outgoing(cx);
            cx.notify();
        }
    }

    /// Drops every message whose host row is in the snapshot, so the two swap in one frame.
    pub(super) fn reconcile_outgoing(&mut self, cx: &mut Context<Self>) {
        if self.outgoing.0.is_empty() {
            return;
        }
        let (snapshot, turns) = (&self.snapshot, &self.turns);
        let mut is_changed = false;
        self.outgoing.0.retain_mut(|message| {
            let is_open = matches!(message.stage, Stage::Sending | Stage::Unanswered);
            if is_open
                && let Some(receipt) = snapshot.receipts.get(&message.request_id)
                && is_accepted(receipt)
            {
                message.stage = Stage::Accepted(Accepted::new(receipt.clone(), snapshot));
                is_changed = true;
            }
            if matches!(message.stage, Stage::Unanswered)
                && let Some(unsent) = unsent_stage(snapshot, &message.request_id)
            {
                message.stage = unsent;
                is_changed = true;
            }
            let is_kept = is_waiting_for_its_row(snapshot, message, turns);
            is_changed |= !is_kept;
            is_kept
        });
        if is_changed {
            cx.notify();
        }
    }
}

/// What became of an earlier run's request that the outbox let go of without the host taking it.
fn unsent_stage(snapshot: &StoreSnapshot, request_id: &str) -> Option<Stage> {
    if snapshot.pending.contains_key(request_id) {
        return None;
    }
    let refused = snapshot.receipts.get(request_id);
    Some(
        match refused.map(|receipt| classify_receipt("send", receipt)) {
            Some(ReceiptOutcome::Rejected(reason) | ReceiptOutcome::Failed(reason)) => {
                Stage::Failed(reason)
            }
            Some(ReceiptOutcome::Accepted | ReceiptOutcome::Completed) | None => Stage::Unsent,
        },
    )
}

/// Whether `message` still has to be shown; one whose row is not coming is settled and logged.
fn is_waiting_for_its_row(
    snapshot: &StoreSnapshot,
    message: &OutgoingMessage,
    turns: &ThreadTurns,
) -> bool {
    let Some(row) = host_row_for(snapshot, message) else {
        return true;
    };
    if row.is_loaded(snapshot) {
        return false;
    }
    let thread_id = &message.thread_id;
    let is_covered = |live: Vec<LiveInterest>| {
        matches!(&message.stage, Stage::Accepted(accepted)
            if live.iter().any(|interest| accepted.is_covered_by(interest)))
    };
    // Waits end: stale at the thread's refresh or eviction; `Transcript` and `Queue` once that stream passes the receipt, even if the item is already gone; with no such interest open, when the next chat on the thread has loaded.
    let is_missing = match row {
        HostRow::Unshown(_) => true,
        _ if is_stale(snapshot, thread_id) => false,
        HostRow::Seen(_) => true,
        HostRow::Transcript(_) => is_covered(turns.live_transcripts(snapshot, thread_id)),
        HostRow::Queue(_) => is_covered(turns.live_queues(snapshot, thread_id)),
    };
    if is_missing {
        tracing::warn!(
            request = %message.request_id,
            thread = %message.thread_id,
            ?row,
            "sent message settled without a loaded row"
        );
    }
    !is_missing
}
