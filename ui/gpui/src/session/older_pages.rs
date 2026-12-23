//! Loading a thread's older messages, one page at a time, whichever surface asks.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use akort_client::{LoadOlder, ThreadWindow};
use gpui::{App, Context, SharedString};

use super::DesktopSession;
use crate::views::chat_view::registry;

/// Why a page is asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OlderTrigger {
    Button,
    /// The reader came near the oldest loaded message.
    Scroll,
    /// The loaded messages do not fill the viewport.
    Fill,
    /// A citation quotes a message that is not loaded.
    Citation,
}

/// What a conversation says above its oldest loaded message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum OlderStatus {
    /// The thread's first message is loaded.
    Start,
    /// No page has confirmed yet what comes before the loaded messages.
    Unknown,
    More,
    Loading,
    /// Asked for, but the thread itself is not loaded yet; the page follows once it is.
    Waiting,
    Failed(SharedString),
}

enum Stage {
    /// From the click until the call's outcome, which the store may announce late.
    Requested,
    Waiting {
        trigger: OlderTrigger,
        /// The window that could not be extended.
        window: Weak<ThreadWindow>,
    },
    /// A failure the window does not record itself, valid while it starts at the same message.
    Failed {
        reason: SharedString,
        oldest: Option<String>,
    },
}

#[derive(Default)]
pub(in crate::session) struct OlderPages(HashMap<String, Stage>);

fn redraw(thread_id: &str, cx: &mut App) {
    for view in registry::views_of(thread_id, cx) {
        view.update(cx, |_, cx| cx.notify());
    }
}

impl DesktopSession {
    pub(crate) fn older_status(&self, thread_id: &str) -> OlderStatus {
        let Some(window) = self.snapshot.transcript.thread(thread_id) else {
            return OlderStatus::Unknown;
        };
        let older = window.older();
        let stage = self.older.0.get(thread_id);
        if older.loading || matches!(stage, Some(Stage::Requested)) {
            return OlderStatus::Loading;
        }
        if matches!(stage, Some(Stage::Waiting { .. })) {
            return OlderStatus::Waiting;
        }
        if let Some(reason) = &older.error {
            return OlderStatus::Failed(SharedString::from(reason.clone()));
        }
        if !older.has_more {
            return if window.is_stale() {
                OlderStatus::Unknown
            } else {
                OlderStatus::Start
            };
        }
        match stage {
            Some(Stage::Failed { reason, oldest }) if oldest.as_ref() == window.id(0) => {
                OlderStatus::Failed(reason.clone())
            }
            _ => OlderStatus::More,
        }
    }

    /// The request that waited for the thread, once its window is another one that a page has confirmed.
    pub(crate) fn due_older_request(&self, thread_id: &str) -> Option<OlderTrigger> {
        let Some(Stage::Waiting { trigger, window }) = self.older.0.get(thread_id) else {
            return None;
        };
        let now = self.snapshot.transcript.thread(thread_id)?;
        let is_same = Weak::ptr_eq(window, &Arc::downgrade(now));
        (!is_same && !now.is_stale()).then_some(*trigger)
    }

    /// Asks for the page before the thread's window, unless one is on its way; never call it while drawing.
    pub(crate) fn request_older(
        &mut self,
        thread_id: &str,
        trigger: OlderTrigger,
        cx: &mut Context<Self>,
    ) {
        let status = self.older_status(thread_id);
        match status {
            OlderStatus::More | OlderStatus::Failed(_) | OlderStatus::Waiting => {}
            OlderStatus::Loading | OlderStatus::Start | OlderStatus::Unknown => {
                tracing::debug!(%thread_id, ?trigger, ?status, "older messages not requested");
                return;
            }
        }
        tracing::debug!(%thread_id, ?trigger, "older messages requested");
        let transcript = Arc::clone(&self.snapshot.transcript);
        self.older.0.retain(|id, stage| {
            matches!(stage, Stage::Requested) || transcript.thread(id).is_some()
        });
        self.older.0.insert(thread_id.to_owned(), Stage::Requested);
        redraw(thread_id, cx);
        let call = self.rt.spawn(self.store.load_older(thread_id));
        let thread_id = thread_id.to_owned();
        cx.spawn(async move |this, cx| {
            let outcome = match call.await {
                Ok(outcome) => outcome.map_err(|error| error.to_string()),
                Err(error) => {
                    tracing::error!(%error, %thread_id, "the load of older messages died");
                    Err(error.to_string())
                }
            };
            this.update(cx, |session, cx| {
                // The page and the end of its load show in the same frame.
                session.receive_store_snapshot(session.store.snapshot(), cx);
                session.settle_older(&thread_id, trigger, outcome, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Takes in how a load ended, after the snapshot that has its page.
    fn settle_older(
        &mut self,
        thread_id: &str,
        trigger: OlderTrigger,
        outcome: Result<LoadOlder, String>,
        cx: &mut Context<Self>,
    ) {
        let window = self.snapshot.transcript.thread(thread_id);
        let next = match (outcome, window) {
            (Ok(LoadOlder::Loaded { rows }), _) => {
                tracing::debug!(%thread_id, ?trigger, rows, "older messages loaded");
                None
            }
            (Ok(LoadOlder::NothingOlder), _) => {
                tracing::debug!(%thread_id, ?trigger, "the thread's first message is loaded");
                None
            }
            (Ok(LoadOlder::AlreadyLoading), _) => {
                tracing::debug!(%thread_id, ?trigger, "older messages are loading already");
                None
            }
            (Ok(LoadOlder::Superseded), _) => {
                tracing::info!(%thread_id, ?trigger, "older page dropped; the thread was loaded anew");
                None
            }
            (Ok(LoadOlder::NotResident), Some(window)) => {
                tracing::info!(%thread_id, ?trigger, "older messages wait until the thread is loaded");
                Some(Stage::Waiting {
                    trigger,
                    window: Arc::downgrade(window),
                })
            }
            (Err(reason), Some(window)) => {
                tracing::warn!(%thread_id, ?trigger, %reason, "older messages not loaded");
                Some(Stage::Failed {
                    reason: reason.into(),
                    oldest: window.id(0).cloned(),
                })
            }
            (Ok(LoadOlder::NotResident) | Err(_), None) => {
                tracing::info!(%thread_id, ?trigger, "the thread was closed before its older messages came");
                None
            }
        };
        match next {
            Some(stage) => self.older.0.insert(thread_id.to_owned(), stage),
            None => self.older.0.remove(thread_id),
        };
        redraw(thread_id, cx);
    }
}

#[cfg(test)]
#[path = "older_pages_tests.rs"]
mod tests;
