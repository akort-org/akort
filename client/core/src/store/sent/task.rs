//! The task of one intent: one loop that waits in one place and then decides, under the state lock, what comes next.

use std::sync::{Arc, Weak};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::owner::{Ask, Outcome, Wish};
use super::{SentPhase, is_conflict};
use crate::command::Command;
use crate::outbox::{LocalBatch, PendingIntent};
use crate::store::replay::unknown;
use crate::store::state_cell::StateGuard;
use crate::store::{Inner, PendingCommand, State, StoreSnapshot};
use crate::{ClientError, v1};

/// The pause after `lookups` lookups that settled nothing: 2 s, doubling up to 30 s.
fn pause(lookups: u32) -> Duration {
    Duration::from_secs((2 << lookups.min(4)).min(30))
}

/// Work on its way. Letting go of it does not stop it: a call may still arrive, and the host runs one id once.
type Job<T> = Option<JoinHandle<Result<T, ClientError>>>;

/// How `job` ended; waits for ever if there is none.
async fn end_of<T>(job: &mut Job<T>) -> Result<T, ClientError> {
    let Some(running) = job else {
        return std::future::pending().await;
    };
    let ended = running.await;
    *job = None;
    ended.unwrap_or_else(|error| {
        tracing::error!(%error, "a job of a sent command stopped; it counts as one without an answer");
        Err(ClientError::Transport(error.to_string()))
    })
}

enum Event {
    /// Somebody asks, the store has changed, or a look is due.
    Woken,
    Written(Result<Option<Arc<Command>>, ClientError>),
    Replied(Result<v1::Receipt, ClientError>),
    Looked(Result<Option<v1::Receipt>, ClientError>),
}

/// The task of one intent, with all that only it has to know.
#[derive(Default)]
pub(super) struct Owner {
    id: String,
    /// The event streams opened so far; one more means that the connection was lost.
    connections: u64,
    /// Each with whether it submitted the command.
    askers: Vec<(bool, oneshot::Sender<Outcome>)>,
    /// Until the first save: the row it shows, and the identity of a repeatable one.
    unsaved: Option<(PendingCommand, Option<String>)>,
    /// The command as it was submitted again; saved before the next call.
    again: Option<Arc<Command>>,
    /// A save, which returns what it has saved, or the cleaning.
    write: Job<Option<Arc<Command>>>,
    call: Job<v1::Receipt>,
    look: Job<Option<v1::Receipt>>,
    /// The last lookup failed, and the log says so.
    is_lookup_failing: bool,
    /// When to look up next, or to clean the device again.
    due: Option<Instant>,
    lookups: u32,
    /// The last write to the device failed, so the cleaning waits until `due`.
    is_stuck: bool,
    is_to_send: bool,
    /// The device holds nothing of this intent.
    is_clean: bool,
    /// What the host replied to the last call.
    reply: Option<v1::Receipt>,
    /// Why the last call got no answer.
    lost: Option<ClientError>,
    /// The host refused it without a receipt of this command.
    refusal: Option<Outcome>,
    /// Another content may have gone out under this id, perhaps before a restart.
    has_other_content: bool,
    /// An attempt ended without an answer, so a refusal of a later one says nothing about it.
    may_have_arrived: bool,
    /// Unasked, it is sent again once between two long pauses.
    is_repeated: bool,
    /// A person asked since the last attempt began.
    is_asked: bool,
    is_dismissed: bool,
    /// Readers have not seen the last change yet.
    is_changed: bool,
}

impl Owner {
    pub(super) fn new(id: &str, unsaved: Option<(PendingCommand, Option<String>)>) -> Self {
        let is_restored = unsaved.is_none();
        Self {
            id: id.to_owned(),
            unsaved,
            is_to_send: !is_restored,
            is_clean: !is_restored,
            has_other_content: is_restored,
            may_have_arrived: is_restored,
            ..Self::default()
        }
    }

    /// `changes` of the store are receipts of the event stream, reconnects and the close.
    pub(super) async fn run(
        mut self,
        store: Weak<Inner>,
        mut waiting: mpsc::UnboundedReceiver<Ask>,
        mut changes: watch::Receiver<u64>,
    ) {
        let mut event = Event::Woken;
        loop {
            {
                let Some(inner) = store.upgrade() else { return };
                let mut state = inner.state.lock();
                self.listen(&mut waiting, &state.view);
                let is_over = self.take_in(&mut state, event);
                if is_over || self.step(&inner, &mut state) {
                    return;
                }
                self.publish(&mut state);
            }
            // While one of them runs, what is due waits for its end.
            let is_busy = self.write.is_some() || self.look.is_some();
            let due = self.due.filter(|_| !is_busy);
            event = tokio::select! {
                written = end_of(&mut self.write) => Event::Written(written),
                reply = end_of(&mut self.call) => Event::Replied(reply),
                found = end_of(&mut self.look) => Event::Looked(found),
                Some(ask) = waiting.recv() => {
                    self.take(ask);
                    Event::Woken
                }
                // Fails only without a store, and then the loop ends.
                _ = changes.changed() => Event::Woken,
                () = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => Event::Woken,
            };
        }
    }

    fn take(&mut self, ask: Ask) {
        let is_urgent = matches!(ask.wish, Wish::Retry | Wish::Again(_));
        let is_submit = matches!(ask.wish, Wish::Submit | Wish::Again(_));
        match ask.wish {
            Wish::Submit | Wish::Outcome => {}
            Wish::Retry => self.is_asked = true,
            Wish::Again(command) => (self.is_asked, self.again) = (true, Some(command)),
            Wish::Dismiss => self.is_dismissed = true,
        }
        self.askers.push((is_submit, ask.reply));
        if self.is_clean && self.unsaved.is_none() {
            // The answer is known, so nobody waits for the call any more.
            self.call = None;
        }
        // The lookup that runs answers this one too.
        if self.look.is_none() && (is_urgent || self.call.is_none()) {
            (self.due, self.lookups) = (Some(Instant::now()), 0);
        }
    }

    /// Takes everything that was asked until now, forgets who no longer waits, and notices a new connection.
    fn listen(&mut self, waiting: &mut mpsc::UnboundedReceiver<Ask>, view: &StoreSnapshot) {
        while let Ok(ask) = waiting.try_recv() {
            self.take(ask);
        }
        self.askers.retain(|(_, asker)| !asker.is_closed());
        if std::mem::replace(&mut self.connections, view.live_connections) != view.live_connections
        {
            (self.due, self.lookups) = (Some(Instant::now()), 0);
            self.call.take_if(|_| self.is_clean);
        }
    }

    /// What `event` says about the command. `true` once nothing is left of it.
    fn take_in(&mut self, state: &mut StateGuard<'_>, event: Event) -> bool {
        match event {
            Event::Woken => {}
            Event::Written(Ok(Some(command))) => self.note_saved(state, command),
            // Views that list what the device holds read it again.
            Event::Written(Ok(None)) => (self.is_clean, self.is_changed) = (true, true),
            Event::Written(Err(error)) => {
                if self.unsaved.is_some() {
                    self.vanish(state, error);
                    return true;
                }
                tracing::warn!(code = "sent_command_write_failed", client_request_id = %self.id, "the device could not be written");
                (self.is_to_send, self.is_stuck) = (false, true);
                self.give_up(state, Err(error));
            }
            // Settled by the stream meanwhile: a reply is only for who submitted, and a lookup is too late. A conflict says
            // that another payload of this command came first, and that one is answered.
            Event::Replied(reply) if self.settled(&state.view).is_some() => {
                self.reply = reply.ok().filter(|receipt| !is_conflict(receipt));
            }
            Event::Looked(_) if self.settled(&state.view).is_some() => {}
            Event::Replied(reply) => self.conclude(state, reply),
            Event::Looked(Ok(Some(receipt))) => {
                // Found by asking, so nobody waits for a call that hangs.
                self.call = None;
                self.reduce(state, receipt);
            }
            Event::Looked(nothing) => {
                self.log_lookup(nothing.as_ref().err());
                let is_safe = !self.is_repeated && self.call.is_none();
                let may_send =
                    self.is_asked || is_safe && state.intents[&self.id].command.resend_eligible();
                if nothing.is_ok() && may_send {
                    (self.is_to_send, self.is_repeated) = (true, true);
                } else if self.call.is_none() && !self.is_dismissed {
                    let why = nothing.err().or_else(|| self.lost.take());
                    let outcome = why.map_or(Ok(None), |why| Err(unknown(&self.id, why)));
                    self.give_up(state, outcome);
                }
            }
        }
        false
    }

    /// Starts what has to come next. `true` once the intent is over.
    fn step(&mut self, inner: &Arc<Inner>, state: &mut StateGuard<'_>) -> bool {
        let settled = self.settled(&state.view);
        self.look.take_if(|_| settled.is_some());
        if self.write.is_some() {
            return false;
        }
        let is_dropped = self.is_dismissed && self.call.is_none();
        if let Some(outcome) = settled.or_else(|| is_dropped.then_some(Ok(None))) {
            return self.finish(inner, state, outcome);
        }
        let is_closed = inner.uplink.lock().closed;
        if is_closed && self.unsaved.is_some() {
            self.vanish(state, ClientError::Closed);
            return true;
        }
        if is_closed || self.is_dismissed {
            // Nothing goes out any more. What is on its way is heard to its end; what is saved waits for the next start.
            (self.is_to_send, self.is_repeated, self.due) = (false, false, None);
            if self.call.is_none() {
                self.is_changed |= state.set_phase(&self.id, SentPhase::Unknown);
                let error = unknown(&self.id, "the store is closed");
                self.answer(state, &Err(error), false);
            }
            return false;
        }
        if self.look.is_some() {
            return false;
        }
        if self.is_to_send {
            if self.unsaved.is_some() || self.again.is_some() {
                self.save(inner, state);
            } else {
                self.begin(inner, state);
            }
        } else if self.due.take_if(|due| *due <= Instant::now()).is_some() {
            let (host, id) = (inner.clone(), self.id.clone());
            self.look = Some(tokio::spawn(async move { host.find_receipt(&id).await }));
        }
        false
    }

    /// The command is answered or dismissed: takes it off the device, then tells everybody. `true` once that is done.
    fn finish(&mut self, inner: &Inner, state: &mut StateGuard<'_>, outcome: Outcome) -> bool {
        if !self.is_clean {
            // A pause between lookups is over with the answer, one after a failed write is not.
            if !self.is_stuck || self.due.is_none_or(|due| due <= Instant::now()) {
                let receipt = outcome.ok().flatten().filter(|_| self.refusal.is_none());
                let mut batch = LocalBatch::new(inner.scope.clone());
                batch.remove_intents.push(self.id.clone());
                batch.settled.extend(receipt);
                self.write(inner, batch, None);
            }
            return false;
        }
        // Who submitted gets what the host replies to that call; all others are told now.
        let has_call = self.call.is_some() && is_accepted(&outcome) && !self.is_dismissed;
        let waits = has_call && self.askers.iter().any(|(is_submit, _)| *is_submit);
        if !waits {
            self.log_lookup(None);
            state.intents.remove(&self.id);
        }
        if self.is_dismissed {
            let forget = |row: &mut _, record: &mut _| (*row, *record) = (None, None);
            self.is_changed |= state.view.change_sent(&self.id, forget);
        }
        self.answer(state, &outcome, waits);
        !waits
    }

    fn write(&mut self, inner: &Inner, batch: LocalBatch, saved: Option<Arc<Command>>) {
        (self.is_clean, self.due) = (false, None);
        let written = inner.storage.commit(batch);
        self.write = Some(tokio::spawn(async move { written.await.map(|()| saved) }));
    }

    /// Failed lookups are repeated on a timer, so only the first of a row is logged, and its end. The text of an error
    /// comes from the host and may hold anything, so it is only for who waits.
    fn log_lookup(&mut self, failure: Option<&ClientError>) {
        let was_failing = std::mem::replace(&mut self.is_lookup_failing, failure.is_some());
        if let (Some(error), false) = (failure, was_failing) {
            let (is_transport, is_permanent) = (error.is_transport(), error.is_permanent());
            tracing::warn!(code = "receipt_lookup_failed", is_transport, is_permanent, client_request_id = %self.id, "a receipt could not be looked up");
        } else if was_failing && failure.is_none() {
            tracing::info!(code = "receipt_lookup_over", client_request_id = %self.id, "the failed lookups of a command are over");
        }
    }

    /// Saves the command, or the one that was submitted again in its place.
    fn save(&mut self, inner: &Inner, state: &State) {
        let command = self.unsaved.is_none().then(|| self.again.take()).flatten();
        let command = command.unwrap_or_else(|| state.intents[&self.id].command.clone());
        let mut batch = LocalBatch::new(inner.scope.clone());
        batch.put_intents.push(PendingIntent {
            client_request_id: self.id.clone(),
            method: command.method().to_owned(),
            payload: command.encode(),
        });
        let identity = self.unsaved.as_ref().and_then(|(_, known)| known.clone());
        let identity = identity.map(|identity| (self.id.clone(), identity));
        batch.put_identities.extend(identity);
        self.write(inner, batch, Some(command));
    }

    fn note_saved(&mut self, state: &mut State, command: Arc<Command>) {
        // Whoever submitted the same again during the save has joined it.
        self.again.take_if(|again| *again == command);
        if let Some(intent) = state.intents.get_mut(&self.id) {
            self.has_other_content |= intent.command != command;
            (intent.command, intent.is_saved) = (command, true);
            if let Some((shown, _)) = self.unsaved.take() {
                let message = state.messages.remove(&self.id);
                intent.message = message.or(intent.message.take());
                let show = |row: &mut _, _: &mut _| *row = Some(shown);
                state.view.change_sent(&self.id, show);
            }
        }
        self.is_changed = true;
    }

    fn begin(&mut self, inner: &Arc<Inner>, state: &mut State) {
        // An earlier call that still runs may arrive too.
        self.may_have_arrived |= self.call.is_some();
        (self.is_to_send, self.is_asked) = (false, false);
        (self.due, self.lost) = (None, None);
        state.set_phase(&self.id, SentPhase::Sending);
        self.is_changed = true;
        let (host, id) = (inner.clone(), self.id.clone());
        let command = Command::clone(&state.intents[&self.id].command);
        self.call = Some(tokio::spawn(async move {
            host.dispatch_command(&id, command).await
        }));
    }

    /// The call has ended and nothing else has settled the command.
    fn conclude(&mut self, state: &mut StateGuard<'_>, reply: Result<v1::Receipt, ClientError>) {
        state.set_phase(&self.id, SentPhase::Unknown);
        self.is_changed = true;
        match reply {
            // The other content came first, and its receipt answers both.
            Ok(receipt) if is_conflict(&receipt) && self.has_other_content => {
                self.due = Some(Instant::now());
            }
            Ok(receipt) => {
                self.reply = Some(receipt.clone());
                self.reduce(state, receipt);
            }
            Err(error) => {
                let is_refused = is_refusal(&error);
                let (is_transport, is_permanent) = (error.is_transport(), error.is_permanent());
                tracing::warn!(is_transport, is_permanent, client_request_id = %self.id, is_refused, "a command got no receipt");
                if is_refused && self.may_have_arrived {
                    self.give_up(state, Err(unknown(&self.id, error)));
                } else if is_refused {
                    state.set_phase(&self.id, SentPhase::of_error(&error));
                    self.refusal = Some(Err(error));
                } else {
                    (self.may_have_arrived, self.lost, self.lookups) = (true, Some(error), 0);
                    // Who waits gets one look at once. Otherwise a late call has 2 s to arrive before it.
                    self.due = self.due.or((!self.askers.is_empty()).then(Instant::now));
                    self.rest();
                }
            }
        }
    }

    /// Takes the host's receipt of this id. It doesn't say whose payload it answers: if the id was first used elsewhere for
    /// another command, and that receipt comes before the reply with the conflict or that reply is lost, it is taken for
    /// this command's own. A conflict is a refusal here, also one that the host has kept and a lookup finds.
    fn reduce(&mut self, state: &mut State, receipt: v1::Receipt) {
        if is_conflict(&receipt) {
            state.set_phase(&self.id, SentPhase::refused_by(&receipt));
            self.refusal = Some(Ok(Some(receipt.clone())));
        }
        state.view.reduce_receipt(receipt, &mut state.seen);
        state.show_sent(&self.id);
        self.is_changed = true;
    }

    /// What the host has answered, with a receipt or without.
    fn settled(&self, view: &StoreSnapshot) -> Option<Outcome> {
        let receipt = view.answer(&self.id);
        let receipt = receipt.map(|receipt| Ok(Some(receipt.clone())));
        self.refusal.clone().or(receipt)
    }

    /// Nothing is left of a command that was never on the device.
    fn vanish(&mut self, state: &mut StateGuard<'_>, error: ClientError) {
        state.intents.remove(&self.id);
        state.digests.remove(&self.id);
        state.view.change_sent(&self.id, |row, _| *row = None);
        self.is_changed = true;
        self.answer(state, &Err(error), false);
    }

    /// Nothing more can be found out for now.
    fn give_up(&mut self, state: &mut StateGuard<'_>, outcome: Outcome) {
        self.answer(state, &outcome, false);
        self.is_repeated = false;
        self.rest();
    }

    /// Sets the next look, unless one is due already.
    fn rest(&mut self) {
        if self.due.is_none() {
            self.due = Some(Instant::now() + pause(self.lookups));
            self.lookups = self.lookups.saturating_add(1);
        }
    }

    /// Tells everybody who waits, unless who submitted `waits` on. They get what the host replied to that call, unless
    /// it refused the command.
    fn answer(&mut self, state: &mut StateGuard<'_>, outcome: &Outcome, waits: bool) {
        self.publish(state);
        (self.is_asked, self.again) = (false, None);
        let reply = self.reply.take().filter(|_| is_accepted(outcome));
        let told = |(is_submit, _): &mut (bool, _)| !(waits && *is_submit);
        for (is_submit, asker) in self.askers.extract_if(.., told) {
            let own = reply.clone().filter(|_| is_submit);
            // Nobody has to wait for the answer.
            let _ = asker.send(own.map_or_else(|| outcome.clone(), |reply| Ok(Some(reply))));
        }
    }

    fn publish(&mut self, state: &mut StateGuard<'_>) {
        if std::mem::take(&mut self.is_changed) {
            state.retire_visible();
            state.publish();
        }
    }
}

fn is_accepted(outcome: &Outcome) -> bool {
    let receipt = outcome.as_ref().ok().and_then(Option::as_ref);
    receipt.and_then(SentPhase::of_receipt) == Some(SentPhase::Accepted)
}

/// Whether the host itself refused the call; after any other error the command may have arrived.
fn is_refusal(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Unauthorized(_)
            | ClientError::OwnerOnly(_)
            | ClientError::IncompatibleProtocol(_)
            | ClientError::InvalidArgument(_)
            | ClientError::InvalidPageCut(_)
            | ClientError::NotFound(_)
            | ClientError::Conflict(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_double_from_two_to_thirty_seconds() {
        let pauses = [0, 1, 2, 3, 4, 5, u32::MAX].map(|lookups| pause(lookups).as_secs());
        assert_eq!(pauses, [2, 4, 8, 16, 30, 30, 30]);
    }
}
