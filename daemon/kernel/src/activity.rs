//! The host's activity journal: what a transaction changed, decided once at its end and written with it.

mod collector;
mod row;
#[cfg(test)]
mod tests;

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};

use akort_proto::MAX_ACTIVITY_ROW_BYTES;
use akort_proto::v1;
use akort_proto::v1::{ActivityKind, ActivitySeverity};
use prost::Message;

use crate::event_scope::activity_floor;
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

/// What watched rows meant before, by entity kind, then row id.
type Noted = BTreeMap<&'static str, BTreeMap<String, Before>>;

/// What a transaction has to say to the journal so far.
#[derive(Default)]
pub(crate) struct Journal {
    noted: Noted,
    /// The keys of `noted` in the order they came, so a savepoint can take its own back.
    order: Vec<(&'static str, String)>,
    pushed: Pushed,
}

/// The events of [`Journal`] that were reported, not seen.
#[derive(Default, Clone)]
pub(crate) struct Pushed {
    collector: Collector,
    /// Agent id to the turn its provider completed.
    turns: BTreeMap<String, String>,
}

/// A [`Journal`] as it was when a savepoint opened.
pub(crate) struct JournalMark {
    noted: usize,
    pushed: Pushed,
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
            self.order.push((T::KIND, key.to_owned()));
        }
    }

    pub(crate) fn mark(&self) -> JournalMark {
        JournalMark {
            noted: self.order.len(),
            pushed: self.pushed.clone(),
        }
    }

    /// Forgets what a rolled-back savepoint noted and reported.
    pub(crate) fn rewind(&mut self, mark: JournalMark) {
        for (kind, key) in self.order.drain(mark.noted..) {
            if let Some(rows) = self.noted.get_mut(kind) {
                rows.remove(&key);
            }
        }
        self.pushed = mark.pushed;
    }

    fn is_idle(&self) -> bool {
        self.order.is_empty() && self.pushed.turns.is_empty() && self.pushed.collector.is_empty()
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
    /// - An empty `mission_id`, or an `agent_id` whose thread is unknown, is never shown to host readers: that event
    ///   is lost. Leave both `None` for an event without a thread.
    /// - It never fails the caller. An event that is lost, has an unreadable import origin or ids too long for a row, or
    ///   is beyond the per-transaction limit is logged, and the owner gets one `EVENTS_NOT_RECORDED` row instead.
    /// - Texts are cut to their limits; ids never are.
    /// - `run_detached` never writes journal rows, so test a producer on an open `Store`.
    pub fn record_activity(&mut self, draft: ActivityDraft) {
        let kind = draft.kind;
        let row = self.activity_row(draft, self.rows::<v1::Agent>(), &mut Origins::new());
        self.journal.pushed.collector.take(kind, row);
    }

    /// Records an event that was saved earlier, with the time it happened; `false` when its row could not be written.
    ///
    /// - Only the updater may call it: a rollback ends an update where no event can be written, so it saves its outcome
    ///   and journals it at a later boot. Every other event happens in its own transaction and has that time.
    /// - After `false` nothing is recorded or counted as lost; keep the saved event and try again later.
    pub fn record_saved_activity(
        &mut self,
        draft: ActivityDraft,
        occurred_at: prost_types::Timestamp,
    ) -> bool {
        let kind = draft.kind.as_str_name();
        if let Err(error) = activity_floor(self.sql()) {
            tracing::error!(kind, %error, "the activity journal is unusable; a saved event is not recorded yet");
            return false;
        }
        let row = self.activity_row(draft, self.rows::<v1::Agent>(), &mut Origins::new());
        let Some(row) = row.map(|row| v1::ActivityEvent {
            occurred_at: Some(occurred_at),
            ..row
        }) else {
            return false;
        };
        if !fits_at_any_floor(&row) {
            tracing::error!(
                kind,
                "a saved event does not fit a journal row; it is not recorded yet"
            );
            return false;
        }
        self.journal.pushed.collector.push(row);
        true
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

    /// The agents among the noted `turns` that left their thread finished; `agents` is walked at most once.
    fn finished(
        &self,
        turns: BTreeMap<String, String>,
        agents: &BTreeMap<String, v1::Agent>,
    ) -> Vec<String> {
        let state = self.state();
        let metas = &state.internal.agents;
        let mut candidates = Vec::new();
        for (agent_id, turn_id) in turns {
            let (Some(agent), Some(meta)) = (agents.get(&agent_id), metas.get(&agent_id)) else {
                continue;
            };
            let is_root = agent.parent_id.as_deref().is_none_or(str::is_empty);
            let is_settled = meta.turn_id == turn_id && meta.turn_settled;
            let is_free = meta.hold.is_none()
                && meta.session_holds.is_empty()
                && meta.pending_route.is_none();
            let is_waiting = agent_state(agent) == Some(v1::AgentState::Waiting);
            let mission = state.tables.missions.get(&meta.mission_id);
            let is_live = mission.is_some_and(|m| pause_phase(m) == v1::PausePhase::Live);
            if is_root && is_settled && is_free && is_waiting && is_live {
                candidates.push((agent_id, meta.mission_id.as_str()));
            }
        }
        if candidates.is_empty() {
            return Vec::new();
        }
        let mut quiet: BTreeSet<&str> = candidates.iter().map(|(_, mission)| *mission).collect();
        for (id, agent) in agents {
            let is_busy = matches!(
                agent_state(agent),
                Some(v1::AgentState::Running | v1::AgentState::Queued)
            );
            if is_busy && let Some(meta) = metas.get(id) {
                quiet.remove(meta.mission_id.as_str());
            }
        }
        candidates.retain(|(_, mission)| quiet.contains(mission));
        candidates
            .into_iter()
            .map(|(agent_id, _)| agent_id)
            .collect()
    }

    /// The thread of a pull request's lane, compacted or not; `None` when it cannot be told.
    fn lane_mission(&self, lane_id: &str) -> Option<String> {
        if let Some(meta) = self.state().internal.nodes.get(lane_id) {
            return Some(meta.mission_id.clone());
        }
        let archived = "SELECT DISTINCT mission_id FROM archived_plan_nodes WHERE node_id = ?1";
        let missions = self.sql().prepare_cached(archived).and_then(|mut query| {
            let rows = query.query_map([lane_id], |row| row.get(0))?;
            rows.collect::<Result<Vec<String>, _>>()
        });
        match missions {
            Ok(missions) => match <[String; 1]>::try_from(missions) {
                Ok([only]) => Some(only),
                Err(missions) => {
                    let found = missions.len();
                    tracing::error!(%lane_id, found, "the lane of a pull request names no single thread");
                    None
                }
            },
            Err(error) => {
                tracing::error!(%lane_id, %error, "the archived lanes cannot be read");
                None
            }
        }
    }

    /// The name of the harness a rollover moved to; empty if only the account or model changed.
    fn new_harness(&self, event: &v1::RouteEvent) -> String {
        let key = |route: &Option<v1::RouteTarget>| {
            let route = route.as_ref();
            route.map_or_else(String::new, |route| route.harness_key.clone())
        };
        let to = key(&event.to_route);
        if to == key(&event.from_route) {
            return String::new();
        }
        let label = self.get::<v1::Harness>(&to).map(|h| h.label.clone());
        label.filter(|label| !label.is_empty()).unwrap_or(to)
    }

    /// The draft of a change this transaction made to the row `id`; `None` when its thread cannot be told.
    fn net_draft(&self, kind: ActivityKind, id: String) -> Option<ActivityDraft> {
        let mut draft = ActivityDraft::new(kind, net_severity(kind));
        match kind {
            ActivityKind::RouteRollover
            | ActivityKind::RouteStopped
            | ActivityKind::RouteFailback => {
                let event = self.get::<v1::RouteEvent>(&id);
                draft.agent_id = event.map(|event| event.agent_id.clone());
                if kind == ActivityKind::RouteRollover {
                    draft.subject_title = event.map_or_else(String::new, |e| self.new_harness(e));
                }
            }
            ActivityKind::PrMerged | ActivityKind::PrMergeFailed => {
                if let Some(pr) = self.get::<v1::PullRequest>(&id) {
                    if !pr.lane_id.is_empty() {
                        draft.mission_id = Some(self.lane_mission(&pr.lane_id)?);
                    }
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
        Some(draft)
    }

    /// Decides what this transaction changed and writes its journal rows; the last step before it may commit.
    pub(crate) fn write_journal(&mut self) {
        if self.journal.is_idle() {
            return;
        }
        let Journal { noted, pushed, .. } = std::mem::take(&mut self.journal);
        let mut collector = pushed.collector;
        let agents = self.rows::<v1::Agent>();
        let mut changes = Vec::new();
        net_changes(&noted, agents, &mut changes);
        net_changes(&noted, self.rows::<v1::PullRequest>(), &mut changes);
        net_changes(&noted, self.rows::<v1::Account>(), &mut changes);
        net_changes(&noted, self.rows::<v1::RecoveryBatch>(), &mut changes);
        net_changes(&noted, self.rows::<v1::RouteEvent>(), &mut changes);
        for agent_id in self.finished(pushed.turns, agents) {
            changes.push((ActivityKind::ThreadFinished, agent_id));
        }
        changes.sort_by_key(|(kind, _)| std::cmp::Reverse(net_severity(*kind) as i32));
        let mut origins = Origins::new();
        for (kind, id) in changes {
            let draft = self.net_draft(kind, id);
            let row = draft.and_then(|draft| self.activity_row(draft, agents, &mut origins));
            collector.take(kind, row);
        }
        if collector.is_empty() {
            return;
        }
        let (rows, lost) = collector.finish();
        if let Err(error) = self.store_journal(rows, lost) {
            if self.sql().is_autocommit() {
                self.fail_row(v1::ActivityEvent::KIND, "", error);
            } else {
                tracing::error!(%error, "the activity journal is unusable; the events of this transaction are not recorded");
            }
        }
    }
}

/// Whether `row` can be stored with any count and floor, once its texts are cut as far as needed.
fn fits_at_any_floor(row: &v1::ActivityEvent) -> bool {
    let bare = v1::ActivityEvent {
        mission_title: String::new(),
        agent_title: String::new(),
        subject_title: String::new(),
        project_name: String::new(),
        detail: String::new(),
        count: u32::MAX,
        evicted_through: u64::MAX,
        ..row.clone()
    };
    bare.encoded_len() <= MAX_ACTIVITY_ROW_BYTES
}

/// Adds the event of every noted row in `rows` that means another one now than before.
fn net_changes<T: TableEntity>(
    noted: &Noted,
    rows: &BTreeMap<String, T>,
    changes: &mut Vec<(ActivityKind, String)>,
) {
    for (id, before) in noted.get(T::KIND).into_iter().flatten() {
        let Some(after) = rows.get(id).and_then(outcome_of) else {
            continue;
        };
        let is_route = T::KIND == v1::RouteEvent::KIND;
        let is_change = match before {
            Before::Absent => is_route,
            Before::Present(before) => !is_route && *before != Some(after),
        };
        if is_change {
            changes.push((after, id.clone()));
        }
    }
}
