//! Which asks of a session are open, and the tasks that answer them.

use std::collections::BTreeSet;

use akort_providers::permission::AskKey;
use tokio::task::JoinSet;

use super::super::*;

/// The asks of one session and the tasks that answer them.
pub(crate) struct Permissions {
    asks: Mutex<Asks>,
    /// One reconcile at a time, so a card that is gone is closed once.
    pub(super) reconciling: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct Asks {
    /// The session was stopped or replaced; nothing may be sent any more.
    retired: bool,
    /// Reattached, and it is not known yet whether a turn is running: asks stay open until one is adopted or delivered.
    undecided: bool,
    /// The last list could not be read, so an old ask may still block the host.
    unlisted: bool,
    open: BTreeMap<String, OpenAsk>,
    /// Requests that ended while a list read earlier may still name them; kept only while `listing`.
    ended: BTreeSet<String>,
    listing: bool,
    tasks: JoinSet<()>,
}

pub(super) struct OpenAsk {
    pub(super) key: Option<AskKey>,
    pub(super) stage: Stage,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    /// Its card is not committed yet.
    Recording,
    Waiting,
    /// The answer named here may have reached the server.
    Replying(&'static str),
}

pub(super) enum Begun {
    Started,
    /// The server closed the request while its card was being written.
    Ended,
    Retired,
}

/// Ends the time in which a list may be out of date.
pub(super) struct Listing<'a>(&'a Permissions);

impl Drop for Listing<'_> {
    fn drop(&mut self) {
        let mut asks = self.0.asks.lock();
        asks.listing = false;
        asks.ended.clear();
    }
}

impl Permissions {
    /// For a session this process opens, so any ask without a turn is nobody's.
    pub(crate) fn opened() -> Self {
        Self {
            asks: Mutex::default(),
            reconciling: tokio::sync::Mutex::new(()),
        }
    }

    /// For a session an earlier daemon process may have left in the middle of a turn.
    pub(crate) fn reattached() -> Self {
        let permissions = Self::opened();
        permissions.asks.lock().undecided = true;
        permissions
    }

    /// Ends every wait for the owner and lets no further reply out.
    pub(crate) fn retire(&self) {
        let mut asks = self.asks.lock();
        asks.retired = true;
        asks.open.clear();
        asks.tasks.abort_all();
    }

    /// A turn is known now; `true` if asks were left open until then and need a reconcile.
    pub(crate) fn decide(&self) -> bool {
        let mut asks = self.asks.lock();
        let undecided = std::mem::take(&mut asks.undecided);
        std::mem::take(&mut asks.unlisted) || undecided
    }

    pub(super) fn undecided(&self) -> bool {
        self.asks.lock().undecided
    }

    /// Runs `work` as the session's own task, unless the session is over.
    pub(super) fn spawn(&self, work: impl Future<Output = ()> + Send + 'static) {
        let mut asks = self.asks.lock();
        if !asks.retired {
            while asks.tasks.try_join_next().is_some() {}
            asks.tasks.spawn(work);
        }
    }

    pub(super) fn start_listing(&self) -> Listing<'_> {
        self.asks.lock().listing = true;
        Listing(self)
    }

    /// Takes the ask for one handler; `false` if it is handled, over, or the session is.
    pub(super) fn claim(&self, id: &str, key: Option<AskKey>) -> bool {
        let mut asks = self.asks.lock();
        if asks.retired || asks.open.contains_key(id) || asks.ended.contains(id) {
            return false;
        }
        let stage = Stage::Recording;
        asks.open.insert(id.to_owned(), OpenAsk { key, stage });
        true
    }

    /// Starts the task that answers a claimed ask, now that its card is committed.
    pub(super) fn begin(
        &self,
        id: &str,
        answer: impl Future<Output = ()> + Send + 'static,
    ) -> Begun {
        {
            let mut asks = self.asks.lock();
            if asks.retired {
                return Begun::Retired;
            }
            match asks.open.get_mut(id) {
                Some(ask) => ask.stage = Stage::Waiting,
                None => return Begun::Ended,
            }
        }
        self.spawn(answer);
        Begun::Started
    }

    /// Notes that `decision` is about to be sent; `false` if the ask is over.
    pub(super) fn replying(&self, id: &str, decision: &'static str) -> bool {
        let mut asks = self.asks.lock();
        match asks.open.get_mut(id) {
            Some(ask) => {
                ask.stage = Stage::Replying(decision);
                true
            }
            None => false,
        }
    }

    pub(super) fn is_open(&self, id: &str) -> bool {
        self.asks.lock().open.contains_key(id)
    }

    /// Ends one ask. Only one caller gets it, so its card is confirmed or closed once.
    pub(super) fn finish(&self, id: &str) -> Option<OpenAsk> {
        let mut asks = self.asks.lock();
        if asks.listing {
            asks.ended.insert(id.to_owned());
        }
        asks.open.remove(id)
    }

    pub(super) fn stage(&self, id: &str) -> Option<Stage> {
        self.asks.lock().open.get(id).map(|ask| ask.stage)
    }

    pub(super) fn note_unlisted(&self) {
        self.asks.lock().unlisted = true;
    }

    pub(super) fn has_ended(&self, id: &str) -> bool {
        self.asks.lock().ended.contains(id)
    }

    #[cfg(test)]
    pub(crate) fn open_asks(&self) -> usize {
        self.asks.lock().open.len()
    }
}
