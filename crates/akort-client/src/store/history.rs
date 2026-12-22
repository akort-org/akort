//! Loading the messages before a thread's window.

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::sync::oneshot;

use super::state_cell::Operation;
use super::{AkortStore, Inner, State};
use crate::client::Rpc;
use crate::transcripts::{LoadOlder, ReadId};
use crate::{ClientError, v1};

pub(super) mod walk;

use walk::{Ask, Step, Walk};

impl AkortStore {
    /// Loads the page of messages before the thread's window and puts it in front.
    ///
    /// `ThreadWindow::older` shows the load from this call on, and its failure. Dropping the future ends the
    /// load, polled or not. A window with nothing to continue from is first checked against the newest messages.
    pub fn load_older(&self, thread_id: &str) -> Rpc<LoadOlder> {
        let (reply, begun) = oneshot::channel();
        let load = OlderLoad {
            inner: Arc::clone(&self.inner),
            thread_id: thread_id.to_owned(),
            load: ReadId::next(),
            is_finished: false,
        };
        self.inner.state.submit(Operation::BeginOlder(OlderCall {
            thread_id: load.thread_id.clone(),
            load: load.load,
            reply: Mutex::new(Some(reply)),
        }));
        Box::pin(load.run(begun))
    }
}

type Begun = Result<Walk, LoadOlder>;

/// A call that waits for the state; the answer goes to its future.
#[derive(Debug)]
pub(super) struct OlderCall {
    pub(super) thread_id: String,
    pub(super) load: ReadId,
    reply: Mutex<Option<oneshot::Sender<Begun>>>,
}

impl OlderCall {
    /// Returns whether a load began.
    pub(super) fn begin(&self, state: &mut State) -> bool {
        let begun = state.begin_older(&self.thread_id, self.load);
        let has_begun = begun.is_ok();
        let reply = self.reply.lock().take();
        if reply.is_some_and(|reply| reply.send(begun).is_err()) {
            tracing::debug!(thread_id = %self.thread_id, "older messages are no longer wanted");
        }
        has_begun
    }
}

/// The one load in flight for a thread; dropping it unfinished clears the window's `loading`.
struct OlderLoad {
    inner: Arc<Inner>,
    thread_id: String,
    load: ReadId,
    is_finished: bool,
}

impl OlderLoad {
    async fn run(mut self, begun: oneshot::Receiver<Begun>) -> Result<LoadOlder, ClientError> {
        let Walk { mut ask, max_pages } = match begun.await {
            Ok(Ok(walk)) => walk,
            Ok(Err(refused)) => {
                self.is_finished = true;
                return Ok(refused);
            }
            Err(_) => return Err(ClientError::Closed),
        };
        for _ in 0..max_pages {
            let response = self.inner.client.list_transcript(self.request(&ask)).await;
            let step = match response {
                Ok(response) => self.install(response, &ask),
                Err(error) => return self.fail(error),
            };
            match step {
                Ok(Step::Done(outcome)) => return Ok(outcome),
                Ok(Step::Next(next)) => ask = next,
                Err(error) => return self.fail(error),
            }
        }
        tracing::warn!(thread_id = %self.thread_id, max_pages, "older pages never reached a message that is not loaded");
        self.fail(ClientError::IncompatibleProtocol(format!(
            "{max_pages} older pages held only loaded messages"
        )))
    }

    fn request(&self, ask: &Ask) -> v1::ListTranscriptRequest {
        v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: self.inner.scope.environment_id.clone(),
                    thread_id: Some(self.thread_id.clone()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: u32::try_from(ask.rows).unwrap_or(u32::MAX),
                    page_token: ask.token.as_ref().map_or_else(String::new, |t| t.0.clone()),
                }),
                direction: Some(v1::Direction::Backward as i32),
                ..Default::default()
            }),
            bounds: None,
        }
    }

    fn install(
        &mut self,
        response: v1::ListTranscriptResponse,
        ask: &Ask,
    ) -> Result<Step, ClientError> {
        let mut state = self.inner.state.lock();
        let has_followed = state.follow_epoch();
        let step = state.install_older(&self.thread_id, self.load, response, ask);
        let is_superseded = matches!(step, Ok(Step::Done(LoadOlder::Superseded)));
        self.is_finished = matches!(step, Ok(Step::Done(_)));
        if has_followed || !is_superseded {
            self.inner.publish(&mut state);
        }
        step
    }

    fn fail(mut self, error: ClientError) -> Result<LoadOlder, ClientError> {
        self.is_finished = true;
        let mut state = self.inner.state.lock();
        if !state.fail_older(&self.thread_id, self.load, &error) {
            tracing::debug!(%error, thread_id = %self.thread_id, "failure of an older page that is no longer wanted");
            return Ok(LoadOlder::Superseded);
        }
        tracing::warn!(%error, thread_id = %self.thread_id, "older messages not loaded");
        self.inner.publish(&mut state);
        Err(error)
    }
}

impl Drop for OlderLoad {
    fn drop(&mut self) {
        if self.is_finished {
            return;
        }
        tracing::debug!(thread_id = %self.thread_id, "load of older messages abandoned");
        self.inner.state.submit(Operation::EndOlder {
            thread_id: std::mem::take(&mut self.thread_id),
            load: self.load,
        });
    }
}
