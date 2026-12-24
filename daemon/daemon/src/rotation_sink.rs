use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;
use tonic::Status;

use crate::authz::CanonicalRole;
use crate::daemon::AkortDaemon;
use crate::error::issue_status;
use crate::mcp::advisories::{
    DirectWorkCounts, DirectWorkTelemetry as DirectWorkSink, LeadDelegationNudge, SampleSession,
};
use crate::mission::rotation::{
    ContextSink, Observation, PERSIST_COALESCE_TOKENS, Sample, band, observe_in_tx,
    record_direct_work_in_tx, spawn_write, try_apply_in_tx,
};
use crate::state::RotationState;

/// Daemon-backed `ContextSink` and `DirectWorkSink`.
pub struct RotationSink {
    pub(crate) inner: Arc<SinkInner>,
}

pub(crate) struct SinkInner {
    daemon: Arc<AkortDaemon>,
    seq: AtomicU64,
    pub(crate) observed: Mutex<HashMap<String, Observation>>,
}

impl RotationSink {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self {
            inner: Arc::new(SinkInner {
                daemon,
                seq: AtomicU64::new(0),
                observed: Mutex::new(HashMap::new()),
            }),
        }
    }
}

impl SinkInner {
    /// In-memory gate, never touching the projection; true when the caller must start the agent's single drain.
    /// A session change, an 8k token move or a threshold-band crossing makes a sample due.
    pub(crate) fn admit(&self, agent_id: &str, sample: Sample) -> bool {
        let mut observed = self.observed.lock();
        let obs = observed.entry(agent_id.to_owned()).or_default();
        if obs
            .latest
            .as_ref()
            .is_some_and(|newest| newest.seq > sample.seq)
        {
            return false;
        }
        let due = match &obs.written {
            None => true,
            Some((tokens, session)) => {
                *session != sample.session
                    || tokens.abs_diff(sample.tokens) >= PERSIST_COALESCE_TOKENS
                    || band(*tokens) != band(sample.tokens)
            }
        };
        if due {
            obs.written = Some((sample.tokens, sample.session.clone()));
        }
        obs.latest = Some(sample);
        if !due {
            return false;
        }
        if obs.in_flight {
            obs.dirty = true;
            return false;
        }
        obs.in_flight = true;
        true
    }

    /// The agent's only in-flight writer: evaluates the newest sample under the writer until none is queued.
    pub(crate) async fn drain(self: Arc<Self>, mut slot: DrainSlot) {
        let agent_id = slot.agent_id.clone();
        let mut next = self.take_latest(&agent_id);
        while let Some(sample) = next {
            let agent = agent_id.clone();
            let result = self
                .daemon
                .host(move |tx| observe_in_tx(tx, &agent, sample.tokens, sample.session.as_ref()))
                .await
                .and_then(|r| r.map_err(issue_status));
            if let Err(status) = &result {
                tracing::warn!(%agent_id, %status, "rotation observation failed");
            }
            let mut observed = self.observed.lock();
            let Some(obs) = observed.get_mut(&agent_id) else {
                return;
            };
            if result.is_err() {
                obs.written = None;
            }
            // Released under the same lock as the dirty check, so no admitted sample is orphaned.
            if !obs.dirty {
                obs.in_flight = false;
                slot.released = true;
                return;
            }
            obs.dirty = false;
            next = obs.latest.clone();
        }
    }

    fn take_latest(&self, agent_id: &str) -> Option<Sample> {
        let mut observed = self.observed.lock();
        let obs = observed.get_mut(agent_id)?;
        obs.dirty = false;
        obs.latest.clone()
    }

    pub(crate) async fn record_direct_work(
        &self,
        nudge: LeadDelegationNudge,
        counts: DirectWorkCounts,
    ) -> Result<(), Status> {
        self.daemon
            .host(move |tx| record_direct_work_in_tx(tx, &nudge, counts))
            .await
            .and_then(|r| r.map_err(issue_status))
    }
}

/// Owns an agent's drain slot from admission on; dropping it unreleased (a future that never ran or was
/// cancelled) frees the slot and re-arms the next sample, so the agent is never wedged.
pub(crate) struct DrainSlot {
    pub(crate) inner: Arc<SinkInner>,
    pub(crate) agent_id: String,
    pub(crate) released: bool,
}

impl Drop for DrainSlot {
    fn drop(&mut self) {
        if !self.released
            && let Some(obs) = self.inner.observed.lock().get_mut(&self.agent_id)
        {
            obs.in_flight = false;
            obs.written = None;
        }
    }
}

impl ContextSink for RotationSink {
    fn observe(
        &self,
        agent_id: &str,
        _role: CanonicalRole,
        context_tokens: u64,
        session: Option<&SampleSession>,
    ) {
        let sample = Sample {
            tokens: context_tokens,
            session: session.cloned(),
            seq: self.inner.seq.fetch_add(1, Ordering::Relaxed) + 1,
        };
        if !self.inner.admit(agent_id, sample) {
            return;
        }
        let slot = DrainSlot {
            inner: Arc::clone(&self.inner),
            agent_id: agent_id.to_owned(),
            released: false,
        };
        let inner = Arc::clone(&self.inner);
        spawn_write("context_tokens", async move {
            inner.drain(slot).await;
            Ok(())
        });
    }
}

impl DirectWorkSink for RotationSink {
    fn lead_direct_work(&self, nudge: &LeadDelegationNudge, counts: DirectWorkCounts) {
        let inner = Arc::clone(&self.inner);
        let nudge = nudge.clone();
        spawn_write("lead_direct_work", async move {
            inner.record_direct_work(nudge, counts).await
        });
    }
}

/// Maintenance: applies every Pending intent whose pre-check now passes (for example after a reopen or once a
/// paused mission resumes); one transaction per agent, so one failure never blocks the others.
pub async fn recover_pending(daemon: &AkortDaemon) -> Result<(), Status> {
    let pending: Vec<(String, u64)> = daemon.read(|state| {
        state
            .internal
            .agents
            .iter()
            .filter_map(|(id, meta)| {
                let intent = meta.rotation.as_ref()?;
                (intent.state == RotationState::Pending).then(|| (id.clone(), intent.rotation_gen))
            })
            .collect()
    });
    for (agent_id, rotation_gen) in pending {
        let agent = agent_id.clone();
        let result = daemon
            .host(move |tx| try_apply_in_tx(tx, &agent, rotation_gen))
            .await?
            .map_err(issue_status);
        if let Err(status) = result {
            tracing::warn!(%agent_id, rotation_gen, %status, "pending rotation recovery failed");
        }
    }
    Ok(())
}
