//! The host's activity journal: what a transaction changed, decided once at its end and written with it.

mod collector;
mod row;
#[cfg(test)]
mod tests;

use std::any::Any;
use std::collections::BTreeMap;

use akort_proto::v1;
use akort_proto::v1::{ActivityKind, ActivitySeverity};

use crate::import_scope::ImportOrigin;
use crate::ledger::pause_phase;
use crate::state::{Entity, TableEntity, account_status, agent_state};
use crate::storage::Tx;
use collector::Collector;
use row::Origins;

/// Who may see a recorded event, and which import it is removed with.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum DraftAudience {
    /// Everyone who reads the host, but only the importer when the event's thread was imported.
    #[default]
    HostReaders,
    /// The owner alone.
    Owner,
    /// The creator of one import, for an event about that import itself.
    Import(ImportOrigin),
}

/// One event for [`Tx::record_activity`]; titles, project and time are filled in when it is recorded.
#[derive(Debug, Clone)]
pub struct ActivityDraft {
    pub kind: ActivityKind,
    pub severity: ActivitySeverity,
    pub audience: DraftAudience,
    /// The agent it is about; its thread is used when `mission_id` is `None`.
    pub agent_id: Option<String>,
    /// The thread it is about; its project is used, whatever `project_id` says.
    pub mission_id: Option<String>,
    /// The project of an event without a thread.
    pub project_id: Option<String>,
    pub subject: Option<v1::Ref>,
    pub subject_title: String,
    /// From a fixed vocabulary; the type keeps provider output out.
    pub detail: &'static str,
}

impl ActivityDraft {
    /// An event about nothing in particular, for host readers; set the public fields that apply.
    pub fn new(kind: ActivityKind, severity: ActivitySeverity) -> Self {
        Self {
            kind,
            severity,
            audience: DraftAudience::default(),
            agent_id: None,
            mission_id: None,
            project_id: None,
            subject: None,
            subject_title: String::new(),
            detail: "",
        }
    }
}

/// What a row's state meant before the transaction first touched it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Before {
    Absent,
    Present(Option<ActivityKind>),
}

/// What a transaction has to say to the journal so far.
#[derive(Default)]
pub(crate) struct Journal {
    /// By entity kind, then row id; a rolled-back savepoint may leave a note, which then shows no difference.
    noted: BTreeMap<&'static str, BTreeMap<String, Before>>,
    pushed: Pushed,
}

/// The part of [`Journal`] a rolled-back savepoint takes back.
#[derive(Default, Clone)]
pub(crate) struct Pushed {
    collector: Collector,
    /// Agent id to the turn its provider completed.
    turns: BTreeMap<String, String>,
}

impl Journal {
    /// Notes what `previous` meant, the first time a transaction touches a row the journal watches.
    pub(crate) fn note<T: Entity>(&mut self, key: &str, previous: Option<&T>) {
        if !is_watched(T::KIND) {
            return;
        }
        let rows = self.noted.entry(T::KIND).or_default();
        if !rows.contains_key(key) {
            let before = previous.map_or(Before::Absent, |row| Before::Present(outcome_of(row)));
            rows.insert(key.to_owned(), before);
        }
    }

    pub(crate) fn mark(&self) -> Pushed {
        self.pushed.clone()
    }

    pub(crate) fn rewind(&mut self, mark: Pushed) {
        self.pushed = mark;
    }
}

fn is_watched(kind: &str) -> bool {
    [
        v1::Agent::KIND,
        v1::PullRequest::KIND,
        v1::Account::KIND,
        v1::RecoveryBatch::KIND,
        v1::RouteEvent::KIND,
    ]
    .contains(&kind)
}

/// The event a row stands for in its present state, if any.
fn outcome_of<T: Entity>(row: &T) -> Option<ActivityKind> {
    let row: &dyn Any = row;
    if let Some(agent) = row.downcast_ref::<v1::Agent>() {
        let failed = agent_state(agent) == Some(v1::AgentState::Failed);
        failed.then_some(ActivityKind::AgentFailed)
    } else if let Some(pr) = row.downcast_ref::<v1::PullRequest>() {
        match pr.queue_state.map(v1::MergeQueueState::try_from) {
            Some(Ok(v1::MergeQueueState::Merged)) => Some(ActivityKind::PrMerged),
            Some(Ok(v1::MergeQueueState::Failed)) => Some(ActivityKind::PrMergeFailed),
            _ => None,
        }
    } else if let Some(account) = row.downcast_ref::<v1::Account>() {
        let gone =
            account_status(account) == Some(v1::AccountLifecycleStatus::AccountStatusDisconnected);
        gone.then_some(ActivityKind::AccountDisconnected)
    } else if let Some(batch) = row.downcast_ref::<v1::RecoveryBatch>() {
        (batch.unresolved_count == 0).then_some(ActivityKind::LeadsResumed)
    } else if let Some(route) = row.downcast_ref::<v1::RouteEvent>() {
        match route.kind.map(v1::RouteEventKind::try_from) {
            Some(Ok(v1::RouteEventKind::Rollover)) => Some(ActivityKind::RouteRollover),
            Some(Ok(v1::RouteEventKind::Stopped)) => Some(ActivityKind::RouteStopped),
            Some(Ok(v1::RouteEventKind::Failback)) => Some(ActivityKind::RouteFailback),
            _ => None,
        }
    } else {
        None
    }
}

/// The severity of a net change or a finished thread.
fn net_severity(kind: ActivityKind) -> ActivitySeverity {
    match kind {
        ActivityKind::AgentFailed
        | ActivityKind::PrMergeFailed
        | ActivityKind::AccountDisconnected => ActivitySeverity::Error,
        ActivityKind::RouteRollover | ActivityKind::RouteStopped => ActivitySeverity::Warning,
        ActivityKind::RouteFailback => ActivitySeverity::Info,
        _ => ActivitySeverity::Success,
    }
}

impl Tx<'_> {
    /// Records one event for the activity journal; its row is written when this transaction ends successfully.
    ///
    /// - Call it at most once per event and subject, next to the write that makes the event true. A rolled-back
    ///   transaction or savepoint takes the event back.
    /// - Never call it for what the host sees by itself: failed agents, route events, merged or failed pull requests,
    ///   resumed leads and disconnected accounts. For a finished thread call [`Self::note_turn_completed`].
    /// - Titles, the project and the import that owns the event are read now, so write the thread, the project and the
    ///   import origin first.
    /// - It never fails the caller. An event with an unreadable import origin, with ids too long for a row, or beyond
    ///   the per-transaction limit is logged, and the owner gets one `EVENTS_NOT_RECORDED` row instead.
    /// - Texts are cut to their limits; ids never are.
    /// - `run_detached` never writes journal rows, so test a producer on an open `Store`.
    pub fn record_activity(&mut self, draft: ActivityDraft) {
        self.push_activity(draft, &mut Origins::new());
    }

    /// Notes that the provider completed `turn_id` of `agent_id`; call it only where a turn settles as completed.
    ///
    /// - It is no event yet. "Thread finished" is recorded at the end of the transaction, and only if the agent is a
    ///   root, this is still its current turn, it is `Waiting` with the turn settled, it has no hold and no pending
    ///   route, and its thread is live with no running or queued agent.
    /// - Never call it for a turn that failed, was cancelled, never ran, or was settled at boot or by an owner's
    ///   release: those leave the same state, and only this note tells them apart.
    /// - A rolled-back savepoint takes the note back, so a retry notes again. Noting a turn twice records it once.
    pub fn note_turn_completed(&mut self, agent_id: &str, turn_id: &str) {
        let turns = &mut self.journal.pushed.turns;
        turns.insert(agent_id.to_owned(), turn_id.to_owned());
    }

    fn push_activity(&mut self, draft: ActivityDraft, origins: &mut Origins) {
        let kind = draft.kind;
        let row = self.activity_row(draft, origins);
        let collector = &mut self.journal.pushed.collector;
        match row {
            Some(row) => collector.push(row),
            None => collector.lose(Some(kind as i32), 1),
        }
    }

    /// Whether the noted turn left its thread finished.
    fn has_finished(&self, agent_id: &str, turn_id: &str) -> bool {
        let state = self.state();
        let (Some(agent), Some(meta)) = (
            state.tables.agents.get(agent_id),
            state.internal.agents.get(agent_id),
        ) else {
            return false;
        };
        let is_root = agent.parent_id.as_deref().is_none_or(str::is_empty);
        let is_settled = meta.turn_id == turn_id && meta.turn_settled;
        let is_free =
            meta.hold.is_none() && meta.session_holds.is_empty() && meta.pending_route.is_none();
        if !is_root
            || !is_settled
            || !is_free
            || agent_state(agent) != Some(v1::AgentState::Waiting)
        {
            return false;
        }
        let mission = state.tables.missions.get(&meta.mission_id);
        if mission.is_none_or(|mission| pause_phase(mission) != v1::PausePhase::Live) {
            return false;
        }
        let counts = state.agent_counts(&meta.mission_id);
        counts.running == 0 && counts.queued == 0
    }

    /// The draft of a change this transaction made to the row `id`.
    fn net_draft(&self, kind: ActivityKind, id: String) -> ActivityDraft {
        let mut draft = ActivityDraft::new(kind, net_severity(kind));
        match kind {
            ActivityKind::RouteRollover
            | ActivityKind::RouteStopped
            | ActivityKind::RouteFailback => {
                draft.agent_id = self
                    .get::<v1::RouteEvent>(&id)
                    .map(|event| event.agent_id.clone());
            }
            ActivityKind::PrMerged | ActivityKind::PrMergeFailed => {
                if let Some(pr) = self.get::<v1::PullRequest>(&id) {
                    let lane = self.state().internal.nodes.get(&pr.lane_id);
                    draft.mission_id = lane.map(|meta| meta.mission_id.clone());
                    draft.subject_title = format!("#{} {}", pr.number, pr.branch);
                }
                draft.subject = Some(self.make_ref(v1::PullRequest::KIND, &id, 0));
            }
            ActivityKind::AccountDisconnected => {
                let account = self.get::<v1::Account>(&id);
                draft.subject_title = account.map(|a| a.label.clone()).unwrap_or_default();
                draft.subject = Some(self.make_ref(v1::Account::KIND, &id, 0));
            }
            ActivityKind::LeadsResumed => {
                draft.subject = Some(self.make_ref(v1::RecoveryBatch::KIND, &id, 0));
            }
            _ => draft.agent_id = Some(id),
        }
        draft
    }

    /// Decides what this transaction changed and writes its journal rows; the last step before it may commit.
    pub(crate) fn write_journal(&mut self) {
        let noted = std::mem::take(&mut self.journal.noted);
        let turns = std::mem::take(&mut self.journal.pushed.turns);
        let mut changes = Vec::new();
        self.net_changes::<v1::Agent>(&noted, &mut changes);
        self.net_changes::<v1::PullRequest>(&noted, &mut changes);
        self.net_changes::<v1::Account>(&noted, &mut changes);
        self.net_changes::<v1::RecoveryBatch>(&noted, &mut changes);
        self.net_changes::<v1::RouteEvent>(&noted, &mut changes);
        for (agent_id, turn_id) in turns {
            if self.has_finished(&agent_id, &turn_id) {
                changes.push((ActivityKind::ThreadFinished, agent_id));
            }
        }
        if changes.is_empty() && self.journal.pushed.collector.is_empty() {
            return;
        }
        changes.sort_by_key(|(kind, _)| std::cmp::Reverse(net_severity(*kind) as i32));
        let mut origins = Origins::new();
        for (kind, id) in changes {
            let draft = self.net_draft(kind, id);
            self.push_activity(draft, &mut origins);
        }
        let (mut rows, lost) = std::mem::take(&mut self.journal.pushed.collector).finish();
        if !lost.is_empty() {
            rows.push(self.lost_row(&lost));
        }
        if let Err(error) = self.store_journal(rows) {
            if self.sql().is_autocommit() {
                self.fail_row(v1::ActivityEvent::KIND, "", error);
            } else {
                tracing::error!(%error, "the activity journal is unusable; the events of this transaction are not recorded");
            }
        }
    }

    fn net_changes<T: TableEntity>(
        &self,
        noted: &BTreeMap<&'static str, BTreeMap<String, Before>>,
        changes: &mut Vec<(ActivityKind, String)>,
    ) {
        let Some(noted) = noted.get(T::KIND) else {
            return;
        };
        let rows = self.rows::<T>();
        for (id, before) in noted {
            let Some(after) = rows.get(id).and_then(outcome_of) else {
                continue;
            };
            let is_change = match before {
                Before::Absent => T::KIND == v1::RouteEvent::KIND,
                Before::Present(before) => {
                    T::KIND != v1::RouteEvent::KIND && *before != Some(after)
                }
            };
            if is_change {
                changes.push((after, id.clone()));
            }
        }
    }
}
