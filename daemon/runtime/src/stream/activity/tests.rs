use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1::ActivityAudience::{HostReaders, Owner, Principal};
use akort_proto::v1::event::Change;
use akort_proto::v1::server_frame::Frame;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::super::{OUTBOUND_DEPTH, Queued, Sink, serve_interest};
use super::*;
use crate::daemon::DaemonConfig;
use crate::event_scope::{ACTIVITY_FLOOR_KEY, EventScope};
use crate::state::Entity;
use crate::storage::set_meta;

const THREAD: &str = "mission-1";
const PROJECT: &str = "project-1";
const AGENT: &str = "agent-1";

struct Host {
    daemon: Arc<AkortDaemon>,
    dir: std::path::PathBuf,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Host {
    fn open() -> Self {
        let dir = std::env::temp_dir().join(format!("akort-activity-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let daemon = crate::daemon::test_support::template::open(DaemonConfig::new(&dir));
        Self {
            daemon: daemon.expect("open daemon"),
            dir,
        }
    }

    async fn write(&self, body: impl FnOnce(&mut crate::storage::Tx) + Send + 'static) {
        let done = self.daemon.host(move |tx| {
            body(tx);
            Ok(())
        });
        done.await.expect("host").expect("accepted");
    }

    async fn put(&self, rows: Vec<v1::ActivityEvent>) {
        self.write(|tx| rows.into_iter().for_each(|row| tx.put(row)))
            .await;
    }

    async fn remove(&self, ids: Vec<String>) {
        self.write(move |tx| {
            for id in ids {
                assert!(tx.remove::<v1::ActivityEvent>(&id).is_some(), "{id}");
            }
        })
        .await;
    }

    fn target(&self) -> v1::Target {
        v1::Target {
            environment_id: self.daemon.environment_id().into(),
            ..Default::default()
        }
    }

    /// The ids `GetActivity` answers; a refused caller sees none.
    async fn listed(&self, viewer: &Actor, target: v1::Target) -> BTreeSet<String> {
        match journal(&self.daemon, viewer, Some(target)).await {
            Ok(journal) => journal.rows.iter().map(Entity::key).collect(),
            Err(status) => {
                let reads_host = matches!(viewer.kind, ActorKind::Owner | ActorKind::Device);
                assert!(!reads_host, "{status:?}");
                BTreeSet::new()
            }
        }
    }

    /// An open interest of `viewer`, past its first `CaughtUp`, with what it replayed until then.
    async fn subscribe(
        &self,
        viewer: &Actor,
        collection: &str,
        target: v1::Target,
        after_cursor: Option<u64>,
    ) -> (Subscription, Seen) {
        let (tx, frames) = mpsc::channel(OUTBOUND_DEPTH);
        let head = self.daemon.head();
        let request = v1::SubscribeRequest {
            interest_id: "activity".into(),
            generation: 1,
            target: Some(target),
            collection: collection.into(),
            after_cursor,
            ..Default::default()
        };
        let task = tokio::spawn(serve_interest(
            self.daemon.clone(),
            viewer.device.clone(),
            viewer.clone(),
            request,
            Sink { tx, gate: None },
        ));
        let mut subscription = Subscription { frames, task };
        let seen = subscription.until(head).await;
        (subscription, seen)
    }
}

/// Ids an interest got as rows, and ids it got as deletions.
#[derive(Debug, Default, PartialEq)]
struct Seen {
    rows: BTreeSet<String>,
    deleted: BTreeSet<String>,
}

struct Subscription {
    frames: mpsc::Receiver<Queued>,
    task: JoinHandle<()>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Subscription {
    /// Journal events delivered until the interest has caught up with `head`.
    async fn until(&mut self, head: u64) -> Seen {
        let mut seen = Seen::default();
        loop {
            let queued = tokio::time::timeout(Duration::from_secs(10), self.frames.recv())
                .await
                .expect("frame within deadline")
                .expect("interest open");
            match queued.frame.expect("no error").frame {
                Some(Frame::Delta(delta)) => match delta.event.and_then(|event| event.change) {
                    Some(Change::Activity(row)) => {
                        seen.rows.insert(row.key());
                    }
                    Some(Change::Deleted(gone)) if gone.kind == v1::ActivityEvent::KIND => {
                        seen.deleted.insert(gone.id);
                    }
                    _ => {}
                },
                Some(Frame::CaughtUp(at)) if at.cursor >= head => return seen,
                Some(Frame::CaughtUp(_) | Frame::Ready(_)) => {}
                other => panic!("unexpected frame: {other:?}"),
            }
        }
    }
}

fn viewers() -> [(&'static str, Actor); 5] {
    [
        ("owner", Actor::owner()),
        ("own device", Actor::device("alice", "alice-phone")),
        ("other device", Actor::device("bob", "bob-phone")),
        ("agent", Actor::agent("token", AGENT, "lead", THREAD, 1, 1)),
        ("bridge", Actor::bridge("token", "default")),
    ]
}

/// A row of [`AGENT`] in [`THREAD`]; a `PRINCIPAL` one is for alice.
fn row(id: &str, audience: Option<v1::ActivityAudience>) -> v1::ActivityEvent {
    v1::ActivityEvent {
        r#ref: Some(v1::Ref {
            kind: v1::ActivityEvent::KIND.into(),
            id: id.into(),
            ..Default::default()
        }),
        kind: Some(v1::ActivityKind::AgentFailed as i32),
        mission_id: Some(THREAD.into()),
        agent_id: Some(AGENT.into()),
        project_id: Some(PROJECT.into()),
        count: 1,
        audience: audience.map(|audience| audience as i32),
        principal_id: match audience {
            Some(Principal) => "alice".into(),
            _ => String::new(),
        },
        ..Default::default()
    }
}

fn ids(ids: &[&str]) -> BTreeSet<String> {
    ids.iter().map(|id| (*id).to_owned()).collect()
}

/// Commits `rows`, then deletes them, and asserts that `viewer` sees exactly `expected` in the list, live, in replay and as deletions.
async fn assert_seen_four_ways(
    who: &str,
    viewer: &Actor,
    rows: Vec<v1::ActivityEvent>,
    expected: &BTreeSet<String>,
) {
    let host = Host::open();
    let all = rows.iter().map(Entity::key).collect();
    let as_rows = Seen {
        rows: expected.clone(),
        ..Default::default()
    };
    let as_deletions = Seen {
        deleted: expected.clone(),
        ..Default::default()
    };
    let start = host.daemon.head();
    let (mut live, before) = host
        .subscribe(viewer, "activity", host.target(), None)
        .await;
    assert_eq!(before, Seen::default(), "{who}");

    host.put(rows).await;
    let written = host.daemon.head();
    assert_eq!(live.until(written).await, as_rows, "{who}: live");
    let listed = host.listed(viewer, host.target()).await;
    assert_eq!(&listed, expected, "{who}: list");
    let (_replay, replayed) = host
        .subscribe(viewer, "activity", host.target(), Some(start))
        .await;
    assert_eq!(replayed, as_rows, "{who}: replay");

    host.remove(all).await;
    let deleted = live.until(host.daemon.head()).await;
    assert_eq!(deleted, as_deletions, "{who}: live deletion");
    let (_replay, replayed) = host
        .subscribe(viewer, "activity", host.target(), Some(written))
        .await;
    assert_eq!(replayed, as_deletions, "{who}: replayed deletion");
}

#[tokio::test]
async fn list_live_replay_and_deletion_agree_for_every_viewer_and_audience() {
    let expected = [
        ids(&["host", "owner", "principal"]),
        ids(&["host", "principal"]),
        ids(&["host"]),
        ids(&[]),
        ids(&[]),
    ];
    for ((who, viewer), expected) in viewers().into_iter().zip(expected) {
        let rows = vec![
            row("owner", Some(Owner)),
            row("principal", Some(Principal)),
            row("host", Some(HostReaders)),
        ];
        assert_seen_four_ways(who, &viewer, rows, &expected).await;
    }
}

#[tokio::test]
async fn a_row_without_an_audience_reaches_only_the_owner() {
    for (who, viewer) in viewers() {
        let expected = if who == "owner" {
            ids(&["bare"])
        } else {
            ids(&[])
        };
        assert_seen_four_ways(who, &viewer, vec![row("bare", None)], &expected).await;
    }
}

#[test]
fn an_unreadable_audience_or_principal_fails_closed() {
    let scope = |audience: Option<i32>, principal: Option<&str>| EventScope {
        audience,
        principal_id: principal.map(str::to_owned),
        ..Default::default()
    };
    for closed in [
        scope(None, Some("alice")),
        scope(Some(99), Some("alice")),
        scope(Some(Principal as i32), None),
        scope(Some(Principal as i32), Some("")),
    ] {
        for (who, viewer) in viewers() {
            let visible = row_visible_to(&viewer, &closed);
            assert_eq!(visible, who == "owner", "{who}: {closed:?}");
        }
        assert!(!row_visible_to(&Actor::device("", "nameless"), &closed));
    }
}

#[tokio::test]
async fn an_interest_that_names_an_agent_thread_id_or_node_or_everything_gets_no_rows() {
    let host = Host::open();
    let owner = Actor::owner();
    let start = host.daemon.head();
    host.put(vec![row("row", Some(HostReaders))]).await;
    let target = |set: fn(&mut v1::Target)| {
        let mut target = host.target();
        set(&mut target);
        target
    };
    let hidden = [
        ("agent", target(|t| t.entity_id = Some(AGENT.into()))),
        ("row id", target(|t| t.entity_id = Some("row".into()))),
        (
            "thread id",
            target(|t| t.thread_id = Some("thread-agent-1".into())),
        ),
        ("node", target(|t| t.node_id = Some("node-1".into()))),
        (
            "another thread",
            target(|t| t.mission_id = Some("mission-2".into())),
        ),
    ];
    let shown = [
        ("thread", target(|t| t.mission_id = Some(THREAD.into()))),
        ("project", target(|t| t.project_id = Some(PROJECT.into()))),
    ];
    let hidden = hidden.into_iter().map(|case| (case, ids(&[])));
    let shown = shown.into_iter().map(|case| (case, ids(&["row"])));
    for ((what, target), expected) in hidden.chain(shown) {
        let listed = host.listed(&owner, target.clone()).await;
        assert_eq!(listed, expected, "{what}: list");
        let (_open, seen) = host
            .subscribe(&owner, "activity", target, Some(start))
            .await;
        assert_eq!(seen.rows, expected, "{what}: replay");
    }

    let mut open = Vec::new();
    for collection in ["*", "", "agents"] {
        let (live, seen) = host
            .subscribe(&owner, collection, host.target(), Some(start))
            .await;
        assert_eq!(seen, Seen::default(), "{collection:?}: replay");
        open.push((collection, live));
    }
    host.remove(vec!["row".into()]).await;
    host.put(vec![row("later", Some(HostReaders))]).await;
    for (collection, mut live) in open {
        let seen = live.until(host.daemon.head()).await;
        assert_eq!(seen, Seen::default(), "{collection:?}: live");
    }
}

#[tokio::test]
async fn the_response_carries_the_head_and_the_floor_and_refuses_an_unreadable_one() {
    let host = Host::open();
    let owner = Actor::owner();
    host.put(vec![row("row", Some(Owner))]).await;
    let read = || journal(&host.daemon, &owner, Some(host.target()));
    let first = read().await.expect("journal");
    assert_eq!(first.evicted_through, 0, "nothing was ever evicted");
    let at = first.at.expect("cursor");
    assert_eq!(at.cursor, host.daemon.head());
    assert_eq!(at.stream_epoch, host.daemon.stream_epoch());

    for (stored, floor) in [("41", Some(41)), ("forty", None), ("-1", None), ("", None)] {
        host.write(move |tx| set_meta(tx.sql(), ACTIVITY_FLOOR_KEY, stored).expect("meta"))
            .await;
        let read = read().await.map(|journal| journal.evicted_through);
        assert_eq!(read.ok(), floor, "{stored:?}");
    }
}

#[tokio::test]
async fn a_target_on_another_host_is_not_found() {
    let host = Host::open();
    let elsewhere = v1::Target {
        environment_id: "elsewhere".into(),
        ..Default::default()
    };
    let refused = journal(&host.daemon, &Actor::owner(), Some(elsewhere)).await;
    assert_eq!(refused.expect_err("refused").code(), tonic::Code::NotFound);
}
