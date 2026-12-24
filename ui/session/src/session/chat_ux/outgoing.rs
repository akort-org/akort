//! Messages the owner sent, shown from the key press until the host's own row for them is loaded.

use akort_client::{StoreSnapshot, v1::MessageCitation};
use gpui::{App, Context};

use super::super::{DesktopSession, drafts::join_drafts};
use super::settlement::is_accepted;
use super::submission::{ComposerSubmission, is_awaiting_reply};
use super::turns::{LiveInterest, ThreadTurns, is_stale};
use crate::composer::attachments::{self, StagedComposerAttachment};
use crate::composer::{citations, inputs};
use crate::open_chats;
use crate::v1;

/// What the conversation says about a sent message that has no host row yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutgoingPhase<'a> {
    Sending,
    AwaitingReply,
    Sent,
    /// Not sent, and the composer had newer content, so the message stays here.
    Failed(&'a str),
}

enum Stage {
    Sending,
    Accepted(Accepted),
    Failed(String),
}

/// The host's receipt, and the interests open when it came: any later one loads what it committed.
struct Accepted {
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
    /// Seconds since the epoch.
    pub created_at: i64,
    /// The composer's own text, which can hold a command that `body` leaves out.
    draft: String,
    stage: Stage,
}

/// Every sent message without a host row, in send order.
#[derive(Default)]
pub(in crate::session) struct OutgoingMessages(Vec<OutgoingMessage>);

impl OutgoingMessages {
    fn position(&self, request_id: &str) -> Option<usize> {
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

/// What a message takes out of the composer besides its text.
#[derive(Default)]
#[doc(hidden)]
pub struct OutgoingExtras {
    pub(crate) citations: Vec<MessageCitation>,
    pub(crate) attachments: Vec<StagedComposerAttachment>,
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
        }
    }

    /// Shows `body` as sent and empties the composer it came from, before anything is uploaded.
    pub(crate) fn publish_outgoing(
        &mut self,
        submission: &mut ComposerSubmission,
        body: String,
        extras: OutgoingExtras,
        cx: &mut Context<Self>,
    ) {
        let thread_id = submission.thread_id().to_owned();
        let draft = submission.draft.take().unwrap_or_default();
        self.clear_sent_draft(&thread_id, &draft, cx);
        self.outgoing.0.push(OutgoingMessage {
            request_id: submission.request_id.clone(),
            body,
            citations: extras.citations,
            attachments: extras.attachments,
            created_at: chrono::Utc::now().timestamp(),
            draft,
            stage: Stage::Sending,
            thread_id: thread_id.clone(),
        });
        open_chats::show_latest(&thread_id, cx);
        cx.notify();
    }

    /// Empties the composers of `thread_id`, unless their text is no longer `draft`.
    pub(super) fn clear_sent_draft(
        &mut self,
        thread_id: &str,
        draft: &str,
        cx: &mut Context<Self>,
    ) {
        if self.clear_thread_draft_if_unchanged(thread_id, draft, cx) {
            inputs::clear_composer_inputs(thread_id, draft, cx);
            inputs::clear_coordinator_inputs(thread_id, draft, cx);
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
            if matches!(message.stage, Stage::Sending)
                && let Some(receipt) = snapshot.receipts.get(&message.request_id)
                && is_accepted(receipt)
            {
                message.stage = Stage::Accepted(Accepted::new(receipt.clone(), snapshot));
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

    /// Gives an unsent message back: to an empty composer, else to its row in the conversation.
    pub(in crate::session) fn fail_outgoing(
        &mut self,
        request_id: &str,
        reason: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(position) = self.outgoing.position(request_id) else {
            return;
        };
        if self.is_composer_empty(&self.outgoing.0[position].thread_id, cx) {
            let message = self.outgoing.0.remove(position);
            self.fill_composer(message, cx);
        } else {
            self.outgoing.0[position].stage = Stage::Failed(reason.to_owned());
        }
        cx.notify();
    }

    /// "Put back" on an unsent message: adds it below what the composer holds now.
    #[doc(hidden)]
    pub fn put_back_outgoing(&mut self, request_id: &str, cx: &mut Context<Self>) {
        let Some(position) = self.failed_position(request_id) else {
            return;
        };
        let message = &self.outgoing.0[position];
        let thread_id = &message.thread_id;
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
        let message = self.outgoing.0.remove(position);
        self.fill_composer(message, cx);
        cx.notify();
    }

    /// "Dismiss" on an unsent message: the owner gives it up.
    #[doc(hidden)]
    pub fn dismiss_outgoing(&mut self, request_id: &str, cx: &mut Context<Self>) {
        if let Some(position) = self.failed_position(request_id) {
            self.outgoing.0.remove(position);
            cx.notify();
        }
    }

    fn failed_position(&self, request_id: &str) -> Option<usize> {
        let position = self.outgoing.position(request_id)?;
        matches!(self.outgoing.0[position].stage, Stage::Failed(_)).then_some(position)
    }

    fn is_composer_empty(&self, thread_id: &str, cx: &App) -> bool {
        self.thread_draft(thread_id).trim().is_empty()
            && citations::snapshot_proto_citations_for_thread(thread_id, cx).is_empty()
            && attachments::staged_attachments(thread_id, cx).is_empty()
            && attachments::reading_attachments(thread_id, cx).is_empty()
    }

    fn fill_composer(&mut self, message: OutgoingMessage, cx: &mut Context<Self>) {
        let thread_id = message.thread_id.as_str();
        let current = self.thread_draft(thread_id);
        let text = if current.trim().is_empty() {
            message.draft
        } else {
            join_drafts(current, message.body)
        };
        self.set_thread_draft(thread_id, text, cx);
        restore_citations(thread_id, message.citations, cx);
        attachments::restore_staged_attachments(thread_id, message.attachments, cx);
    }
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

/// Puts quotes back under their own IDs, which the message text may name.
fn restore_citations(thread_id: &str, taken: Vec<MessageCitation>, cx: &mut App) {
    if taken.is_empty() {
        return;
    }
    let state = cx.default_global::<citations::ComposerCitationsState>();
    for citation in taken {
        let entry = state.by_thread.entry(thread_id.to_owned()).or_default();
        if entry.items.iter().any(|item| item.id == citation.id) {
            state.attach_citation(thread_id, citation);
            continue;
        }
        entry.items.push(citations::DraftCitation {
            id: citation.id,
            source_item_id: citation.source_item_id,
            quoted_text: citation.quoted_text,
            comment: citation.comment,
            start_offset: citation.start_offset,
            end_offset: citation.end_offset,
            prefix: citation.prefix,
            suffix: citation.suffix,
            comment_input: None,
        });
    }
}
