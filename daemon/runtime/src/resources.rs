//! Connects `akort_daemon_containment::resources` to the daemon's store and commit stream.

use std::collections::BTreeMap;
use std::sync::Arc;

use akort_daemon_containment::resources::{
    HostFuture, HostRead, HostWrite, ProjectLimit, ResourceHost, Resources, scopes,
};
use akort_daemon_workspace::harness::workspace::agent_mission_project;
use akort_daemon_workspace::projects::project_limit_from_mib;
use akort_proto::v1;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, watch};

use crate::daemon::AkortDaemon;
use crate::error::DaemonError;
use crate::mesh::DaemonCore;
use crate::state::DaemonState;
use crate::storage::CommitBatch;

pub use akort_daemon_workspace::projects::RESOURCES_NOT_CONFIGURED_REASON as NOT_CONFIGURED_REASON;

/// `ResourceHost` over `DaemonCore`; holds no strong `AkortDaemon` reference so there is no cycle.
pub struct DaemonResourceHost {
    core: Arc<DaemonCore>,
}

impl DaemonResourceHost {
    pub fn new(core: Arc<DaemonCore>) -> Self {
        Self { core }
    }

    pub fn for_daemon(daemon: &AkortDaemon) -> Arc<Self> {
        Arc::new(Self::new(Arc::clone(daemon.core())))
    }
}

pub(crate) fn wishes_from_state(state: &DaemonState) -> BTreeMap<String, ProjectLimit> {
    let mut wishes = BTreeMap::new();
    for (project_id, project) in state.rows::<v1::Project>() {
        if let Some(settings) = project.settings.as_ref()
            && settings.memory_max_mib > 0
        {
            wishes.insert(
                project_id.clone(),
                project_limit_from_mib(settings.memory_max_mib, settings.memory_high_mib),
            );
        }
    }
    wishes
}

impl ResourceHost for DaemonResourceHost {
    fn agent_project(&self, agent_id: &str) -> Option<String> {
        self.core
            .read(|state| agent_mission_project(state, agent_id).map(|(_, id)| id.to_owned()))
    }

    fn wishes(&self) -> BTreeMap<String, ProjectLimit> {
        self.core.read(wishes_from_state)
    }

    fn write<'a>(&'a self, write: HostWrite) -> HostFuture<'a, ()> {
        Box::pin(async move {
            match self
                .core
                .host(move |tx| {
                    write(tx.sql).map_err(|error| {
                        crate::error::unsupported().with_reason(&error.to_string())
                    })
                })
                .await
            {
                Ok(Ok(())) => Ok(()),
                Ok(Err(rejection)) => {
                    let detail = rejection
                        .issue()
                        .provider
                        .as_ref()
                        .map(|provider| provider.reason_code.clone())
                        .filter(|reason| !reason.is_empty())
                        .unwrap_or_else(|| format!("write rejected: {:?}", rejection.code()));
                    Err(detail)
                }
                Err(status) => Err(status.message().to_owned()),
            }
        })
    }

    fn scopes<'a>(&'a self, read: HostRead) -> HostFuture<'a, Vec<scopes::ScopeRow>> {
        Box::pin(async move {
            self.core
                .query_ledger(move |sql| read(sql).map_err(DaemonError::from))
                .await
                .map_err(|status| status.message().to_owned())
        })
    }
}

fn batch_changed_project(batch: &CommitBatch) -> bool {
    batch
        .events
        .iter()
        .any(|(_, event, _)| matches!(event.change, Some(v1::event::Change::Project(_))))
}

pub(crate) async fn follow_wishes(
    mut commits: broadcast::Receiver<Arc<CommitBatch>>,
    mut shutdown: watch::Receiver<bool>,
    mut on_change: impl FnMut(),
) {
    loop {
        tokio::select! {
            _ = async { let _ = shutdown.wait_for(|stopped| *stopped).await; } => break,
            received = commits.recv() => match received {
                Ok(batch) => {
                    if batch_changed_project(&batch) {
                        on_change();
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        code = "resource_wish_follower_lagged",
                        skipped,
                        "resource wish follower lagged; notifying keeper to reload wishes"
                    );
                    on_change();
                }
                Err(RecvError::Closed) => break,
            },
        }
    }
}

/// Follows the store's commit broadcast and wakes `resources` whenever a project changes or commits lag.
pub fn spawn_wish_follower(
    daemon: &Arc<AkortDaemon>,
    resources: Arc<Resources>,
) -> tokio::task::JoinHandle<()> {
    let commits = daemon.store.events.subscribe();
    let shutdown = daemon.shutdown_receiver();
    tokio::spawn(follow_wishes(commits, shutdown, move || {
        resources.wishes_changed();
    }))
}
