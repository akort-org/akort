use std::sync::Arc;

use akort_proto::v1;

use crate::Io;
use crate::authz::CanonicalRole;
use crate::daemon::AkortDaemon;
use crate::mcp::advisories::{AdvisoryTracker, CommandSample, UsageSample};
use crate::pool::TurnObserver;
use crate::providers::types::launch::TurnAttempt;
use crate::routing::accounts::record_quota_windows_in_tx;
use crate::session::QuotaWindowSample;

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

/// Records quota telemetry; the turn ledger owns `usage_calls`, so usage without an attempt is only reported.
pub struct UsageRecorder {
    daemon: Arc<AkortDaemon>,
}

impl UsageRecorder {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self { daemon }
    }
}

impl TurnObserver for UsageRecorder {
    fn on_usage<'a>(&'a self, agent_id: &'a str, _sample: UsageSample) -> Io<'a, ()> {
        Box::pin(async move {
            tracing::warn!(
                agent_id,
                "usage reported without a turn attempt is not recorded"
            );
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
