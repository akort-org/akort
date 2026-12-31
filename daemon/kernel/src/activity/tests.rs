mod audience;
mod finished;
mod floor;
mod limits;

use std::sync::Arc;

use akort_proto::v1::ActivityAudience;
use tokio::sync::Notify;
use v1::{AgentState, MergeQueueState, RouteEventKind};

use super::*;
use crate::error::{DaemonError, Rejection, invalid};
use crate::event_scope::activity_floor;
use crate::import_scope::{encode_import_origin, import_origin_key};
use crate::state::NodeMeta;
use crate::storage::{OpenOptions, Store, set_meta};
use crate::test_support::TempDir;

struct Host {
    store: Store,
    dir: TempDir,
}

impl Host {
    fn open() -> Self {
        let dir = TempDir::new("journal");
        let store = open_store(&dir, "env");
        Self { store, dir }
    }

    fn reopen(self) -> Self {
        self.store.shutdown();
        drop(self.store);
        let store = open_store(&self.dir, "env");
        Self {
            store,
            dir: self.dir,
        }
    }

    async fn decide(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<(), Rejection> + Send + 'static,
    ) -> Result<(), Rejection> {
        let done = self.store.run(move |writer| writer.internal(body));
        done.await.expect("run").expect("no storage error")
    }

    async fn write(&self, body: impl FnOnce(&mut Tx) + Send + 'static) {
        let done = self.decide(move |tx| {
            body(tx);
            Ok(())
        });
        done.await.expect("accepted");
    }

    fn rows(&self) -> Vec<v1::ActivityEvent> {
        let state = self.store.state.read();
        state.tables.activity.values().cloned().collect()
    }

    fn kinds(&self) -> Vec<ActivityKind> {
        self.rows().iter().map(ActivityEventKind::known).collect()
    }

    fn floor(&self) -> u64 {
        let read = self.store.read_sql_blocking(activity_floor);
        read.expect("a readable floor")
    }
}

trait ActivityEventKind {
    fn known(&self) -> ActivityKind;
}

impl ActivityEventKind for v1::ActivityEvent {
    fn known(&self) -> ActivityKind {
        ActivityKind::try_from(self.kind.expect("a kind")).expect("a known kind")
    }
}

fn open_store(dir: &TempDir, env: &str) -> Store {
    let options = OpenOptions {
        state_dir: &dir.0,
        environment_id: Some(env),
        clock: Arc::new(crate::clock::SystemClock),
        outbox_notify: Arc::new(Notify::new()),
        mesh: Default::default(),
    };
    Store::open(options, |_| Ok(())).expect("open store")
}

fn put_mission(tx: &mut Tx, id: &str, project_id: &str) {
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", id, 1)),
        project_id: project_id.into(),
        title: format!("Title of {id}"),
        pause_phase: Some(v1::PausePhase::Live as i32),
        ..Default::default()
    });
}

fn put_agent(tx: &mut Tx, id: &str, mission_id: &str, parent: Option<&str>, state: AgentState) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        parent_id: parent.map(str::to_owned),
        thread_id: format!("thread-{id}"),
        title: format!("Title of {id}"),
        state: Some(state as i32),
        ..Default::default()
    });
    let agents = &mut tx.internal().agents;
    let meta = agents.entry(id.to_owned()).or_default();
    meta.mission_id = mission_id.to_owned();
}

fn set_state(tx: &mut Tx, id: &str, state: AgentState) {
    let mut agent = tx.get::<v1::Agent>(id).cloned().expect("agent");
    agent.state = Some(state as i32);
    tx.put(agent);
}

fn put_pr(tx: &mut Tx, id: &str, state: MergeQueueState) {
    tx.put(v1::PullRequest {
        r#ref: Some(tx.make_ref("prs", id, 1)),
        number: 7,
        branch: "fix".into(),
        lane_id: "lane".into(),
        queue_state: Some(state as i32),
        ..Default::default()
    });
}

fn put_account(tx: &mut Tx, status: v1::AccountLifecycleStatus) {
    tx.put(v1::Account {
        r#ref: Some(tx.make_ref("accounts", "account", 1)),
        label: "Work".into(),
        status: Some(status as i32),
        ..Default::default()
    });
}

fn put_batch(tx: &mut Tx, id: &str, unresolved_count: u64) {
    tx.put(v1::RecoveryBatch {
        recovery_id: id.into(),
        total_leads: 2,
        unresolved_count,
        ..Default::default()
    });
}

fn put_route(tx: &mut Tx, id: &str, kind: RouteEventKind) {
    tx.put(v1::RouteEvent {
        r#ref: Some(tx.make_ref("route_events", id, 1)),
        agent_id: "root".into(),
        kind: Some(kind as i32),
        ..Default::default()
    });
}

fn set_origin(tx: &mut Tx, kind: &str, id: &str, origin: &ImportOrigin) {
    let value = encode_import_origin(origin).expect("encode");
    set_meta(tx.sql(), &import_origin_key(kind, id), &value).expect("meta");
}

fn origin(import_id: &str, creator: &str) -> ImportOrigin {
    ImportOrigin {
        import_id: import_id.into(),
        creator: creator.into(),
    }
}

fn failed_in(mission_id: &str) -> ActivityDraft {
    ActivityDraft {
        mission_id: Some(mission_id.into()),
        ..ActivityDraft::new(ActivityKind::AgentFailed, ActivitySeverity::Error)
    }
}

/// Every row the net rules watch, in a state that is no event.
fn seed_quiet(tx: &mut Tx) {
    put_mission(tx, "mission", "project");
    put_agent(tx, "root", "mission", None, AgentState::Running);
    let node = NodeMeta {
        mission_id: "mission".into(),
        ..Default::default()
    };
    tx.internal().nodes.insert("lane".into(), node);
    put_pr(tx, "good", MergeQueueState::Merging);
    put_pr(tx, "bad", MergeQueueState::Merging);
    put_account(tx, v1::AccountLifecycleStatus::AccountStatusActive);
    put_batch(tx, "batch", 2);
}

#[tokio::test]
async fn each_net_rule_records_its_change_once() {
    let host = Host::open();
    host.write(seed_quiet).await;
    assert_eq!(host.kinds(), [], "new rows are no events");
    let change = |tx: &mut Tx| {
        set_state(tx, "root", AgentState::Failed);
        put_pr(tx, "good", MergeQueueState::Merged);
        put_pr(tx, "bad", MergeQueueState::Failed);
        put_account(tx, v1::AccountLifecycleStatus::AccountStatusDisconnected);
        put_batch(tx, "batch", 0);
        put_route(tx, "r1", RouteEventKind::Rollover);
        put_route(tx, "r2", RouteEventKind::Stopped);
        put_route(tx, "r3", RouteEventKind::Failback);
        put_route(tx, "r4", RouteEventKind::ManualSwitch);
        put_route(tx, "r5", RouteEventKind::Pinned);
    };
    host.write(change).await;
    use ActivityKind as K;
    let recorded = [
        K::AgentFailed,
        K::PrMergeFailed,
        K::AccountDisconnected,
        K::RouteRollover,
        K::RouteStopped,
        K::PrMerged,
        K::LeadsResumed,
        K::RouteFailback,
    ];
    assert_eq!(host.kinds(), recorded, "errors first");
    for row in host.rows() {
        assert_eq!(row.audience, Some(ActivityAudience::HostReaders as i32));
        assert_eq!(row.count, 1);
        let in_thread = !matches!(row.known(), K::AccountDisconnected | K::LeadsResumed);
        let mission = in_thread.then_some("mission");
        assert_eq!(row.mission_id.as_deref(), mission, "{row:?}");
        assert_eq!(row.project_id.as_deref(), in_thread.then_some("project"));
    }
    assert_eq!(host.rows()[1].subject_title, "#7 fix");
    assert_eq!(host.rows()[2].subject_title, "Work");

    host.write(change).await;
    assert_eq!(host.kinds(), recorded, "the same rows again");
}

#[tokio::test]
async fn a_rollover_names_the_harness_it_moved_to() {
    let host = Host::open();
    host.write(|tx| {
        seed_quiet(tx);
        let harness = v1::Harness {
            r#ref: Some(tx.make_ref(v1::Harness::KIND, "codex", 1)),
            harness_key: "codex".into(),
            label: "Codex".into(),
            ..Default::default()
        };
        tx.put(harness);
    })
    .await;
    for (id, from) in [("moved", "claude"), ("stayed", "codex")] {
        host.write(move |tx| {
            let route = |harness: &str| v1::RouteTarget {
                harness_key: harness.into(),
                ..Default::default()
            };
            tx.put(v1::RouteEvent {
                r#ref: Some(tx.make_ref("route_events", id, 1)),
                agent_id: "root".into(),
                kind: Some(RouteEventKind::Rollover as i32),
                from_route: Some(route(from)),
                to_route: Some(route("codex")),
                ..Default::default()
            });
        })
        .await;
    }
    let titles: Vec<_> = host
        .rows()
        .iter()
        .map(|r| r.subject_title.clone())
        .collect();
    assert_eq!(titles, ["Codex", ""], "only another harness is a move");
}

#[tokio::test]
async fn two_rollovers_in_one_transaction_name_each_harness_and_keep_it_after_rename() {
    let host = Host::open();
    host.write(|tx| {
        seed_quiet(tx);
        put_agent(tx, "child", "mission", Some("root"), AgentState::Running);
        for (key, label) in [("codex", "Codex"), ("gemini", "Gemini")] {
            tx.put(v1::Harness {
                r#ref: Some(tx.make_ref(v1::Harness::KIND, key, 1)),
                harness_key: key.into(),
                label: label.into(),
                ..Default::default()
            });
        }
    })
    .await;

    host.write(|tx| {
        let route = |harness: &str| v1::RouteTarget {
            harness_key: harness.into(),
            ..Default::default()
        };
        for (id, agent, to) in [("m1", "root", "codex"), ("m2", "child", "gemini")] {
            tx.put(v1::RouteEvent {
                r#ref: Some(tx.make_ref("route_events", id, 1)),
                agent_id: agent.into(),
                kind: Some(RouteEventKind::Rollover as i32),
                from_route: Some(route("claude")),
                to_route: Some(route(to)),
                ..Default::default()
            });
        }
    })
    .await;

    let titles = || {
        host.rows()
            .into_iter()
            .map(|row| (row.agent_id, row.subject_title))
            .collect::<BTreeMap<_, _>>()
    };
    let expected = BTreeMap::from([
        (Some("root".into()), "Codex".into()),
        (Some("child".into()), "Gemini".into()),
    ]);
    assert_eq!(titles(), expected);

    host.write(|tx| {
        let mut harness = tx.get::<v1::Harness>("codex").cloned().expect("codex");
        harness.label = "Codex Renamed".into();
        tx.put(harness);
    })
    .await;
    assert_eq!(titles(), expected, "written rows keep the old label");
}

#[tokio::test]
async fn a_rollover_warns_once_per_event_when_the_harness_label_is_missing_or_empty() {
    #[derive(Clone, Default)]
    struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("log").extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let host = Host::open();
    host.write(|tx| {
        seed_quiet(tx);
        put_agent(tx, "child", "mission", Some("root"), AgentState::Running);
        tx.put(v1::Harness {
            r#ref: Some(tx.make_ref(v1::Harness::KIND, "blank", 1)),
            harness_key: "blank".into(),
            label: String::new(),
            ..Default::default()
        });
    })
    .await;

    let log = Capture::default();
    let sink = log.clone();
    let done = host.store.run(move |writer| {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            writer.internal(|tx| {
                let route = |harness: &str| v1::RouteTarget {
                    harness_key: harness.into(),
                    ..Default::default()
                };
                for (id, agent, to) in [
                    ("r-missing", "root", "ghost"),
                    ("r-empty", "child", "blank"),
                ] {
                    tx.put(v1::RouteEvent {
                        r#ref: Some(tx.make_ref("route_events", id, 1)),
                        agent_id: agent.into(),
                        kind: Some(RouteEventKind::Rollover as i32),
                        from_route: Some(route("claude")),
                        to_route: Some(route(to)),
                        ..Default::default()
                    });
                }
                Ok(())
            })
        })
    });
    done.await
        .expect("run")
        .expect("no storage error")
        .expect("accepted");

    let titles: BTreeMap<_, _> = host
        .rows()
        .into_iter()
        .map(|row| (row.agent_id, row.subject_title))
        .collect();
    assert_eq!(
        titles,
        BTreeMap::from([
            (Some("root".into()), "ghost".into()),
            (Some("child".into()), "blank".into()),
        ])
    );
    let output = String::from_utf8(log.0.lock().expect("log").clone()).expect("utf-8");
    let warns: Vec<_> = output
        .lines()
        .filter(|line| line.contains("WARN"))
        .collect();
    assert_eq!(warns.len(), 2, "{output}");
    assert!(
        warns
            .iter()
            .any(|line| line.contains("harness_key=ghost") && line.contains("agent_id=root")),
        "{output}"
    );
    assert!(
        warns
            .iter()
            .any(|line| line.contains("harness_key=blank") && line.contains("agent_id=child")),
        "{output}"
    );
}

#[tokio::test]
async fn rows_that_are_new_or_gone_at_the_end_record_nothing() {
    let host = Host::open();
    host.write(|tx| {
        seed_quiet(tx);
        put_agent(tx, "imported", "mission", None, AgentState::Failed);
        put_agent(tx, "fresh", "mission", None, AgentState::Running);
        set_state(tx, "fresh", AgentState::Failed);
        put_pr(tx, "old", MergeQueueState::Merged);
    })
    .await;
    host.write(|tx| {
        put_pr(tx, "bad", MergeQueueState::Failed);
        tx.remove::<v1::PullRequest>("bad");
        put_route(tx, "gone", RouteEventKind::Stopped);
        tx.remove::<v1::RouteEvent>("gone");
        set_state(tx, "root", AgentState::Failed);
        set_state(tx, "root", AgentState::Running);
    })
    .await;
    assert_eq!(host.kinds(), []);
}

#[tokio::test]
async fn a_rolled_back_transaction_or_savepoint_leaves_no_row() {
    let host = Host::open();
    host.write(seed_quiet).await;
    let head = host.store.head();
    let refused = host.decide(|tx| {
        set_state(tx, "root", AgentState::Failed);
        tx.record_activity(failed_in("mission"));
        Err(invalid())
    });
    assert!(refused.await.is_err());
    assert_eq!((host.kinds(), host.store.head()), (vec![], head));

    host.write(|tx| {
        put_pr(tx, "good", MergeQueueState::Merged);
        tx.record_activity(failed_in("before"));
        let refused = tx.savepoint(|tx| {
            set_state(tx, "root", AgentState::Failed);
            put_pr(tx, "good", MergeQueueState::Failed);
            tx.record_activity(failed_in("inside"));
            Err::<(), _>(DaemonError::Invalid("refused".into()))
        });
        assert!(refused.expect("rolled back").is_err());
    })
    .await;
    let missions: Vec<_> = host.rows().into_iter().map(|row| row.mission_id).collect();
    assert_eq!(missions, [Some("before".into()), Some("mission".into())]);
    let kinds = [ActivityKind::AgentFailed, ActivityKind::PrMerged];
    assert_eq!(host.kinds(), kinds);
}

#[tokio::test]
async fn a_row_removed_and_added_again_counts_from_its_state_before() {
    let host = Host::open();
    host.write(|tx| {
        seed_quiet(tx);
        put_agent(tx, "failed", "mission", None, AgentState::Failed);
        put_pr(tx, "merged", MergeQueueState::Merged);
    })
    .await;
    host.write(|tx| {
        for id in ["root", "failed"] {
            tx.remove::<v1::Agent>(id).expect("removed");
            put_agent(tx, id, "mission", None, AgentState::Failed);
        }
        for id in ["good", "merged"] {
            tx.remove::<v1::PullRequest>(id).expect("removed");
            put_pr(tx, id, MergeQueueState::Merged);
        }
    })
    .await;
    let of: Vec<_> = host
        .rows()
        .into_iter()
        .map(|row| (row.agent_id, row.subject.map(|pr| pr.id)))
        .collect();
    let changed = [(Some("root".into()), None), (None, Some("good".into()))];
    assert_eq!(of, changed, "only a state that differs is an event");
    host.write(|tx| {
        tx.remove::<v1::Agent>("root").expect("removed");
        put_agent(tx, "root", "mission", None, AgentState::Running);
        tx.remove::<v1::PullRequest>("good").expect("removed");
        put_pr(tx, "good", MergeQueueState::Merging);
    })
    .await;
    assert_eq!(host.rows().len(), 2, "the way back is no event");
}

#[tokio::test]
async fn a_savepoint_takes_back_only_the_notes_it_made_first() {
    let host = Host::open();
    host.write(seed_quiet).await;
    host.write(|tx| {
        set_state(tx, "root", AgentState::Failed);
        let refused = tx.savepoint(|tx| {
            set_state(tx, "root", AgentState::Running);
            put_pr(tx, "good", MergeQueueState::Merged);
            Err::<(), _>(DaemonError::Invalid("refused".into()))
        });
        assert!(refused.expect("rolled back").is_err());
        let noted = |kind| tx.journal.noted.get(kind).map_or(0, BTreeMap::len);
        assert_eq!((noted("agents"), noted("prs")), (1, 0));
        assert_eq!(tx.journal.order.len(), 1);
    })
    .await;
    assert_eq!(host.kinds(), [ActivityKind::AgentFailed]);
}
