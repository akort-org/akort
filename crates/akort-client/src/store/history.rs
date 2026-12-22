//! Loading the messages before a thread's window.

use std::sync::Arc;

use super::state_cell::StateGuard;
use super::{AkortStore, Inner, State};
use crate::client::Rpc;
use crate::transcripts::{LoadOlder, PageToken, ThreadWindow};
use crate::{ClientError, v1};

const OLDER_PAGE_ROWS: usize = 50;
/// The largest page a host serves.
const MAX_PAGE_ROWS: usize = 500;
/// Pages read past already loaded rows before giving up on a host that repeats itself.
const MAX_WALKED_PAGES: usize = 64;

impl AkortStore {
    /// Loads the page of messages before the thread's window and puts it in front.
    ///
    /// `ThreadWindow::older` shows the load and its failure. Dropping the call ends the load.
    pub fn load_older(&self, thread_id: &str) -> Rpc<LoadOlder> {
        let inner = Arc::clone(&self.inner);
        let thread_id = thread_id.to_owned();
        Box::pin(async move { load_older(inner, thread_id).await })
    }
}

/// The one load in flight for a thread; dropping it unfinished clears the window's `loading`.
struct OlderLoad {
    inner: Arc<Inner>,
    thread_id: String,
    /// The window generation the load began on; a window with another one is not the same run.
    generation: u64,
    is_finished: bool,
}

/// Where a load starts: after `token`, or at the newest message when the window has none.
struct Start {
    token: Option<PageToken>,
    rows: usize,
}

enum Step {
    Done(LoadOlder),
    /// The page held only loaded rows, so the next one is due.
    Next(PageToken),
}

async fn load_older(inner: Arc<Inner>, thread_id: String) -> Result<LoadOlder, ClientError> {
    let (
        mut load,
        Start {
            mut token,
            mut rows,
        },
    ) = match OlderLoad::begin(inner, thread_id) {
        Ok(begun) => begun,
        Err(outcome) => return Ok(outcome),
    };
    for _ in 0..MAX_WALKED_PAGES {
        let request = load.request(token.as_ref(), rows);
        let step = match load.inner.client.list_transcript(request).await {
            Ok(response) => load.install(response, token.is_none()),
            Err(error) => Err(error),
        };
        match step {
            Ok(Step::Done(outcome)) => return Ok(outcome),
            Ok(Step::Next(next)) => (token, rows) = (Some(next), OLDER_PAGE_ROWS),
            Err(error) => return Err(load.fail(error)),
        }
    }
    Err(load.fail(ClientError::IncompatibleProtocol(
        "older pages never reach a message that is not loaded".into(),
    )))
}

impl OlderLoad {
    fn begin(inner: Arc<Inner>, thread_id: String) -> Result<(Self, Start), LoadOlder> {
        let mut state = inner.state.lock();
        let window = state
            .view
            .transcript
            .thread(&thread_id)
            .filter(|window| !window.is_provisional())
            .ok_or(LoadOlder::NotResident)?;
        if window.older().loading {
            return Err(LoadOlder::AlreadyLoading);
        }
        if !window.older().has_more {
            return Err(LoadOlder::NothingOlder);
        }
        let token = window.older().page_token.clone();
        let start = Start {
            rows: match &token {
                Some(_) => OLDER_PAGE_ROWS,
                None => (window.len() + OLDER_PAGE_ROWS).min(MAX_PAGE_ROWS),
            },
            token,
        };
        let generation = window.coverage().generation;
        state.view.change_older(&thread_id, |older| {
            older.loading = true;
            older.error = None;
        });
        inner.publish(&mut state);
        drop(state);
        let load = Self {
            inner,
            thread_id,
            generation,
            is_finished: false,
        };
        Ok((load, start))
    }

    fn request(&self, token: Option<&PageToken>, rows: usize) -> v1::ListTranscriptRequest {
        v1::ListTranscriptRequest {
            window: Some(v1::Window {
                target: Some(v1::Target {
                    environment_id: self.inner.scope.environment_id.clone(),
                    thread_id: Some(self.thread_id.clone()),
                    ..Default::default()
                }),
                page: Some(v1::PageRequest {
                    page_size: u32::try_from(rows).unwrap_or(u32::MAX),
                    page_token: token.map(|token| token.0.clone()).unwrap_or_default(),
                }),
                direction: Some(v1::Direction::Backward as i32),
                ..Default::default()
            }),
            bounds: None,
        }
    }

    /// The window, if it is still the run this load began on.
    fn window<'a>(&self, state: &'a State) -> Option<&'a Arc<ThreadWindow>> {
        let window = state.view.transcript.thread(&self.thread_id)?;
        (window.coverage().generation == self.generation && window.older().loading)
            .then_some(window)
    }

    fn install(
        &mut self,
        response: v1::ListTranscriptResponse,
        is_newest: bool,
    ) -> Result<Step, ClientError> {
        let inner = Arc::clone(&self.inner);
        let mut state = inner.state.lock();
        let epoch = response.at.map(|at| at.stream_epoch).unwrap_or_default();
        let Some(window) = self.window(&state) else {
            return Ok(self.supersede(&mut state, "the window was replaced"));
        };
        if !epoch.is_empty()
            && window
                .coverage()
                .epoch
                .as_deref()
                .is_some_and(|held| *held != *epoch)
        {
            return Ok(self.supersede(&mut state, "the page is from another stream epoch"));
        }
        let page = state
            .view
            .admit_page(&self.thread_id, response.rows, response.page);
        let has_more = page.has_more;
        let next = page.token.clone();
        if is_newest
            && self
                .window(&state)
                .is_some_and(|window| !window.meets(&page))
        {
            return Ok(self.supersede(&mut state, "the newest page does not reach the window"));
        }
        let rows = Arc::make_mut(&mut state.view.transcript)
            .change_thread(&self.thread_id, |window| window.merge_older(page))
            .unwrap_or(0);
        if rows == 0 && has_more {
            return next.map(Step::Next).ok_or_else(|| {
                ClientError::IncompatibleProtocol("older page without a token for the next".into())
            });
        }
        self.end(&mut state, |_| {});
        Ok(Step::Done(if rows == 0 {
            LoadOlder::NothingOlder
        } else {
            LoadOlder::Loaded { rows }
        }))
    }

    fn supersede(&mut self, state: &mut StateGuard<'_>, reason: &str) -> Step {
        tracing::debug!(thread_id = %self.thread_id, reason, "older page dropped");
        self.end(state, |_| {});
        Step::Done(LoadOlder::Superseded)
    }

    fn fail(&mut self, error: ClientError) -> ClientError {
        tracing::warn!(%error, thread_id = %self.thread_id, "older messages not loaded");
        let inner = Arc::clone(&self.inner);
        // A refused token never works again; without one the next attempt starts at the newest message.
        let is_refused = matches!(
            error,
            ClientError::InvalidArgument(_) | ClientError::InvalidPageCut(_)
        );
        self.end(&mut inner.state.lock(), |older| {
            older.error = Some(error.to_string());
            if is_refused {
                older.page_token = None;
            }
        });
        error
    }

    /// Clears `loading` and publishes, unless the window is no longer this load's.
    fn end(&mut self, state: &mut StateGuard<'_>, change: impl FnOnce(&mut crate::OlderState)) {
        if std::mem::replace(&mut self.is_finished, true) || self.window(state).is_none() {
            return;
        }
        state.view.change_older(&self.thread_id, |older| {
            older.loading = false;
            change(older);
        });
        state.view.follow_window(&self.thread_id);
        self.inner.publish(state);
    }
}

impl Drop for OlderLoad {
    fn drop(&mut self) {
        if self.is_finished {
            return;
        }
        tracing::debug!(thread_id = %self.thread_id, "load of older messages abandoned");
        let inner = Arc::clone(&self.inner);
        self.end(&mut inner.state.lock(), |_| {});
    }
}
