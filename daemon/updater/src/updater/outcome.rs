//! How the last update ended: saved with the state it ends, and told to the activity journal exactly once.

use akort_proto::v1::event::Change;
use akort_proto::v1::{ActivityKind, ActivitySeverity, IssueCode};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::error::{DaemonError, Rejection, issue};
use crate::storage::{self, Tx};
use crate::updater::control::{
    PersistedUpdateState, ms_to_timestamp, update_ref, write_persisted_state,
};
use akort_daemon_kernel::activity::{ActivityDraft, DraftAudience};
use akort_daemon_kernel::event_scope::UPDATE_STATUS_KIND;

const OUTCOME_META_KEY: &str = "updater.outcome";
const JOURNALED_META_KEY: &str = "updater.journaled_outcome";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    Installed,
    RolledBack,
    Failed,
}

impl OutcomeKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::RolledBack => "rolled_back",
            Self::Failed => "failed",
        }
    }
}

/// The last way an update ended. It is a `meta` entry of its own, so older binaries still read the saved state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateOutcome {
    /// Names this one end; the journal has a row for it once `updater.journaled_outcome` equals it.
    key: String,
    kind: OutcomeKind,
    version: String,
    at_ms: i64,
}

impl UpdateOutcome {
    /// The end of the activation or desktop swap `update_id`; repeating it gives the same key.
    pub fn of_update(
        update_id: &str,
        kind: OutcomeKind,
        version: Option<&str>,
        at_ms: i64,
    ) -> Self {
        let version = version.unwrap_or_else(|| {
            tracing::warn!(
                update_id,
                "the version of an ended update is unknown; its outcome names none"
            );
            ""
        });
        Self {
            key: format!("{update_id}:{}", kind.as_str()),
            kind,
            version: version.to_owned(),
            at_ms,
        }
    }

    /// A background download that failed; every attempt has its own id, also for the same candidate.
    pub(crate) fn of_failed_download(attempt_id: &str, version: &str, at_ms: i64) -> Self {
        Self {
            key: format!("stage:{attempt_id}"),
            kind: OutcomeKind::Failed,
            version: version.to_owned(),
            at_ms,
        }
    }

    /// Saves this as the last outcome; call it in the SQL transaction that writes the state it ends.
    pub fn save(&self, sql: &Connection) -> Result<(), DaemonError> {
        storage::set_meta(sql, OUTCOME_META_KEY, &serde_json::to_string(self)?)
    }

    fn draft(&self, env: &str) -> ActivityDraft {
        let (kind, severity) = match self.kind {
            OutcomeKind::Installed => (ActivityKind::UpdateInstalled, ActivitySeverity::Success),
            OutcomeKind::RolledBack => (ActivityKind::UpdateRolledBack, ActivitySeverity::Warning),
            OutcomeKind::Failed => (ActivityKind::UpdateFailed, ActivitySeverity::Error),
        };
        let mut draft = ActivityDraft::new(kind, severity);
        draft.audience = DraftAudience::Owner;
        draft.subject = Some(update_ref(env, &self.key, 0));
        draft.subject_title = self.version.clone();
        draft
    }
}

/// Saves the updater state from a host transaction, journals an outcome saved before it, and signals the change once.
pub fn store_update_state(tx: &mut Tx, state: &PersistedUpdateState) -> Result<(), Rejection> {
    write_persisted_state(tx.sql, state)?;
    announce_update_state(tx).map_err(|error| refuse_unsaved("journal the update outcome", error))
}

/// Logs what storage refused to do and refuses the transaction, which then changes nothing.
pub fn refuse_unsaved(what: &'static str, error: DaemonError) -> Rejection {
    tracing::error!(what, %error, "an updater transaction is refused");
    issue(IssueCode::GateBlocked)
}

/// The second half of [`store_update_state`], for a host transaction that wrote the state through its connection.
pub fn announce_update_state(tx: &mut Tx) -> Result<(), DaemonError> {
    record_unjournaled_outcome(tx)?;
    signal_update_status(tx);
    Ok(())
}

/// Journals an outcome saved where no event could be written, and signals it; a no-op once it is journaled.
pub fn journal_update_outcome(tx: &mut Tx) -> Result<(), DaemonError> {
    if record_unjournaled_outcome(tx)? {
        signal_update_status(tx);
    }
    Ok(())
}

/// The outcome key and its mark share the journal's database, so a restored backup takes all three back together.
fn record_unjournaled_outcome(tx: &mut Tx) -> Result<bool, DaemonError> {
    let Some(raw) = storage::read_meta(tx.sql, OUTCOME_META_KEY)? else {
        return Ok(false);
    };
    let outcome: UpdateOutcome = match serde_json::from_str(&raw) {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::error!(%error, "{OUTCOME_META_KEY} does not decode; that outcome is not journaled");
            return Ok(false);
        }
    };
    if storage::read_meta(tx.sql, JOURNALED_META_KEY)?.as_deref() == Some(outcome.key.as_str()) {
        return Ok(false);
    }
    // A journal that cannot take the row must not block the update; the key stays, so the next write or boot tries again.
    if !tx.record_saved_activity(outcome.draft(tx.env), ms_to_timestamp(outcome.at_ms)) {
        return Ok(false);
    }
    storage::set_meta(tx.sql, JOURNALED_META_KEY, &outcome.key)?;
    Ok(true)
}

fn signal_update_status(tx: &mut Tx) {
    let changed = tx.make_ref(UPDATE_STATUS_KIND, "current", 0);
    tx.emit(Change::Invalidated(changed));
}

#[cfg(test)]
mod tests;
