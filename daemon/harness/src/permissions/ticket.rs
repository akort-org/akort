//! Waiting for the owner: every commit is a reason to read the card again, and nothing else is.

use std::sync::Arc;

use akort_proto::v1;
use akort_providers::permission::{PermissionTicket, Verdict};
use tokio::sync::broadcast::{self, error::RecvError};

use super::card;
use crate::Io;
use crate::daemon::AkortDaemon;
use crate::storage::CommitBatch;

pub(super) type Commits = broadcast::Receiver<Arc<CommitBatch>>;

pub(super) struct CardTicket {
    daemon: Arc<AkortDaemon>,
    /// Subscribed before the card was last read, so an answer is either in the card or still to come here.
    commits: Commits,
    request_id: String,
}

impl CardTicket {
    pub(super) fn new(daemon: Arc<AkortDaemon>, commits: Commits, request_id: String) -> Self {
        Self {
            daemon,
            commits,
            request_id,
        }
    }

    fn decision(&self) -> Option<Verdict> {
        self.daemon.read(|state| {
            let request = state.get::<v1::OwnerRequest>(&self.request_id);
            let Some((request, card)) = request.and_then(|request| Some((request, card::read(request)?))) else {
                tracing::warn!(code = "permission_card_missing", request_id = %self.request_id, "a permission card is gone; its ask gets no answer");
                return Some(Verdict::Withdrawn);
            };
            card::decision(request, &card)
        })
    }
}

impl PermissionTicket for CardTicket {
    fn verdict(mut self: Box<Self>) -> Io<'static, Verdict> {
        Box::pin(async move {
            loop {
                if let Some(verdict) = self.decision() {
                    return verdict;
                }
                match self.commits.recv().await {
                    // After a gap the card itself still tells everything.
                    Ok(_) | Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => {
                        tracing::warn!(code = "permission_wait_ended", request_id = %self.request_id, "the daemon stopped while an ask waited for the owner");
                        return Verdict::Withdrawn;
                    }
                }
            }
        })
    }
}
