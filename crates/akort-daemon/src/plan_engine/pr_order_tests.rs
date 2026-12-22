use std::path::PathBuf;
use std::sync::Arc;

use super::*;
use crate::AkortDaemon;
use crate::daemon::DaemonConfig;
use crate::error::Rejection;
use crate::plan_engine::pipelining::launch::{LaunchKind, record};
use crate::plan_engine::pipelining::{
    CodeReady, ReconcileState, SpeculativeDep, UnlockOn, Upstream, store,
};
use crate::plan_engine::{lane_pr, link_pr};
use crate::state::NodeMeta;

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
            row(tx, number, v1::MergeQueueState::Merged);
            Ok(())
        })
        .await;
    }

    fn current(&self) -> Option<u64> {
        self.daemon.read(|s| lane_pr(s, LANE).map(|pr| pr.number))
    }

    fn recorded(&self) -> bool {
        self.daemon.read(|s| {
            let stored = serde_json::to_string(&s.internal).expect("state");
            assert_eq!(
                stored.contains("lane_pr_order"),
                !s.internal.lane_pr_order.is_empty()
            );
            !s.internal.lane_pr_order.is_empty()
        })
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

/// Writes the PR row alone, as an older daemon left it.
fn row(tx: &mut Tx, number: u64, queue: v1::MergeQueueState) {
    tx.put(v1::PullRequest {
        r#ref: Some(tx.make_ref("prs", &pr_id(number), 1)),
        repo_id: REPO.into(),
        number,
        lane_id: LANE.into(),
        head_sha: number.to_string(),
        queue_state: Some(queue as i32),
        ..Default::default()
    });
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

/// The first speculative obligation of `n`, recorded by the production launch code.
fn oblige(tx: &mut Tx) -> Result<(), Rejection> {
    tx.put(v1::PlanNode {
        id: "p".into(),
        revision: 1,
        ..Default::default()
    });
    tx.internal().nodes.insert("p".into(), NodeMeta::default());
    let edge = crate::plan_engine::add_edge(tx, "p", LANE, "")?;
    store::put_edge_policy(tx, &ref_id(&edge.r#ref), UnlockOn::CodeReady)?;
    let mark = CodeReady {
        code_ready: true,
        sha: "1".repeat(40),
        branch: None,
        final_sha: None,
    };
    store::put_mark(tx, "p", mark)
}

/// `#249`, then `#248`, linked before the order was recorded; `n` then gains its first obligation.
#[tokio::test]
async fn only_a_lone_open_pr_becomes_current_with_the_first_obligation() {
    use v1::MergeQueueState::{Merged, NotQueued, Queued};
    for (first, second, known) in [
        (Merged, NotQueued, Some(248)),
        (Merged, Merged, None),
        (NotQueued, Queued, None),
    ] {
        let mut f = Fixture::new(false).await;
        f.run(move |tx| {
            row(tx, 249, first);
            row(tx, 248, second);
            Ok(())
        })
        .await;
        assert_eq!(f.current(), Some(248), "today's first PR");
        f.run(oblige).await;
        assert_eq!(f.current(), None, "an edge alone settles nothing");
        assert!(!f.recorded());
        f.run(|tx| record(tx, LANE, LaunchKind::Late)).await;
        for merged in [None, Some(248), Some(249)] {
            if let Some(merged) = merged {
                f.merge(merged).await;
            }
            f.run(|tx| record(tx, LANE, LaunchKind::Late)).await;
            assert_eq!(f.current(), known, "{first:?} {second:?} {merged:?}");
        }
        f.reopen();
        assert_eq!(f.current(), known);
        assert_eq!(f.recorded(), known.is_some());

        f.link(249).await;
        assert_eq!(f.current(), known.or(Some(249)), "a relink is the choice");
        f.link(248).await;
        assert_eq!(f.current(), known.or(Some(249)), "made once");
        f.reopen();
        assert_eq!(f.current(), known.or(Some(249)));
    }
}

#[tokio::test]
async fn a_new_link_is_current_and_unlinking_it_brings_the_unknown_back() {
    let f = Fixture::new(true).await;
    f.run(|tx| {
        row(tx, 249, v1::MergeQueueState::Merged);
        row(tx, 248, v1::MergeQueueState::NotQueued);
        Ok(())
    })
    .await;
    assert_eq!(f.current(), None);
    f.link(1).await;
    assert_eq!(f.current(), Some(1));
    f.unlink(1).await;
    assert_eq!(f.current(), None);
    f.unlink(248).await;
    assert_eq!(f.current(), Some(249), "one PR is no question");
    assert!(!f.recorded());
}

#[tokio::test]
async fn relinking_on_a_lane_without_obligations_stores_nothing() {
    let f = Fixture::new(false).await;
    f.run(|tx| {
        row(tx, 249, v1::MergeQueueState::NotQueued);
        row(tx, 248, v1::MergeQueueState::NotQueued);
        Ok(())
    })
    .await;
    f.link(249).await;
    assert_eq!(f.current(), Some(248));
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
