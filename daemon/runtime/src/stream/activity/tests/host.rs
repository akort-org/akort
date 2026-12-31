//! A host with every kind of journal viewer, and what an interest of one gets.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1::ActivityAudience::Principal;
use akort_proto::v1::event::Change;
use akort_proto::v1::server_frame::Frame;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::super::super::{OUTBOUND_DEPTH, Queued, Sink, serve_interest};
use super::super::*;
use crate::daemon::DaemonConfig;
use crate::state::{AgentMeta, MissionMeta};
use crate::storage::Tx;

pub(super) const THREAD: &str = "mission-1";
pub(super) const PROJECT: &str = "project-1";
pub(super) const AGENT: &str = "agent-1";

pub(super) struct Host {
    pub(super) daemon: Arc<AkortDaemon>,
    bridge: Actor,
    dir: std::path::PathBuf,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Host {
    /// A host with [`AGENT`] and a bridge, both active: each may read what its own kind is allowed to.
    pub(super) async fn open() -> Self {
        let dir = std::env::temp_dir().join(format!("akort-activity-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let daemon = crate::daemon::test_support::template::open(DaemonConfig::new(&dir))
            .expect("open daemon");
        let owner = Actor::owner();
        let mint = v1::MintBridgeTokenRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: akort_proto::new_request_id(),
                target: Some(v1::Target {
                    environment_id: daemon.environment_id().into(),
                    ..Default::default()
                }),
                expected_revision: 0,
                device_id: owner.device.clone(),
            }),
            profile_id: "default".into(),
            ttl_secs: Some(3_600),
        };
        let minted = daemon.mint_bridge_token(&owner, mint).await;
        let bridge = Actor::bridge(minted.expect("mint a bridge token").token_id, "default");
        let host = Self {
            daemon,
            bridge,
            dir,
        };
        host.write(seed_agent).await;
        for (actor, allowed) in [
            (agent(), ReadScope::Thread { thread_id: None }),
            (
                host.bridge.clone(),
                ReadScope::Browser {
                    mission_id: None,
                    node_id: None,
                },
            ),
        ] {
            let read = host.daemon.read_authorized(&actor, allowed, |_| ()).await;
            read.expect("an active credential");
        }
        host
    }

    pub(super) fn viewers(&self) -> [(&'static str, Actor); 5] {
        [
            ("owner", Actor::owner()),
            ("own device", Actor::device("alice", "alice-phone")),
            ("other device", Actor::device("bob", "bob-phone")),
            ("agent", agent()),
            ("bridge", self.bridge.clone()),
        ]
    }

    pub(super) async fn write(&self, body: impl FnOnce(&mut Tx) + Send + 'static) {
        let done = self.daemon.host(move |tx| {
            body(tx);
            Ok(())
        });
        done.await.expect("host").expect("accepted");
    }

    pub(super) async fn put(&self, rows: Vec<v1::ActivityEvent>) {
        self.write(|tx| rows.into_iter().for_each(|row| tx.put(row)))
            .await;
    }

    pub(super) fn rows(&self) -> Vec<v1::ActivityEvent> {
        let rows = |state: &crate::DaemonState| state.tables.activity.values().cloned().collect();
        self.daemon.read(rows)
    }

    pub(super) async fn remove(&self, ids: Vec<String>) {
        self.write(move |tx| {
            for id in ids {
                assert!(tx.remove::<v1::ActivityEvent>(&id).is_some(), "{id}");
            }
        })
        .await;
    }

    pub(super) fn target(&self) -> v1::Target {
        v1::Target {
            environment_id: self.daemon.environment_id().into(),
            ..Default::default()
        }
    }

    /// The rows `GetActivity` answers; an agent and a bridge must be refused, which counts as none.
    pub(super) async fn listed(&self, viewer: &Actor, target: v1::Target) -> Counts {
        let answer = journal(&self.daemon, viewer, Some(target)).await;
        if matches!(viewer.kind, ActorKind::Owner | ActorKind::Device) {
            let journal = answer.expect("journal");
            return counts(&journal.rows);
        }
        let refused = answer.expect_err("no host read");
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused:?}");
        Counts::new()
    }

    /// An open interest of `viewer`, past its first `CaughtUp`, with what it replayed until then.
    pub(super) async fn subscribe(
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

/// Journal row ids with the `count` each row says.
pub(super) type Counts = BTreeMap<String, u32>;

/// The rows an interest got, each once, and the ids it got as deletions, which carry no count.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Seen {
    pub(super) rows: Counts,
    pub(super) deleted: BTreeSet<String>,
}

impl Seen {
    pub(super) fn rows(rows: &Counts) -> Self {
        Self {
            rows: rows.clone(),
            ..Default::default()
        }
    }

    pub(super) fn deleted(rows: &Counts) -> Self {
        Self {
            deleted: rows.keys().cloned().collect(),
            ..Default::default()
        }
    }
}

pub(super) struct Subscription {
    frames: mpsc::Receiver<Queued>,
    task: JoinHandle<()>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Subscription {
    /// Journal events delivered until the interest has caught up with `head`, all within one deadline.
    pub(super) async fn until(&mut self, head: u64) -> Seen {
        tokio::time::timeout(Duration::from_secs(10), self.drain(head))
            .await
            .expect("caught up within the deadline")
    }

    async fn drain(&mut self, head: u64) -> Seen {
        let mut seen = Seen::default();
        loop {
            let queued = self.frames.recv().await.expect("interest open");
            match queued.frame.expect("no error").frame {
                Some(Frame::Delta(delta)) => match delta.event.and_then(|event| event.change) {
                    Some(Change::Activity(row)) => {
                        let again = seen.rows.insert(row.key(), row.count);
                        assert_eq!(again, None, "a row came twice: {row:?}");
                    }
                    Some(Change::Deleted(gone)) if gone.kind == v1::ActivityEvent::KIND => {
                        assert!(seen.deleted.insert(gone.id), "deleted twice");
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

pub(super) fn agent() -> Actor {
    Actor::agent("token", AGENT, "lead", THREAD, 1, 1)
}

/// Everything the host checks before it accepts [`agent`].
fn seed_agent(tx: &mut Tx) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref(v1::Agent::KIND, AGENT, 1)),
        role_key: "lead".into(),
        thread_id: "thread-agent-1".into(),
        ..Default::default()
    });
    tx.put(v1::Pin {
        agent_id: AGENT.into(),
        generation: 1,
        ..Default::default()
    });
    let meta = AgentMeta {
        mission_id: THREAD.into(),
        ..Default::default()
    };
    tx.internal().agents.insert(AGENT.into(), meta);
    let mission = MissionMeta {
        owner_epoch: 1,
        ..Default::default()
    };
    tx.internal().missions.insert(THREAD.into(), mission);
    let token = "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
         VALUES ('token', ?1, 'lead', ?2, 1, 1, 'digest', 0)";
    let inserted = tx.sql().execute(token, (AGENT, THREAD));
    assert_eq!(inserted.expect("agent token"), 1);
}

/// A row of [`AGENT`] in [`THREAD`]; a `PRINCIPAL` one is for alice.
pub(super) fn row(id: &str, audience: Option<v1::ActivityAudience>) -> v1::ActivityEvent {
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

pub(super) fn counts<'a>(rows: impl IntoIterator<Item = &'a v1::ActivityEvent>) -> Counts {
    let rows = rows.into_iter();
    rows.map(|row| (row.key(), row.count)).collect()
}

/// What [`row`]s with these ids say: one event each.
pub(super) fn ids(ids: &[&str]) -> Counts {
    ids.iter().map(|id| ((*id).to_owned(), 1)).collect()
}
