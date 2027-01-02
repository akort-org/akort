//! What a plan interest of one mission hears about locks, design gates and pipelining.

use std::io::Read;

use akort_daemon_plan_engine::plan_engine::compact_plan;
use akort_daemon_plan_engine::plan_engine::pipelining::{CodeReady, store};
use akort_proto::v1::event::Change;
use tokio::sync::mpsc;

use super::*;
use crate::error::Rejection;
use crate::fixture::{self, ids};
use crate::state::{Entity, NodeMeta};
use crate::storage::Tx;

const LOCK: &str = "atlas-app:src/delivery/map.rs";
const STEP: &str = ids::NODE_MAP_VIEW;

struct PlanFeed {
    frames: mpsc::Receiver<Queued>,
    task: JoinHandle<()>,
}

impl Drop for PlanFeed {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl PlanFeed {
    async fn open(daemon: &Arc<AkortDaemon>, mission_id: &str) -> Self {
        let (tx, frames) = mpsc::channel(OUTBOUND_DEPTH);
        let owner = Actor::owner();
        let head = daemon.head();
        let request = v1::SubscribeRequest {
            interest_id: "plan".into(),
            generation: 1,
            collection: "plan".into(),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().into(),
                mission_id: Some(mission_id.into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let task = tokio::spawn(serve_interest(
            daemon.clone(),
            owner.device.clone(),
            owner,
            request,
            Sink { tx, gate: None },
        ));
        let mut feed = Self { frames, task };
        feed.until(head).await;
        feed
    }

    /// The changes delivered until the interest has caught up with `head`.
    async fn until(&mut self, head: u64) -> Vec<Change> {
        let drain = async {
            let mut seen = Vec::new();
            loop {
                let queued = self.frames.recv().await.expect("interest open");
                match queued.frame.expect("no error").frame {
                    Some(Frame::Delta(delta)) => {
                        seen.extend(delta.event.and_then(|event| event.change));
                    }
                    Some(Frame::CaughtUp(at)) if at.cursor >= head => return seen,
                    Some(Frame::CaughtUp(_) | Frame::Ready(_)) => {}
                    other => panic!("unexpected frame: {other:?}"),
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), drain)
            .await
            .expect("caught up within the deadline")
    }
}

async fn seeded(dir: &TempDir) -> Arc<AkortDaemon> {
    let daemon = open(dir, &Arc::new(FakeBootClock::new(T0))).await;
    daemon
        .host(fixture::seed)
        .await
        .expect("host")
        .expect("seed");
    daemon
}

/// The lock's own change among `seen`: `true` for a deletion.
fn lock_changes(seen: &[Change]) -> Vec<bool> {
    seen.iter()
        .filter_map(|change| match change {
            Change::Deleted(gone) if gone.kind == v1::FileLock::KIND => {
                Some((gone.id.as_str(), true))
            }
            Change::Invalidated(row) if row.kind == v1::FileLock::KIND => {
                Some((row.id.as_str(), false))
            }
            _ => None,
        })
        .filter_map(|(id, gone)| (id == LOCK).then_some(gone))
        .collect()
}

fn step_changed(seen: &[Change]) -> bool {
    seen.iter()
        .any(|change| matches!(change, Change::PlanNode(node) if node.id == STEP))
}

#[tokio::test]
async fn a_lock_alone_reaches_the_plan_of_its_mission_only() {
    let dir = TempDir::new();
    let daemon = seeded(&dir).await;
    let mut own = PlanFeed::open(&daemon, ids::MISSION_LIVE).await;
    let mut other = PlanFeed::open(&daemon, ids::MISSION_SEARCH).await;

    let lock = daemon
        .host(|tx| Ok(tx.remove::<v1::FileLock>(LOCK).expect("seeded lock")))
        .await
        .expect("host")
        .expect("removed");
    let seen = own.until(daemon.head()).await;
    assert_eq!(lock_changes(&seen), [true]);
    assert!(!step_changed(&seen), "only the lock event can tell");

    daemon
        .host(move |tx| {
            tx.put(lock);
            Ok(())
        })
        .await
        .expect("host")
        .expect("stored");
    let seen = own.until(daemon.head()).await;
    assert_eq!(lock_changes(&seen), [false]);
    assert!(!step_changed(&seen));

    assert_eq!(other.until(daemon.head()).await, []);
}

#[tokio::test]
async fn releasing_files_tells_the_plan_about_the_lock_and_the_step() {
    let dir = TempDir::new();
    let daemon = seeded(&dir).await;
    let mut own = PlanFeed::open(&daemon, ids::MISSION_LIVE).await;
    let grant = daemon.read(|state| {
        let lock = state.get::<v1::FileLock>(LOCK).expect("seeded lock");
        lock.grant_ref.clone()
    });
    let owner = Actor::owner();
    let release = v1::ReleaseFilesRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().into(),
                node_id: Some(STEP.into()),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: owner.device.clone(),
        }),
        grant_ref: grant,
        ..Default::default()
    };
    let receipt = daemon.submit(&owner, release).await.expect("submitted");
    assert_eq!(receipt.issue, None);
    let seen = own.until(daemon.head()).await;
    assert_eq!(lock_changes(&seen), [true]);
    assert!(step_changed(&seen));
}

#[tokio::test]
async fn a_design_gate_event_reaches_the_plan_of_its_mission_only() {
    let dir = TempDir::new();
    let daemon = seeded(&dir).await;
    let mut own = PlanFeed::open(&daemon, ids::MISSION_LIVE).await;
    let mut other = PlanFeed::open(&daemon, ids::MISSION_SEARCH).await;
    daemon
        .host(|tx| {
            let gate = tx.make_ref("design_gates", STEP, 1);
            tx.emit(Change::Invalidated(gate));
            Ok(())
        })
        .await
        .expect("host")
        .expect("emitted");
    let seen = own.until(daemon.head()).await;
    assert!(
        matches!(&seen[..], [Change::Invalidated(gate)] if gate.kind == "design_gates" && gate.id == STEP),
        "{seen:?}"
    );
    assert_eq!(other.until(daemon.head()).await, []);
}

/// Commits `decide` and gives back what the writer's thread logged meanwhile.
async fn logged(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&mut Tx) -> Result<(), Rejection> + Send + 'static,
) -> String {
    let run = daemon.store.run(move |writer| {
        // While only one dispatcher exists, a parallel test's thread without it would mute these callsites for all.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let (mut log, sink) = std::io::pipe().expect("pipe");
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(Arc::new(sink))
            .finish();
        let decided = tracing::subscriber::with_default(subscriber, || writer.internal(decide));
        decided.expect("no storage error").expect("accepted");
        let mut text = String::new();
        log.read_to_string(&mut text).expect("log");
        text
    });
    run.await.expect("run")
}

#[tokio::test]
async fn a_pipelining_mark_and_its_compaction_reach_the_plan_of_its_mission_only() {
    const LANE: &str = "marked-lane";
    let dir = TempDir::new();
    let daemon = seeded(&dir).await;
    let add_lane = daemon.host(|tx| {
        let meta = NodeMeta {
            mission_id: ids::MISSION_LIVE.into(),
            done: true,
            ..Default::default()
        };
        tx.internal().nodes.insert(LANE.into(), meta);
        tx.put(v1::PlanNode {
            id: LANE.into(),
            revision: 1,
            requires_pr: Some(false),
            ..Default::default()
        });
        Ok(())
    });
    add_lane.await.expect("host").expect("added");
    let mut own = PlanFeed::open(&daemon, ids::MISSION_LIVE).await;
    let mut other = PlanFeed::open(&daemon, ids::MISSION_SEARCH).await;

    let mark = CodeReady {
        code_ready: true,
        sha: "1".repeat(40),
        branch: None,
        final_sha: None,
    };
    let orphan = mark.clone();
    let marked = daemon.host(move |tx| {
        store::put_mark(tx, LANE, mark.clone())?;
        let final_sha = Some(mark.sha.clone());
        store::put_mark(tx, LANE, CodeReady { final_sha, ..mark })
    });
    marked.await.expect("host").expect("marked");
    let seen = own.until(daemon.head()).await;
    assert!(
        matches!(&seen[..], [Change::Invalidated(row)] if row.kind == "node_pipelining" && row.id == LANE),
        "{seen:?}"
    );

    let log = logged(&daemon, |tx| {
        let request = v1::CompactPlanRequest {
            meta: Some(v1::CommandMeta::default()),
            milestone_id: "compacted".into(),
            selection: vec![v1::NodeRevisionPrecondition {
                node_id: LANE.into(),
                expected_revision: 1,
            }],
            ..Default::default()
        };
        compact_plan(tx, &request).map(drop)
    });
    let log = log.await;
    assert!(!log.contains("raw_row_without_node"), "{log}");
    let rows = daemon.read(|state| state.internal.pipelining.nodes.len());
    assert_eq!(rows, 0, "the mark is gone too");
    let seen = own.until(daemon.head()).await;
    assert!(
        matches!(&seen[..], [Change::Deleted(node)] if node.kind == v1::PlanNode::KIND && node.id == LANE),
        "{seen:?}"
    );
    assert_eq!(other.until(daemon.head()).await, []);

    let log = logged(&daemon, |tx| store::put_mark(tx, "no-lane", orphan)).await;
    assert!(
        log.contains("raw_row_without_node"),
        "the log is read: {log}"
    );
}
