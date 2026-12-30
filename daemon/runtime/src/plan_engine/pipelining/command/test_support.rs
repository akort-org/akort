#[cfg(test)]
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use akort_proto::v1;

use super::MarkCodeReadyRequest;
use crate::daemon::{Actor, AkortDaemon, Command, DaemonConfig};
use crate::error::Rejection;
use crate::fixture::ids as seeded;
use crate::plan_engine::pipelining::test_support::Repo;
#[cfg(test)]
use crate::plan_engine::pipelining::{CodeReady, ReconcileState, SpeculativeDep, Upstream, store};
use crate::state::NodeMeta;
use crate::storage::Tx;

#[doc(hidden)]
pub const P: &str = "node-p";

#[doc(hidden)]
pub const N: &str = "node-n";

#[doc(hidden)]
pub struct Fixture {
    #[doc(hidden)]
    pub daemon: Arc<AkortDaemon>,
    #[doc(hidden)]
    pub repo: Repo,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

impl Fixture {
    /// PR-less nodes `P` and `N` in a mission bound to a fresh repository.
    #[doc(hidden)]
    pub async fn new() -> Self {
        let repo = Repo::new();
        let config = DaemonConfig::new(repo.dir().join("state")).with_atlas_seed();
        let daemon = crate::daemon::test_support::template::open(config).expect("open daemon");
        let fixture = Self { daemon, repo };
        fixture
            .run(|tx| {
                for id in [P, N] {
                    let meta = NodeMeta {
                        mission_id: seeded::MISSION_LIVE.into(),
                        repo_id: "atlas-app".into(),
                        ..Default::default()
                    };
                    tx.internal().nodes.insert(id.into(), meta);
                    tx.put(v1::PlanNode {
                        id: id.into(),
                        revision: 1,
                        requires_pr: Some(false),
                        ..Default::default()
                    });
                }
                Ok(())
            })
            .await;
        fixture.bind(fixture.repo.main()).await;
        fixture
    }

    pub(crate) async fn run<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        let done = self.daemon.host(body).await.expect("host");
        done.expect("host body")
    }

    #[doc(hidden)]
    pub async fn bind(&self, root: &Path) {
        let root = root.to_str().expect("utf8").to_owned();
        self.run(move |tx| {
            let mission = tx.get::<v1::Mission>(seeded::MISSION_LIVE);
            let project = mission.expect("seeded mission").project_id.clone();
            tx.sql()
                .execute(
                    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, 'now')
                     ON CONFLICT(project_id) DO UPDATE SET repo_root = excluded.repo_root",
                    [&project, &root],
                )
                .expect("bind");
            Ok(())
        })
        .await;
    }

    #[doc(hidden)]
    pub fn meta(&self, actor: &Actor, node_id: &str) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            device_id: actor.device.clone(),
            target: Some(v1::Target {
                environment_id: self.daemon.environment_id().to_owned(),
                mission_id: Some(seeded::MISSION_LIVE.into()),
                node_id: Some(node_id.into()),
                ..Default::default()
            }),
            expected_revision: 0,
        })
    }

    #[doc(hidden)]
    pub fn mark(&self, head: &str, branch: Option<&str>) -> MarkCodeReadyRequest {
        MarkCodeReadyRequest {
            meta: self.meta(&Actor::owner(), P),
            head_sha: head.into(),
            branch: branch.map(str::to_owned),
        }
    }

    #[doc(hidden)]
    pub fn reconcile(&self) -> v1::ReconcileUpstreamRequest {
        v1::ReconcileUpstreamRequest {
            meta: self.meta(&Actor::owner(), N),
        }
    }

    #[doc(hidden)]
    pub async fn submit<C: Command>(&self, request: C) -> v1::Receipt {
        let submitted = self.daemon.submit(&Actor::owner(), request).await;
        submitted.expect("receipt")
    }

    #[cfg(test)]
    pub(crate) fn stored(&self) -> Option<CodeReady> {
        self.daemon
            .read(|state| state.internal.pipelining.nodes.get(P).cloned())
    }

    #[cfg(test)]
    pub(crate) fn revision(&self, node_id: &str) -> u64 {
        self.daemon
            .read(|state| state.get::<v1::PlanNode>(node_id).expect("node").revision)
    }

    /// `N` launched on `P` marked at `base`, working on `branch`.
    #[cfg(test)]
    pub(crate) async fn speculate(&self, base: &str, branch: &str) {
        let (base, branch) = (base.to_owned(), branch.to_owned());
        self.run(move |tx| {
            let lane = CodeReady {
                code_ready: true,
                sha: base.clone(),
                branch: Some(branch),
                final_sha: None,
            };
            store::put_mark(tx, N, lane)?;
            let dep = SpeculativeDep {
                base_sha: base,
                consumed_contracts: BTreeMap::new(),
                final_sha: None,
                proof: None,
                bump: None,
                state: ReconcileState::None,
            };
            store::put_upstream(tx, N, P, Upstream::Speculative(dep))
        })
        .await;
    }
}
