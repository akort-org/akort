//! Taking over the open turn of a session that outlived the daemon which delivered it.

use super::Hibernator;
use crate::pool::{ReattachRefused, RuntimeAdapter};
use crate::session_store::SessionHandle;
use crate::state::ActiveAttempt;

pub(super) enum TrackAttempt {
    Tracked,
    Hold,
    Refused(ReattachRefused),
}

impl Hibernator {
    /// Reattaches a live session and resumes terminal tracking for an acknowledged attempt in the ledger.
    pub(super) async fn reattach_and_track(
        &self,
        handle: &SessionHandle,
        adapter: &dyn RuntimeAdapter,
        attempt: &ActiveAttempt,
    ) -> TrackAttempt {
        let reattached = match self.reattach_verified(handle, adapter).await {
            Ok(reattached) => reattached,
            Err(refused) => return TrackAttempt::Refused(refused),
        };
        let Some(ledger) = &self.ledger else {
            return TrackAttempt::Hold;
        };
        let resumed = ledger
            .resume_tracking(&handle.key.agent_id, attempt, adapter, &reattached.launch)
            .await;
        match resumed {
            Ok(()) => TrackAttempt::Tracked,
            Err(_) => TrackAttempt::Hold,
        }
    }
}
