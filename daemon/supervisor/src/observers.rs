use std::sync::Arc;

use akort_proto::v1;

use crate::Io;
use crate::authz::CanonicalRole;
use crate::daemon::AkortDaemon;
use crate::harness::pool::TurnObserver;
use crate::mcp::advisories::{AdvisoryTracker, CommandSample, UsageSample};
use crate::providers::types::launch::TurnAttempt;
use crate::routing::accounts::record_quota_windows_in_tx;
use crate::session::QuotaWindowSample;
use crate::telemetry::{UsageCall, UsageCallSink, record_usage_call};

/// Forwards adapter turn events to the gateway's advisory tracker and delivers the advisories it fires.
pub struct AdvisoryBridge {
    daemon: Arc<AkortDaemon>,
    tracker: Arc<AdvisoryTracker>,
}

impl AdvisoryBridge {
    pub fn new(daemon: Arc<AkortDaemon>, tracker: Arc<AdvisoryTracker>) -> Self {
        Self { daemon, tracker }
    }

    fn role_of(&self, agent_id: &str) -> Option<CanonicalRole> {
        self.daemon.read(|state| {
            let agent = state.get::<v1::Agent>(agent_id)?;
            CanonicalRole::parse(&agent.role_key)
        })
    }
}

impl TurnObserver for AdvisoryBridge {
    fn on_usage<'a>(&'a self, agent_id: &'a str, sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move {
            let Some(role) = self.role_of(agent_id) else {
                return;
            };
            for trigger in self.tracker.record_usage(agent_id, role, sample) {
                if let Err(err) = self.tracker.deliver(&self.daemon, &trigger).await {
                    tracing::warn!(agent_id, %err, "advisory delivery failed");
                }
            }
        })
    }

    fn on_file_edit<'a>(
        &'a self,
        agent_id: &'a str,
        path: &'a str,
        changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            if let Some(role) = self.role_of(agent_id) {
                self.tracker
                    .record_file_edit(agent_id, role, path, changed_loc);
            }
        })
    }

    fn on_command<'a>(&'a self, agent_id: &'a str, sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async move {
            if let Some(role) = self.role_of(agent_id) {
                self.tracker.record_command(agent_id, role, &sample);
            }
        })
    }
}

/// Records one `usage_calls` row per runtime-reported call (hook H1); the write is queued, never awaited.
pub struct UsageRecorder {
    daemon: Arc<AkortDaemon>,
    sink: Arc<dyn UsageCallSink>,
}

impl UsageRecorder {
    pub fn new(daemon: Arc<AkortDaemon>, sink: Arc<dyn UsageCallSink>) -> Self {
        Self { daemon, sink }
    }

    fn usage_call(&self, agent_id: &str, sample: &UsageSample) -> Option<UsageCall> {
        self.daemon.read(|state| {
            crate::telemetry::usage_call_for(state, agent_id, sample, chrono::Utc::now())
        })
    }
}

impl TurnObserver for UsageRecorder {
    fn on_usage<'a>(&'a self, agent_id: &'a str, sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move {
            if let Some(call) = self.usage_call(agent_id, &sample) {
                self.sink.record_usage_call(&call);
            }
        })
    }

    // The turn ledger owns attempt-keyed usage: written in the settle tx, or kept in the SettleFailed hold.
    fn on_attempt_usage<'a>(
        &'a self,
        _agent_id: &'a str,
        _attempt: &'a TurnAttempt,
        _sample: UsageSample,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_quota_telemetry<'a>(
        &'a self,
        account_key: &'a str,
        windows: Vec<QuotaWindowSample>,
    ) -> Io<'a, ()> {
        Box::pin(async move {
            record_quota_windows(&self.daemon, account_key, windows).await;
        })
    }

    fn on_file_edit<'a>(
        &'a self,
        _agent_id: &'a str,
        _path: &'a str,
        _changed_loc: u64,
    ) -> Io<'a, ()> {
        Box::pin(async {})
    }

    fn on_command<'a>(&'a self, _agent_id: &'a str, _sample: CommandSample) -> Io<'a, ()> {
        Box::pin(async {})
    }
}

/// Records quota telemetry on the writer, so a later `daemon.host` call observes it committed.
pub async fn record_quota_windows(
    daemon: &AkortDaemon,
    account_key: &str,
    windows: Vec<QuotaWindowSample>,
) {
    if windows.is_empty() {
        return;
    }
    let key = account_key.to_owned();
    if let Err(status) = daemon
        .host(move |tx| {
            record_quota_windows_in_tx(tx, &key, &windows);
            Ok(())
        })
        .await
    {
        tracing::debug!(%status, "quota window telemetry was not recorded");
    }
}

/// Daemon-backed `UsageCallSink` writing `usage_calls`.
pub struct UsageCallWriter {
    daemon: Arc<AkortDaemon>,
    completion: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

impl UsageCallWriter {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self {
            daemon,
            completion: None,
        }
    }

    /// Sends each call's `event_id` once its write committed (a duplicate no-op included), for callers that must
    /// observe the write landing.
    pub fn with_completion(
        mut self,
        completion: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> Self {
        self.completion = Some(completion);
        self
    }

    /// Queues the write on the daemon writer; `None` when no runtime is available.
    pub(crate) fn dispatch(&self, call: &UsageCall) -> Option<tokio::task::JoinHandle<()>> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(event_id = %call.event_id, "usage call dropped: no async runtime");
            return None;
        };
        let daemon = Arc::clone(&self.daemon);
        let completion = self.completion.clone();
        let call = call.clone();
        Some(runtime.spawn(async move {
            let event_id = call.event_id.clone();
            let outcome = daemon.host(move |tx| record_usage_call(tx, &call)).await;
            if !matches!(outcome, Ok(Ok(()))) {
                tracing::warn!(%event_id, ?outcome, "usage call not recorded");
            } else if let Some(completion) = completion {
                let _ = completion.send(event_id);
            }
        }))
    }
}

impl UsageCallSink for UsageCallWriter {
    fn record_usage_call(&self, call: &UsageCall) {
        self.dispatch(call);
    }
}
