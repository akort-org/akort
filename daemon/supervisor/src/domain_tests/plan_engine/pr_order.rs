use akort_proto::v1;
use std::path::PathBuf;
use std::sync::Arc;

use crate::AkortDaemon;
use crate::daemon::DaemonConfig;
use crate::error::Rejection;
use crate::plan_engine::lane_pr;
use crate::plan_engine::pipelining::{ReconcileState, SpeculativeDep, Upstream, store};
use crate::plan_engine::test_support::link_pr;
use crate::state::NodeMeta;
use crate::storage::Tx;

const LANE: &str = "n";
const REPO: &str = "acme/app";

fn pr_id(number: u64) -> String {
    format!("pr-{REPO}-{number}")
}

struct Fixture {
    dir: PathBuf,
    daemon: Arc<AkortDaemon>,
}

impl Fixture {
    /// Lane `n`, with one speculative dep when `obliged`.
    async fn new(obliged: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("akort-pr-order-{}", uuid::Uuid::now_v7()));
        let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");
        let fixture = Self { dir, daemon };
        fixture
            .run(move |tx| {
                tx.internal().nodes.insert(LANE.into(), NodeMeta::default());
                tx.put(v1::PlanNode {
                    id: LANE.into(),
                    revision: 1,
                    requires_pr: Some(true),
                    ..Default::default()
                });
                if !obliged {
                    return Ok(());
                }
                let dep = SpeculativeDep {
                    base_sha: "1".repeat(40),
                    consumed_contracts: Default::default(),
                    final_sha: None,
                    proof: None,
                    bump: None,
                    state: ReconcileState::None,
                };
                store::put_upstream(tx, LANE, "p", Upstream::Speculative(dep))
            })
            .await;
        fixture
    }

    async fn run(&self, body: impl FnOnce(&mut Tx) -> Result<(), Rejection> + Send + 'static) {
        let decided = self.daemon.host(body).await.expect("host");
        decided.expect("accepted");
    }

    fn reopen(&mut self) {
        self.daemon.shutdown();
        self.daemon = AkortDaemon::open(DaemonConfig::new(&self.dir)).expect("reopen");
    }

    async fn link(&self, number: u64) {
        self.run(move |tx| link(tx, number)).await;
    }

    async fn unlink(&self, number: u64) {
        self.run(move |tx| {
            let pr = tx.get::<v1::PullRequest>(&pr_id(number)).expect("linked");
            let request = v1::UnlinkPrRequest {
                meta: meta(
                    v1::Target {
                        entity_id: Some(pr_id(number)),
                        ..Default::default()
                    },
                    pr.r#ref.as_ref().expect("ref").revision,
                ),
            };
            crate::mission::unlink_pr(tx, &request).map(drop)
        })
        .await;
    }

    async fn merge(&self, number: u64) {
        self.run(move |tx| {
            let linked = tx.get::<v1::PullRequest>(&pr_id(number)).cloned();
            tx.put(v1::PullRequest {
                queue_state: Some(v1::MergeQueueState::Merged as i32),
                ..linked.expect("linked")
            });
            Ok(())
        })
        .await;
    }

    fn current(&self) -> Option<u64> {
        self.daemon.read(|s| lane_pr(s, LANE).map(|pr| pr.number))
    }

    fn recorded(&self) -> bool {
        self.daemon.read(|s| !s.internal.lane_pr_order.is_empty())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn meta(target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        target: Some(target),
        expected_revision,
        ..Default::default()
    })
}

fn link(tx: &mut Tx, number: u64) -> Result<(), Rejection> {
    let target = v1::Target {
        node_id: Some(LANE.into()),
        ..Default::default()
    };
    let request = v1::LinkPrRequest {
        meta: meta(target, 0),
        repo_id: REPO.into(),
        number,
    };
    link_pr(tx, &request).map(drop)
}

#[tokio::test]
async fn the_last_linked_pr_is_current_whatever_its_number_or_merge_state() {
    let mut f = Fixture::new(true).await;
    f.link(249).await;
    assert_eq!(f.current(), Some(249));
    assert!(!f.recorded(), "one PR stores nothing");
    f.merge(249).await;
    f.link(248).await;
    assert_eq!(f.current(), Some(248));
    f.merge(248).await;
    assert_eq!(f.current(), Some(248), "its own merge changes nothing");
    f.link(249).await;
    assert_eq!(f.current(), Some(248), "249 was linked already");
    f.reopen();
    assert_eq!(f.current(), Some(248), "after a restart");
    f.link(7).await;
    f.link(1000).await;
    assert_eq!(f.current(), Some(1000));
}

#[tokio::test]
async fn unlinking_falls_back_to_the_previous_pr_and_forgets_a_lone_one() {
    let mut f = Fixture::new(true).await;
    for number in [5, 9, 3] {
        f.link(number).await;
    }
    f.unlink(9).await;
    assert_eq!(f.current(), Some(3));
    f.link(9).await;
    assert_eq!(f.current(), Some(9), "a relink is a new link");
    f.unlink(9).await;
    f.reopen();
    assert_eq!(f.current(), Some(3));
    f.unlink(3).await;
    assert_eq!(f.current(), Some(5));
    assert!(!f.recorded(), "one PR stores nothing");
    f.unlink(5).await;
    assert_eq!(f.current(), None);
    assert!(!f.recorded());
}

#[tokio::test]
async fn a_lane_without_obligations_keeps_its_first_pr() {
    let f = Fixture::new(false).await;
    f.link(5).await;
    f.link(10).await;
    f.merge(10).await;
    assert_eq!(f.current(), Some(10), "the first storage key");
    f.link(3).await;
    assert_eq!(f.current(), Some(10));
}
