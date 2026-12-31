use akort_daemon_updater::updater::control::{
    DaemonActivationOutcome, record_daemon_activation_outcome,
};
use akort_daemon_updater::updater::outcome::announce_update_state;
use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::AkortDaemon;
use crate::error::{DaemonError, issue};
use crate::storage::{self, Tx};

/// A session a multiplexed host keeps alive across a daemon restart, reattached through its channel and bind token.
fn is_multiplexed_host(
    handle: &akort_daemon_mission::harness::session_store::SessionHandle,
) -> bool {
    handle.control_channel_uri.is_some() && handle.session_bind_token.is_some()
}

fn is_live_session(state: akort_daemon_mission::harness::session_store::HandleState) -> bool {
    use akort_daemon_mission::harness::session_store::HandleState;
    matches!(
        state,
        HandleState::Warm | HandleState::Hibernating | HandleState::Resuming
    )
}

/// The sessions live when an update drain starts, split by how each survives the restart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateResumeCandidates {
    /// Per-session runtimes the drain must hibernate so each has a checkpoint before the restart.
    pub per_session: Vec<akort_daemon_kernel::session::SessionKey>,
    /// Multiplexed-host sessions that stay alive and resume through their persisted channel.
    pub hosted: Vec<akort_daemon_kernel::session::SessionKey>,
}

impl UpdateResumeCandidates {
    pub fn of(handles: &[akort_daemon_mission::harness::session_store::SessionHandle]) -> Self {
        let mut candidates = Self::default();
        for handle in handles
            .iter()
            .filter(|handle| is_live_session(handle.state))
        {
            if is_multiplexed_host(handle) {
                candidates.hosted.push(handle.key.clone());
            } else {
                candidates.per_session.push(handle.key.clone());
            }
        }
        candidates
    }

    pub fn agent_ids(&self) -> std::collections::BTreeSet<String> {
        self.per_session
            .iter()
            .chain(&self.hosted)
            .map(|key| key.agent_id.clone())
            .collect()
    }

    fn live_in<'a>(
        &'a self,
        handles: &'a [akort_daemon_mission::harness::session_store::SessionHandle],
    ) -> impl Iterator<Item = &'a akort_daemon_mission::harness::session_store::SessionHandle> {
        handles.iter().filter(|handle| {
            self.per_session.contains(&handle.key) || self.hosted.contains(&handle.key)
        })
    }

    /// Candidates the drain hibernated, plus hosted sessions still live; anything else did not survive.
    fn after_drain<'a>(
        &'a self,
        handles: &'a [akort_daemon_mission::harness::session_store::SessionHandle],
    ) -> impl Iterator<Item = &'a akort_daemon_mission::harness::session_store::SessionHandle> {
        use akort_daemon_mission::harness::session_store::HandleState;
        handles.iter().filter(|handle| {
            (self.per_session.contains(&handle.key) && handle.state == HandleState::Hibernated)
                || (self.hosted.contains(&handle.key)
                    && handle.state == HandleState::Warm
                    && is_multiplexed_host(handle))
        })
    }
}

impl AkortDaemon {
    /// Waits for every agent in `agent_ids` to leave its running turn; false when `deadline` passed first.
    pub async fn wait_turns_settled(
        &self,
        agent_ids: &std::collections::BTreeSet<String>,
        deadline: tokio::time::Instant,
    ) -> bool {
        let mut commits = self.store.events.subscribe();
        loop {
            if !self.any_in_turn(agent_ids) {
                return true;
            }
            match tokio::time::timeout_at(deadline, commits.recv()).await {
                Err(_) => return false,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    return !self.any_in_turn(agent_ids);
                }
                Ok(_) => {}
            }
        }
    }

    fn any_in_turn(&self, agent_ids: &std::collections::BTreeSet<String>) -> bool {
        self.read(|state| {
            agent_ids.iter().any(|agent_id| {
                state
                    .get::<v1::Agent>(agent_id)
                    .and_then(crate::state::agent_state)
                    == Some(v1::AgentState::Running)
            })
        })
    }

    /// One host transaction around an update storage call that reports `DaemonError`; an error rolls it back.
    async fn host_update<R: Send + 'static>(
        &self,
        op: impl FnOnce(&mut Tx) -> Result<R, DaemonError> + Send + 'static,
    ) -> Result<R, DaemonError> {
        self.store
            .run(move |writer| {
                let mut failure = None;
                let decided = writer.internal(|tx| {
                    op(tx).map_err(|error| {
                        failure = Some(error);
                        issue(IssueCode::GateBlocked)
                    })
                })?;
                decided.map_err(|rejection| failure.unwrap_or(DaemonError::Rejected(rejection)))
            })
            .await?
    }

    /// Records the resume list and one resume intent per agent before the predecessor fences its writes.
    pub async fn record_update_resume_entries(
        &self,
        update_id: &str,
        entries: &[storage::UpdateResumeEntry],
    ) -> Result<(), DaemonError> {
        let (update_id, entries) = (update_id.to_owned(), entries.to_vec());
        self.host_update(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            storage::put_update_resume_entries(tx, &update_id, entries, now_ms)
        })
        .await
    }

    /// Imports a resume handoff file; returns how many agents still wait for their resume.
    pub async fn import_update_resume_handoff(
        &self,
        update_id: &str,
        entries: &[storage::UpdateResumeEntry],
        committed_at_ms: Option<i64>,
    ) -> Result<usize, DaemonError> {
        let (update_id, entries) = (update_id.to_owned(), entries.to_vec());
        self.host_update(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            storage::import_update_resume_handoff(tx, &update_id, &entries, committed_at_ms, now_ms)
        })
        .await
    }

    pub async fn list_pending_update_resume_agents(
        &self,
        update_id: &str,
    ) -> Result<Vec<storage::UpdateResumeEntry>, DaemonError> {
        let update_id = update_id.to_owned();
        self.store
            .read_sql(move |sql| storage::list_pending_update_resume_agents(sql, &update_id))
            .await
    }

    /// True only for the agent's first recorded resume.
    pub async fn complete_update_agent_resume(
        &self,
        update_id: &str,
        agent_id: &str,
    ) -> Result<bool, DaemonError> {
        let (update_id, agent_id) = (update_id.to_owned(), agent_id.to_owned());
        self.host_update(move |tx| {
            let now_ms = tx.now.timestamp_millis();
            storage::complete_update_agent_resume(tx.sql, &update_id, &agent_id, now_ms)
        })
        .await
    }

    /// False when `update_id` is no longer the active update.
    pub async fn record_daemon_activation_outcome(
        &self,
        update_id: &str,
        outcome: DaemonActivationOutcome,
        error: Option<String>,
    ) -> Result<bool, DaemonError> {
        let update_id = update_id.to_owned();
        self.host_update(move |tx| {
            let recorded =
                record_daemon_activation_outcome(tx.sql, &update_id, outcome, error.as_deref())?;
            if recorded {
                announce_update_state(tx)?;
            }
            Ok(recorded)
        })
        .await
    }

    async fn session_handles(
        &self,
    ) -> Result<Vec<akort_daemon_mission::harness::session_store::SessionHandle>, DaemonError> {
        self.store
            .read_sql(|sql| {
                akort_daemon_mission::harness::session_store::list(sql, None)
                    .map_err(|error| DaemonError::Invalid(error.to_string()))
            })
            .await
    }

    /// The sessions live as an update drain starts; a session hibernated before it is no update's to resume.
    pub async fn collect_update_resume_candidates(
        &self,
    ) -> Result<UpdateResumeCandidates, DaemonError> {
        Ok(UpdateResumeCandidates::of(&self.session_handles().await?))
    }

    /// After the drain: agents this update hibernated plus multiplexed-host sessions still live behind their bind token.
    pub async fn resume_entries_after_drain(
        &self,
        candidates: &UpdateResumeCandidates,
    ) -> Result<Vec<storage::UpdateResumeEntry>, DaemonError> {
        let handles = self.session_handles().await?;
        Ok(self.resume_entries(candidates.after_drain(&handles)))
    }

    /// Every agent with a live (not already hibernated) session, as it stands before any drain.
    pub async fn collect_active_resume_entries(
        &self,
    ) -> Result<Vec<storage::UpdateResumeEntry>, DaemonError> {
        let handles = self.session_handles().await?;
        let candidates = UpdateResumeCandidates::of(&handles);
        Ok(self.resume_entries(candidates.live_in(&handles)))
    }

    fn resume_entries<'a>(
        &self,
        survivors: impl IntoIterator<
            Item = &'a akort_daemon_mission::harness::session_store::SessionHandle,
        >,
    ) -> Vec<storage::UpdateResumeEntry> {
        use akort_daemon_mission::harness::session_store::HandleState;
        let mut entries: std::collections::BTreeMap<String, storage::UpdateResumeEntry> =
            std::collections::BTreeMap::new();
        for handle in survivors {
            let agent_id = handle.key.agent_id.clone();
            let entry = entries.entry(agent_id.clone()).or_insert_with(|| {
                let mission_id = self.read(|state| {
                    state
                        .internal
                        .agents
                        .get(&agent_id)
                        .map(|meta| meta.mission_id.clone())
                });
                storage::UpdateResumeEntry {
                    agent_id,
                    mission_id,
                    thread_id: None,
                    runtime_kind: Some(handle.key.harness_key.clone()),
                    control_channel_uri: None,
                    session_bind_token: None,
                    hibernated: false,
                    resumed_at_ms: None,
                }
            });
            if handle.state == HandleState::Hibernated {
                entry.hibernated = true;
            } else if is_multiplexed_host(handle) && entry.control_channel_uri.is_none() {
                entry.control_channel_uri = handle.control_channel_uri.clone();
                entry.session_bind_token = handle.session_bind_token.clone();
            }
        }
        entries.into_values().collect()
    }
}
