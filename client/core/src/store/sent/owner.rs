//! The shared side of each intent: what others may know of it, and how they ask its owner.
//!
//! The owner is one task (`task.rs`), from the save until the device no longer holds the intent. Only that task saves,
//! sends, looks up or cleans up for its id. So no caller can stop it, and a silent host holds up nothing but that id.
//! All others send it an `Ask`, under the state lock.

use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot};

use super::SentPhase;
use super::task::Owner;
use crate::command::Command;
use crate::outbox::HeldMessage;
use crate::store::replay::{held, idempotency_conflict};
use crate::store::submit::ShownCommand;
use crate::store::{Inner, PendingCommand, PendingPhase, PendingPreview, State};
use crate::{ClientError, v1};

/// What an asker learns; `None` if the host never got the command and it may not be sent again unasked.
pub(in crate::store) type Outcome = Result<Option<v1::Receipt>, ClientError>;

pub(in crate::store) struct Answer {
    id: String,
    reply: oneshot::Receiver<Outcome>,
}

impl Answer {
    fn known(id: &str, outcome: Outcome) -> Self {
        let (answer, reply) = oneshot::channel();
        // The receiver is right here.
        let _ = answer.send(outcome);
        let id = id.to_owned();
        Self { id, reply }
    }

    pub(in crate::store) async fn outcome(self) -> Outcome {
        self.reply.await.unwrap_or_else(|_| {
            let stopped = "the store stopped before the outcome was known";
            Err(ClientError::Transport(stopped.into()))
        })
    }

    pub(in crate::store) async fn receipt(self) -> Result<v1::Receipt, ClientError> {
        let id = self.id.clone();
        self.outcome().await?.ok_or_else(|| held(&id))
    }
}

pub(in crate::store) enum Wish {
    /// The first submit, which starts the task.
    Submit,
    /// What became of it; it is sent again only if that is safe.
    Outcome,
    /// A person asked, so it may be sent again in any case.
    Retry,
    /// The same intent was submitted again; this is saved before it is sent.
    Again(Arc<Command>),
    /// Nothing that has not begun is sent any more.
    Dismiss,
}

pub(super) struct Ask {
    pub(super) wish: Wish,
    pub(super) reply: oneshot::Sender<Outcome>,
}

/// What others may know of an intent; the rest is its task's own.
pub(in crate::store) struct Intent {
    pub(super) command: Arc<Command>,
    pub(super) message: Option<Arc<HeldMessage>>,
    pub(in crate::store) is_saved: bool,
    /// Its phase as long as there is no receipt.
    phase: SentPhase,
    asks: mpsc::UnboundedSender<Ask>,
}

impl Intent {
    /// `answer` is what the receipt of its id says. After a refusal that receipt answers another command.
    pub(super) fn phase(&self, answer: Option<SentPhase>) -> SentPhase {
        let answer = answer.filter(|_| !self.phase.is_refused());
        answer.unwrap_or_else(|| self.phase.clone())
    }

    pub(in crate::store) fn ask(&self, id: &str, wish: Wish) -> Answer {
        let (reply, answer) = oneshot::channel();
        // Without a task the reply is dropped here, and the asker learns that.
        let _ = self.asks.send(Ask { wish, reply });
        Answer {
            id: id.to_owned(),
            reply: answer,
        }
    }
}

/// What makes a command what it is, to compare it after its record has left. A command may hold a secret, so this stays
/// in memory: it is never in a snapshot, on the device, in a message to the host or in a log.
#[derive(PartialEq, Eq)]
pub(in crate::store) struct Digest([u8; 32]);

/// The desktop queues a message whose turn is over under the same id, so how it is delivered does not count.
fn digest(command: &Command) -> Digest {
    let mut command = command.clone();
    if let Command::Send(send) = &mut command {
        (send.delivery_mode, send.expected_turn_id) = (None, None);
    }
    let content = [command.method().as_bytes(), &[0], &command.encode()].concat();
    Digest(Sha256::digest(content).into())
}

/// Whether `next` spends the id of the open preview `open`; the desktop withdraws one like that.
fn is_withdrawal(open: &Command, next: &Command) -> bool {
    let is_withdrawn = |preview: &v1::PreviewImportRequest| {
        let source = preview.source_ref.as_ref();
        source.is_some_and(|source| source.kind == "withdrawn")
    };
    matches!((open, next), (Command::PreviewImport(_), Command::PreviewImport(next)) if is_withdrawn(next))
}

impl State {
    pub(super) fn set_phase(&mut self, id: &str, phase: SentPhase) -> bool {
        if let Some(intent) = self.intents.get_mut(id) {
            intent.phase = phase;
        }
        self.show_sent(id)
    }
}

impl Inner {
    /// Hands a command to its owner: a new intent, or one more request for a known one, unless the answer is known here.
    pub(in crate::store) fn hand_over(
        self: &Arc<Self>,
        command: Command,
        shown: &ShownCommand,
        identity: Option<String>,
    ) -> Answer {
        let row = shown.row.clone();
        let id = row.client_request_id.clone();
        let mut state = self.state.lock();
        if !shown.is_current(&state) {
            let dismissed = ClientError::Transport(format!("{id} was dismissed unsent"));
            return Answer::known(&id, Err(dismissed));
        }
        let intent = state.intents.get(&id);
        // An open preview may be withdrawn by now; once it has left, its id is that of the original.
        let open = intent.map(|open| digest(&open.command));
        let known = open.as_ref().or(state.digests.get(&id));
        let is_same = known.map(|known| *known == digest(&command));
        let is_withdrawn = intent.is_some_and(|open| is_withdrawal(&open.command, &command));
        if is_same == Some(false) && !is_withdrawn {
            return Answer::known(&id, Ok(Some(idempotency_conflict(&id, row.target))));
        }
        if let Some(intent) = intent {
            return intent.ask(&id, Wish::Again(Arc::new(command)));
        }
        if let Some(receipt) = state.view.receipts.get(&id) {
            // Without a digest, as after a restart, nobody knows whose receipt it is.
            return Answer::known(&id, Ok(is_same.map(|_| receipt.clone())));
        }
        let message = state.view.sent.get(&id);
        let message = message.and_then(|record| record.message.clone());
        self.own(&mut state, &id, command, message, Some((row, identity)))
    }

    /// Takes over a command that the device has saved earlier, perhaps before a restart.
    pub(in crate::store) fn adopt(
        self: &Arc<Self>,
        state: &mut State,
        id: &str,
        command: Command,
        message: Option<Arc<HeldMessage>>,
    ) {
        if state.intents.contains_key(id) {
            return;
        }
        let row = PendingCommand {
            client_request_id: id.to_owned(),
            method: command.method(),
            target: command.meta().and_then(|m| m.target.clone()),
            phase: PendingPhase::Unknown,
            preview: PendingPreview::None,
        };
        state.view.change_sent(id, |shown, _| {
            shown.get_or_insert(row);
        });
        self.own(state, id, command, message, None);
        state.show_sent(id);
    }

    /// Starts the task of an intent. Its number has no limit of its own: it is that of the commands still open.
    fn own(
        self: &Arc<Self>,
        state: &mut State,
        id: &str,
        command: Command,
        message: Option<Arc<HeldMessage>>,
        unsaved: Option<(PendingCommand, Option<String>)>,
    ) -> Answer {
        let (asks, waiting) = mpsc::unbounded_channel();
        let is_saved = unsaved.is_none();
        state.digests.insert(id.to_owned(), digest(&command));
        let intent = Intent {
            command: Arc::new(command),
            message,
            is_saved,
            phase: SentPhase::Unknown,
            asks,
        };
        let answer = intent.ask(id, Wish::Submit);
        state.intents.insert(id.to_owned(), intent);
        let owner = Owner::new(id, unsaved);
        let changes = self.state.revisions();
        tokio::spawn(owner.run(Arc::downgrade(self), waiting, changes));
        answer
    }

    /// Asks the owner of `id`; `None` if the device holds no such intent.
    pub(in crate::store) fn ask(&self, id: &str, wish: Wish) -> Option<Answer> {
        let state = self.state.lock();
        Some(state.intents.get(id)?.ask(id, wish))
    }

    /// Settles a request that had no intent here; an owner that came meanwhile answers for its own.
    pub(in crate::store) fn settle_unheld(&self, receipt: v1::Receipt) -> Answer {
        let id = receipt.client_request_id.clone();
        let mut state = self.state.lock();
        if let Some(intent) = state.intents.get(&id) {
            return intent.ask(&id, Wish::Outcome);
        }
        let State { view, seen, .. } = &mut *state;
        view.reduce_receipt(receipt, seen);
        state.show_sent(&id);
        self.publish(&mut state);
        Answer::known(&id, Ok(state.view.receipts.get(&id).cloned()))
    }
}
