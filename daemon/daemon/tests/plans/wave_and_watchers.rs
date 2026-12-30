use std::sync::Arc;

use crate::common;
use akort_daemon_kernel::identity::{Actor, PeerTransport};
use akort_daemon_mission::mission::watchers::run_intent_key;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_supervisor::watchers::{recover_stranded, run_due};
use akort_proto::v1;
use chrono::{DateTime, Duration, Utc};
use common::*;

fn v7() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn seeded(name: &str) -> (TestDir, Arc<AkortDaemon>) {
    let dir = TestDir::new(name);
    let daemon = open_seeded(&dir, clock());
    (dir, daemon)
}

/// An account-less pool, so spawned members stay Queued without a live runtime.
async fn seeded_with_pool(name: &str) -> (TestDir, Arc<AkortDaemon>) {
    let (dir, daemon) = seeded(name);
    daemon
        .host(|tx| {
            tx.put(v1::Pool {
                r#ref: Some(tx.make_ref("pools", "empty-pool", 1)),
                pool_key: "empty-pool".into(),
                harness_key: ids::HARNESS_CODEX.into(),
                label: "Empty".into(),
                account_count: 0,
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("pool");
    (dir, daemon)
}

async fn spawn(daemon: &AkortDaemon, parent: &str, wave: Option<(&str, u64)>) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::SpawnRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                parent_id: parent.into(),
                role_key: "researcher".into(),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "guided".into(),
                    ..Default::default()
                }),
                route_ref: Some(v1::Ref {
                    kind: "pools".into(),
                    id: "empty-pool".into(),
                    ..Default::default()
                }),
                wave_id: wave.map(|(id, _)| id.to_owned()),
                expected_wave_generation: wave.map(|(_, generation)| generation),
                ..Default::default()
            },
        )
        .await
        .expect("spawn")
}

async fn spawn_ok(daemon: &AkortDaemon, parent: &str, wave: Option<(&str, u64)>) -> String {
    let receipt = spawn(daemon, parent, wave).await;
    assert_accepted(&receipt);
    receipt.result.expect("agent ref").id
}

async fn open_wave(
    daemon: &AkortDaemon,
    wave_id: &str,
    parent: &str,
    expected_count: Option<u64>,
) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::OpenWaveRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                wave_id: wave_id.into(),
                parent_id: parent.into(),
                rule: Some(v1::WaveRule::All as i32),
                expected_count,
                failure_policy: Some(v1::WaveFailurePolicy::WaitAllTerminal as i32),
            },
        )
        .await
        .expect("open wave")
}

async fn seal(daemon: &AkortDaemon, wave_id: &str, generation: u64) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::SealWaveRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                wave_id: wave_id.into(),
                expected_generation: generation,
            },
        )
        .await
        .expect("seal wave")
}

async fn stop(daemon: &AkortDaemon, agent: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::StopAgentRequest {
                meta: meta(entity(agent), 0),
                turn_id: String::new(),
            },
        )
        .await
        .expect("stop agent")
}

fn wave(daemon: &AkortDaemon, wave_id: &str) -> v1::Wave {
    daemon.read(|s| s.get::<v1::Wave>(wave_id).cloned().expect("wave row"))
}

/// Keys waiting in the agent's system inbox.
fn inbox(daemon: &AkortDaemon, agent: &str) -> Vec<String> {
    daemon.read(|s| {
        s.internal
            .agents
            .get(agent)
            .map(|meta| meta.system_inbox.iter().map(|w| w.key.clone()).collect())
            .unwrap_or_default()
    })
}

/// The agent's wake Sends in `state`.
fn continuations(daemon: &AkortDaemon, agent: &str, state: &str) -> Vec<String> {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    let mut stmt = conn
        .prepare(
            "SELECT intent_key FROM outbox WHERE kind = 'send_agent' AND target_id = ?1
             AND intent_key LIKE 'wake:%' AND state = ?2 ORDER BY created_cursor",
        )
        .expect("prepare");
    stmt.query_map([agent, state], |row| row.get(0))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

/// Acks every dispatch and records the input text the runtime received.
#[derive(Default)]
struct Recorder {
    texts: std::sync::Mutex<Vec<String>>,
    stop_during_dispatch: std::sync::Mutex<Option<(Arc<AkortDaemon>, String)>>,
    dispatched: tokio::sync::Notify,
}

impl Recorder {
    fn delivered(&self, needle: &str) -> usize {
        self.texts
            .lock()
            .expect("texts")
            .iter()
            .filter(|text| text.contains(needle))
            .count()
    }

    fn dispatches(&self) -> usize {
        self.texts.lock().expect("texts").len()
    }
}

/// Pins `agent` (if unpinned) and records the end of its active turn.
async fn settle_turn(daemon: &AkortDaemon, agent: &str) {
    let pin_agent = agent.to_owned();
    daemon
        .host(move |tx| {
            if tx.get::<v1::Pin>(&pin_agent).is_some() {
                return Ok(());
            }
            let generation =
                akort_daemon_authz::agent_tokens::next_pin_generation(tx, &pin_agent, 1)?;
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &pin_agent, generation)),
                agent_id: pin_agent.clone(),
                generation,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("pin");
    end_turn(daemon, agent).await.expect("turn boundary");
}

impl akort_daemon_mission::mission::AgentRunner for Recorder {
    fn dispatch(
        &self,
        intent: akort_daemon_mission::mission::AgentDispatch,
    ) -> akort_daemon_kernel::Io<
        '_,
        Result<
            akort_daemon_mission::mission::DispatchAck,
            akort_daemon_mission::mission::DispatchError,
        >,
    > {
        Box::pin(async move {
            if let akort_daemon_mission::mission::AgentDispatchAction::Send { payload_text } =
                &intent.action
            {
                self.texts.lock().expect("texts").push(payload_text.clone());
            }
            self.dispatched.notify_one();
            let stop = self.stop_during_dispatch.lock().expect("stop").take();
            if let Some((daemon, agent)) = stop {
                assert_accepted(&stop_agent(&daemon, &agent).await);
            }
            Ok(akort_daemon_mission::mission::DispatchAck::new(format!(
                "ack:{}",
                intent.intent_key
            )))
        })
    }
}

async fn stop_agent(daemon: &AkortDaemon, agent: &str) -> v1::Receipt {
    stop(daemon, agent).await
}

async fn resume(daemon: &AkortDaemon, agent: &str) {
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::ResumeAgentRequest {
                    meta: meta(entity(agent), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("resume"),
    );
}

/// A sealed one-member wave under `parent`; returns `(wave_id, member)`.
async fn sealed_wave(daemon: &AkortDaemon, parent: &str) -> (String, String) {
    let id = v7();
    assert_accepted(&open_wave(daemon, &id, parent, None).await);
    let member = spawn_ok(daemon, parent, Some((&id, 1))).await;
    assert_accepted(&seal(daemon, &id, 1).await);
    (id, member)
}

/// A parent spawned through the scheduler, so its `child_count` tracks its wave members.
async fn wave_parent(daemon: &AkortDaemon) -> String {
    spawn_ok(daemon, ids::AGENT_COORDINATOR, None).await
}

fn wake_text(wave_id: &str) -> String {
    format!("Wave {wave_id} finished")
}

/// An owner Send already queued for `agent`, written as the outbox row `send` would leave.
async fn queue_user_send(daemon: &AkortDaemon, agent: &str, text: &'static str) {
    let agent = agent.to_owned();
    daemon
        .host(move |tx| {
            let thread_id = tx.get::<v1::Agent>(&agent).expect("agent").thread_id.clone();
            let generation = tx.internal_ref().agents[&agent].turn_generation + 1;
            let origin = akort_daemon_mission::harness::session_store::turn_fence(tx, &agent);
            let payload = serde_json::json!({
                "kind": "send",
                "origin": origin,
                "agent_id": agent,
                "thread_id": thread_id,
                "turn_id": format!("turn-{agent}-user"),
                "turn_generation": generation,
                "payload_text": text,
                "command_id": "user-send-1",
                "actor": "owner",
                "device_id": "desktop-local",
                "target_bytes": [],
                "result_ref_bytes": [],
                "revision": generation,
            });
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                     VALUES ('user-send-1', 'send_agent', 'agents', ?1, ?2, 'pending', 0)",
                    rusqlite::params![agent, payload.to_string().into_bytes()],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("user send");
}

#[tokio::test]
async fn wave_ids_are_uuid_v7_and_generation_cas_blocks_aba() {
    let (_dir, daemon) = seeded_with_pool("wave-aba").await;
    let parent = wave_parent(&daemon).await;

    let v4 = "550e8400-e29b-41d4-a716-446655440000";
    assert_rejected(
        &open_wave(&daemon, v4, &parent, None).await,
        v1::IssueCode::InvalidArgument,
    );
    let id = v7();
    assert_accepted(&open_wave(&daemon, &id, &parent, None).await);
    assert_rejected(
        &open_wave(&daemon, &id, &parent, None).await,
        v1::IssueCode::RevisionConflict,
    );

    spawn_ok(&daemon, &parent, Some((&id, 1))).await;
    assert_rejected(
        &seal(&daemon, &id, 0).await,
        v1::IssueCode::RevisionConflict,
    );
    assert_accepted(&seal(&daemon, &id, 1).await);
    assert_eq!(wave(&daemon, &id).generation, 2);
    assert_rejected(
        &seal(&daemon, &id, 1).await,
        v1::IssueCode::RevisionConflict,
    );
    assert_rejected(&seal(&daemon, &id, 2).await, v1::IssueCode::GateBlocked);
    assert_rejected(
        &spawn(&daemon, &parent, Some((&id, 1))).await,
        v1::IssueCode::RevisionConflict,
    );
    assert_rejected(
        &spawn(&daemon, &parent, Some((&id, 2))).await,
        v1::IssueCode::GateBlocked,
    );
    shutdown(daemon);
}

#[tokio::test]
async fn unsealed_wave_never_fires_and_seal_arms_exactly_one_wake() {
    let (_dir, daemon) = seeded_with_pool("wave-seal-once").await;
    let parent = wave_parent(&daemon).await;
    let id = v7();
    assert_accepted(&open_wave(&daemon, &id, &parent, None).await);
    let a = spawn_ok(&daemon, &parent, Some((&id, 1))).await;
    let b = spawn_ok(&daemon, &parent, Some((&id, 1))).await;
    assert_accepted(&stop(&daemon, &a).await);
    assert_accepted(&stop(&daemon, &b).await);

    let unsealed = wave(&daemon, &id);
    assert_eq!(unsealed.finished_count, 2);
    assert!(unsealed.wake_receipt.is_none(), "ALL fired while unsealed");
    assert!(inbox(&daemon, &parent).is_empty());

    assert_accepted(&seal(&daemon, &id, 1).await);
    let results = wave(&daemon, &id)
        .wake_receipt
        .and_then(|r| r.result)
        .expect("child results ref")
        .id;
    let body = daemon.read(|s| {
        s.get::<v1::Chunk>(&format!("{results}/0"))
            .map(|c| String::from_utf8(c.data.clone()).expect("utf8"))
            .expect("results chunk")
    });
    assert!(body.contains(&a) && body.contains(&b), "{body}");
    assert_eq!(inbox(&daemon, &parent), [format!("wave_wake:{id}:2")]);

    resume(&daemon, &a).await;
    assert_accepted(&stop(&daemon, &a).await);
    assert_eq!(
        inbox(&daemon, &parent).len(),
        1,
        "the barrier never fires twice"
    );
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(&wake_text(&id)), 1);
    shutdown(daemon);
}

#[tokio::test]
async fn a_stopped_parent_holds_its_inbox_and_resume_delivers_exactly_once() {
    let (_dir, daemon) = seeded_with_pool("wave-park").await;
    let parent = wave_parent(&daemon).await;
    let (id, member) = sealed_wave(&daemon, &parent).await;
    assert_accepted(&stop(&daemon, &parent).await);
    assert_accepted(&stop(&daemon, &member).await);
    assert_eq!(inbox(&daemon, &parent).len(), 1);
    assert!(
        continuations(&daemon, &parent, "pending").is_empty(),
        "held while stopped"
    );

    // Owner-recovery r1 #5: Resume settles the continued turn, so the wake is minted at Resume and never twice.
    resume(&daemon, &parent).await;
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);
    settle_turn(&daemon, &parent).await;
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);
    // Stop closes the undispatched wake Send; the entry stays and resume mints a successor.
    assert_accepted(&stop(&daemon, &parent).await);
    assert!(continuations(&daemon, &parent, "pending").is_empty());
    assert_eq!(inbox(&daemon, &parent).len(), 1);
    resume(&daemon, &parent).await;
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);

    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(&wake_text(&id)), 1);
    assert!(inbox(&daemon, &parent).is_empty());
    assert_accepted(&stop(&daemon, &parent).await);
    resume(&daemon, &parent).await;
    settle_turn(&daemon, &parent).await;
    daemon.drain_agent_outbox(&rec).await.expect("drain again");
    assert_eq!(rec.delivered(&wake_text(&id)), 1, "never re-sent");
    shutdown(daemon);
}

#[tokio::test]
async fn two_waves_and_a_nudge_drain_in_one_turn() {
    let (_dir, daemon) = seeded_with_pool("wave-two-and-nudge").await;
    let parent = wave_parent(&daemon).await;
    let (w1, m1) = sealed_wave(&daemon, &parent).await;
    let (w2, m2) = sealed_wave(&daemon, &parent).await;
    assert_accepted(&stop(&daemon, &parent).await);
    assert_accepted(&stop(&daemon, &m1).await);
    assert_accepted(&stop(&daemon, &m2).await);
    let nudged = parent.clone();
    daemon
        .host(move |tx| {
            akort_daemon_mission::mission::waves::enqueue_system_wake(
                tx,
                &nudged,
                "stage_nudge:test",
                "Required stage checks are still unmet.".into(),
                None,
            )
        })
        .await
        .expect("host")
        .expect("nudge");
    assert_eq!(inbox(&daemon, &parent).len(), 3);

    // Owner-recovery r1 #5: Resume settles the continued turn and mints the wake itself.
    resume(&daemon, &parent).await;
    let rec = Recorder::default();
    let report = daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!((report.settled, rec.dispatches()), (1, 1), "one turn");
    for needle in [
        wake_text(&w1),
        wake_text(&w2),
        "stage checks are still unmet".into(),
    ] {
        assert_eq!(rec.delivered(&needle), 1, "{needle}");
    }
    assert!(inbox(&daemon, &parent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_user_send_and_a_wave_wake_claimed_together_are_both_delivered() {
    let (_dir, daemon) = seeded_with_pool("wave-user-send").await;
    let parent = wave_parent(&daemon).await;
    let (early, m1) = sealed_wave(&daemon, &parent).await;
    let (late, m2) = sealed_wave(&daemon, &parent).await;
    // A wake Send is pending, then an older owner Send row is claimed ahead of it.
    assert_accepted(&stop(&daemon, &m1).await);
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);
    queue_user_send(&daemon, &parent, "user says hello").await;
    assert_accepted(&stop(&daemon, &m2).await);

    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    // The owner's turn drains both wakes; the wake Send then has nothing to say.
    assert_eq!(rec.dispatches(), 1);
    assert_eq!(rec.delivered("user says hello"), 1);
    assert_eq!(rec.delivered(&wake_text(&early)), 1);
    assert_eq!(rec.delivered(&wake_text(&late)), 1);
    assert!(inbox(&daemon, &parent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_drained_wake_notice_records_the_turn_that_delivered_it() {
    let (_dir, daemon) = seeded_with_pool("wave-drain-turn").await;
    let parent = wave_parent(&daemon).await;
    let (_id, member) = sealed_wave(&daemon, &parent).await;
    assert_accepted(&stop(&daemon, &member).await);
    let notice = daemon.read(|s| {
        s.internal.agents[&parent].system_inbox[0]
            .transcript_id
            .clone()
    });
    let turn_of = |d: &AkortDaemon| transcript_item(d, &notice).expect("notice").turn_id;
    assert_eq!(turn_of(&daemon), "");
    daemon
        .drain_agent_outbox(&Recorder::default())
        .await
        .expect("drain");
    let turn = daemon.read(|s| s.internal.agents[&parent].turn_id.clone());
    assert!(!turn.is_empty());
    assert_eq!(turn_of(&daemon), turn);
    shutdown(daemon);
}

#[tokio::test]
async fn an_answer_during_pause_continues_the_asker_on_resume() {
    let (_dir, daemon) = seeded_with_pool("answer-paused").await;
    let asker = spawn_ok(&daemon, ids::AGENT_COORDINATOR, None).await;
    let source = asker.clone();
    daemon
        .host(move |tx| {
            tx.put(v1::OwnerRequest {
                r#ref: Some(tx.make_ref("requests", "req-paused", 1)),
                source_id: source.clone(),
                blocking: true,
                body: Some(v1::owner_request::Body::Escalation(Default::default())),
                ..Default::default()
            });
            let mut agent = tx.get::<v1::Agent>(&source).cloned().expect("asker");
            agent.state = Some(v1::AgentState::NeedsYou as i32);
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("request");
    let revision = daemon.read(|s| {
        s.get::<v1::Mission>(ids::MISSION_LIVE)
            .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
            .expect("mission")
    });
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::PauseTreeRequest {
                    meta: meta(mission(ids::MISSION_LIVE), revision),
                },
            )
            .await
            .expect("pause"),
    );
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::AnswerRequestRequest {
                    meta: meta(local(), 1),
                    request_id: "req-paused".into(),
                    answer: Some(v1::RequestAnswer {
                        answer: Some(v1::request_answer::Answer::CustomRef(v1::Ref {
                            kind: "notes".into(),
                            id: "go-ahead".into(),
                            ..Default::default()
                        })),
                    }),
                },
            )
            .await
            .expect("answer"),
    );
    assert_eq!(inbox(&daemon, &asker), ["request_answer:req-paused"]);
    assert_eq!(continuations(&daemon, &asker, "pending").len(), 1);
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain paused");
    assert_eq!(rec.dispatches(), 0, "pause holds it like an owner Send");

    let revision = daemon.read(|s| {
        s.get::<v1::Mission>(ids::MISSION_LIVE)
            .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
            .expect("mission")
    });
    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::ResumeTreeRequest {
                    meta: meta(mission(ids::MISSION_LIVE), revision),
                },
            )
            .await
            .expect("resume tree"),
    );
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered("Your request req-paused was answered"), 1);
    shutdown(daemon);
}

#[tokio::test]
async fn a_wake_queued_mid_dispatch_is_delivered_next_turn() {
    let (_dir, daemon) = seeded_with_pool("wave-mid-dispatch").await;
    let parent = wave_parent(&daemon).await;
    let (w1, m1) = sealed_wave(&daemon, &parent).await;
    let (w2, m2) = sealed_wave(&daemon, &parent).await;
    let (w3, m3) = sealed_wave(&daemon, &parent).await;
    assert_accepted(&stop(&daemon, &m1).await);
    assert_accepted(&stop(&daemon, &m2).await);
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);

    let rec = Recorder::default();
    *rec.stop_during_dispatch.lock().expect("stop") = Some((daemon.clone(), m3));
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    // The claim drained w1 and w2; w3 landed mid-turn and waits for the next one.
    assert_eq!(inbox(&daemon, &parent), [format!("wave_wake:{w3}:2")]);
    assert_eq!(rec.dispatches(), 1);
    settle_turn(&daemon, &parent).await;
    daemon
        .drain_agent_outbox(&rec)
        .await
        .expect("drain next turn");
    for id in [&w1, &w2, &w3] {
        assert_eq!(rec.delivered(&wake_text(id)), 1, "{id}");
    }
    assert!(inbox(&daemon, &parent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn restart_delivers_a_wake_parked_for_a_done_parent() {
    let (_dir, daemon) = seeded_with_pool("wave-done-restart").await;
    let parent = wave_parent(&daemon).await;
    let (id, member) = sealed_wave(&daemon, &parent).await;
    let done = parent.clone();
    daemon
        .host(move |tx| {
            let mut agent = tx.get::<v1::Agent>(&done).cloned().expect("parent");
            agent.state = Some(v1::AgentState::Done as i32);
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("parent done");
    assert_accepted(&stop(&daemon, &member).await);
    assert!(
        continuations(&daemon, &parent, "pending").is_empty(),
        "held for a Done parent"
    );

    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(&parent), 0),
                    context_policy: Some(v1::ContextPolicy::Keep as i32),
                },
            )
            .await
            .expect("restart"),
    );
    let rec = Recorder::default();
    daemon
        .drain_agent_outbox(&rec)
        .await
        .expect("drain restart");
    assert_eq!(rec.dispatches(), 0, "restart carries no wake");
    settle_turn(&daemon, &parent).await;
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered(&wake_text(&id)), 1);
    assert!(inbox(&daemon, &parent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn require_excuse_sees_the_explicit_stop_it_is_evaluated_for() {
    let (_dir, daemon) = seeded_with_pool("wave-excuse").await;
    let parent = wave_parent(&daemon).await;
    let id = v7();
    let opened = daemon
        .submit(
            &owner(),
            v1::OpenWaveRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                wave_id: id.clone(),
                parent_id: parent.clone(),
                rule: Some(v1::WaveRule::All as i32),
                expected_count: Some(1),
                failure_policy: Some(v1::WaveFailurePolicy::RequireExcuse as i32),
            },
        )
        .await
        .expect("open");
    assert_accepted(&opened);
    let member = spawn_ok(&daemon, &parent, Some((&id, 1))).await;
    assert_accepted(&stop(&daemon, &member).await);
    let results = wave(&daemon, &id)
        .wake_receipt
        .and_then(|r| r.result)
        .expect("fired")
        .id;
    let body = daemon.read(|s| {
        String::from_utf8(
            s.get::<v1::Chunk>(&format!("{results}/0"))
                .expect("chunk")
                .data
                .clone(),
        )
        .expect("utf8")
    });
    assert!(body.contains("\"outcome\":\"unsatisfied\""), "{body}");
    shutdown(daemon);
}

#[tokio::test]
async fn turn_boundary_keeps_a_queued_wave_wake_dispatchable() {
    let (_dir, daemon) = seeded_with_pool("wave-turn-boundary").await;
    let parent = wave_parent(&daemon).await;
    let pin_agent = parent.clone();
    daemon
        .host(move |tx| {
            let generation =
                akort_daemon_authz::agent_tokens::next_pin_generation(tx, &pin_agent, 1)?;
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", &pin_agent, generation)),
                agent_id: pin_agent.clone(),
                generation,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("pin");
    let (id, member) = sealed_wave(&daemon, &parent).await;
    assert_accepted(&stop(&daemon, &member).await);
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);

    end_turn(&daemon, &parent).await.expect("turn boundary");
    assert_eq!(inbox(&daemon, &parent).len(), 1, "turn end keeps the inbox");
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    daemon
        .drain_agent_outbox(&rec)
        .await
        .expect("drain leftovers");
    assert_eq!(rec.delivered(&wake_text(&id)), 1);
    assert!(inbox(&daemon, &parent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn empty_or_zero_count_waves_never_seal_and_armed_waves_auto_seal() {
    let (_dir, daemon) = seeded_with_pool("wave-empty").await;
    let parent = wave_parent(&daemon).await;
    assert_rejected(
        &open_wave(&daemon, &v7(), &parent, Some(0)).await,
        v1::IssueCode::InvalidArgument,
    );
    let empty = v7();
    assert_accepted(&open_wave(&daemon, &empty, &parent, None).await);
    assert_rejected(
        &seal(&daemon, &empty, 1).await,
        v1::IssueCode::InvalidArgument,
    );
    assert!(!wave(&daemon, &empty).sealed);

    let armed = v7();
    assert_accepted(&open_wave(&daemon, &armed, &parent, Some(2)).await);
    spawn_ok(&daemon, &parent, Some((&armed, 1))).await;
    assert!(!wave(&daemon, &armed).sealed);
    spawn_ok(&daemon, &parent, Some((&armed, 1))).await;
    let sealed = wave(&daemon, &armed);
    assert!(sealed.sealed);
    assert_eq!((sealed.generation, sealed.required_count), (2, 2));
    assert_rejected(
        &spawn(&daemon, &parent, Some((&armed, 2))).await,
        v1::IssueCode::GateBlocked,
    );
    assert_eq!(
        daemon.read(|s| s.internal.wave_meta[&armed].member_count),
        2
    );
    shutdown(daemon);
}

#[tokio::test]
async fn failing_terminal_hook_rolls_back_the_state_change() {
    let (_dir, daemon) = seeded_with_pool("wave-rollback").await;
    let parent = wave_parent(&daemon).await;
    let id = v7();
    assert_accepted(&open_wave(&daemon, &id, &parent, None).await);
    let member = spawn_ok(&daemon, &parent, Some((&id, 1))).await;
    assert_accepted(&seal(&daemon, &id, 1).await);
    let gone = parent.clone();
    daemon
        .host(move |tx| {
            tx.remove::<v1::Agent>(&gone);
            Ok(())
        })
        .await
        .expect("host")
        .expect("drop parent row");

    assert_rejected(&stop(&daemon, &member).await, v1::IssueCode::NotFound);
    let state = daemon.read(|s| s.get::<v1::Agent>(&member).and_then(|a| a.state));
    assert_eq!(state, Some(v1::AgentState::Queued as i32));
    let after = wave(&daemon, &id);
    assert_eq!(after.finished_count, 0);
    assert!(after.wake_receipt.is_none());
    shutdown(daemon);
}

async fn agent_actor(daemon: &AkortDaemon, token: &str, agent: &str, role: &str) -> Actor {
    let pin_agent = agent.to_owned();
    let pin_generation = daemon
        .host(move |tx| {
            if let Some(pin) = tx.get::<v1::Pin>(&pin_agent) {
                return Ok(pin.generation);
            }
            let generation =
                akort_daemon_authz::agent_tokens::next_pin_generation(tx, &pin_agent, 1)?;
            let pin_ref = tx.make_ref("pins", &pin_agent, generation);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: pin_agent.clone(),
                generation,
                ..Default::default()
            });
            if let Some(mut row) = tx.get::<v1::Agent>(&pin_agent).cloned() {
                row.pin_ref = Some(pin_ref);
                tx.put(row);
            }
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("pin");
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(ids::MISSION_LIVE)
            .map_or(1, |m| m.owner_epoch)
    });
    let bearer = format!("akort-agent:{token}:a1b2c3d4e5f60718293a4b5c6d7e8f90");
    let digest = akort_daemon_kernel::identity::token_digest_hex(&bearer);
    let (token, agent, role) = (token.to_owned(), agent.to_owned(), role.to_owned());
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                    rusqlite::params![
                        token,
                        agent,
                        role,
                        ids::MISSION_LIVE,
                        owner_epoch as i64,
                        pin_generation as i64,
                        digest
                    ],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("token");
    daemon
        .authenticate_request(None, None, Some(&bearer), PeerTransport::UnixSocket)
        .await
        .expect("authenticate agent")
}

async fn set_watcher(
    daemon: &AkortDaemon,
    actor: &Actor,
    watcher_id: &str,
    action: v1::WatcherAction,
) -> Result<v1::Receipt, tonic::Status> {
    daemon
        .submit(
            actor,
            v1::SetWatcherRequest {
                meta: as_actor(
                    actor,
                    v1::Target {
                        mission_id: Some(ids::MISSION_LIVE.into()),
                        ..entity(watcher_id)
                    },
                ),
                rule_ref: None,
                action: Some(action as i32),
            },
        )
        .await
}

fn as_actor(actor: &Actor, target: v1::Target) -> Option<v1::CommandMeta> {
    let mut command = meta(target, 0);
    if let Some(m) = command.as_mut() {
        m.device_id = actor.device.clone();
    }
    command
}

fn now0() -> DateTime<Utc> {
    akort_daemon_runtime::fixture::at(11, 0)
}

fn runs(daemon: &AkortDaemon, watcher_id: &str) -> Vec<(String, String, String)> {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    let mut stmt = conn
        .prepare(
            "SELECT run_id, trigger_key, state FROM watcher_runs WHERE watcher_id = ?1 ORDER BY started_at, run_id",
        )
        .expect("prepare");
    stmt.query_map([watcher_id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .expect("query")
    .collect::<Result<_, _>>()
    .expect("rows")
}

/// Runs the watcher agent's continuation so the run's wake leaves its inbox with a started turn.
async fn deliver_watcher_wake(daemon: &AkortDaemon, run_id: &str) {
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered("state changed"), 1, "watcher wake delivered");
    assert!(!inbox(daemon, ids::AGENT_PR_WATCH).contains(&run_intent_key(run_id)));
}

async fn add_watcher(daemon: &AkortDaemon, watcher_id: &'static str, root: &'static str) {
    daemon
        .host(move |tx| {
            tx.put(v1::Watcher {
                r#ref: Some(tx.make_ref("watchers", watcher_id, 1)),
                rule_ref: Some(tx.make_ref("watch_rules", &format!("rule-{watcher_id}"), 1)),
                root_id: root.into(),
                enabled: true,
                last_run_at: None,
                generation: 1,
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("watcher");
}

#[tokio::test]
async fn independent_watchers_share_a_trigger_key_without_colliding() {
    let (_dir, daemon) = seeded("watchers-shared-key");
    add_watcher(&daemon, "watcher-b", ids::AGENT_CLIENT).await;
    for id in [ids::WATCHER_PRS, "watcher-b"] {
        set_watcher(&daemon, &owner(), id, v1::WatcherAction::Enable)
            .await
            .map(|r| assert_accepted(&r))
            .expect("enable");
    }
    run_due(&daemon, now0()).await.expect("run due");
    let a = runs(&daemon, ids::WATCHER_PRS);
    let b = runs(&daemon, "watcher-b");
    assert_eq!((a.len(), b.len()), (1, 1));
    assert_eq!(a[0].1, b[0].1, "same slot, same trigger key");
    assert_eq!((a[0].2.as_str(), b[0].2.as_str()), ("woken", "woken"));
    assert_eq!(
        inbox(&daemon, ids::AGENT_PR_WATCH),
        [run_intent_key(&a[0].0)]
    );
    assert_eq!(inbox(&daemon, ids::AGENT_CLIENT), [run_intent_key(&b[0].0)]);

    run_due(&daemon, now0()).await.expect("not due again");
    assert_eq!(runs(&daemon, ids::WATCHER_PRS).len(), 1);
    run_due(&daemon, now0() + Duration::minutes(31))
        .await
        .expect("quiet run");
    let quiet = runs(&daemon, ids::WATCHER_PRS);
    assert_eq!(quiet.len(), 2);
    assert_eq!(quiet[1].2, "quiet");
    shutdown(daemon);
}

#[tokio::test]
async fn disable_and_remove_fence_a_late_notify_as_stale_turn() {
    let (_dir, daemon) = seeded("watchers-fence");
    set_watcher(
        &daemon,
        &owner(),
        ids::WATCHER_PRS,
        v1::WatcherAction::Enable,
    )
    .await
    .map(|r| assert_accepted(&r))
    .expect("enable");
    run_due(&daemon, now0()).await.expect("run due");
    let trigger = runs(&daemon, ids::WATCHER_PRS)[0].1.clone();
    let watcher = agent_actor(&daemon, "tok-watch", ids::AGENT_PR_WATCH, "watcher").await;
    let notify = |generation: u64, key: &str| v1::NotifyWatcherParentRequest {
        meta: as_actor(&watcher, mission(ids::MISSION_LIVE)),
        watcher_id: ids::WATCHER_PRS.into(),
        watcher_generation: generation,
        trigger_key: trigger.clone(),
        notification_idempotency_key: key.into(),
        result_ref: None,
    };

    let first = daemon
        .submit(&watcher, notify(1, "n-1"))
        .await
        .expect("notify");
    assert_accepted(&first);
    let replay = daemon
        .submit(&watcher, notify(1, "n-1"))
        .await
        .expect("replay");
    assert_eq!(replay.result, first.result);
    assert_rejected(
        &daemon
            .submit(&watcher, notify(1, "n-2"))
            .await
            .expect("other key"),
        v1::IssueCode::IdempotencyConflict,
    );
    let parent_wakes = inbox(&daemon, ids::AGENT_COORDINATOR)
        .into_iter()
        .filter(|key| key.starts_with("watcher_notify:"))
        .count();
    assert_eq!(parent_wakes, 1);

    set_watcher(
        &daemon,
        &owner(),
        ids::WATCHER_PRS,
        v1::WatcherAction::Disable,
    )
    .await
    .map(|r| assert_accepted(&r))
    .expect("disable");
    assert_rejected(
        &daemon
            .submit(&watcher, notify(1, "late"))
            .await
            .expect("late"),
        v1::IssueCode::StaleTurn,
    );

    set_watcher(
        &daemon,
        &owner(),
        ids::WATCHER_PRS,
        v1::WatcherAction::Remove,
    )
    .await
    .map(|r| assert_accepted(&r))
    .expect("remove");
    let tomb = daemon.read(|s| s.internal.removed_watcher_targets[ids::WATCHER_PRS].clone());
    assert_eq!(
        (tomb.generation, tomb.mission_id.as_str()),
        (3, ids::MISSION_LIVE)
    );
    assert_rejected(
        &daemon
            .submit(&watcher, notify(2, "after-remove"))
            .await
            .expect("tombstoned notify reaches decide"),
        v1::IssueCode::StaleTurn,
    );
    shutdown(daemon);
}

#[tokio::test]
async fn non_root_set_watcher_is_permission_denied() {
    let (_dir, daemon) = seeded("watchers-non-root");
    let lead = agent_actor(&daemon, "tok-lead", ids::AGENT_CLIENT, "lead").await;
    let denied = set_watcher(&daemon, &lead, ids::WATCHER_PRS, v1::WatcherAction::Disable)
        .await
        .expect_err("lead may not set watchers");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    shutdown(daemon);
}

#[tokio::test]
async fn stranded_claims_recover_from_the_outbox_outcome() {
    let (_dir, daemon) = seeded("watchers-stranded");
    set_watcher(
        &daemon,
        &owner(),
        ids::WATCHER_PRS,
        v1::WatcherAction::Enable,
    )
    .await
    .map(|r| assert_accepted(&r))
    .expect("enable");
    run_due(&daemon, now0()).await.expect("run due");
    let run_id = runs(&daemon, ids::WATCHER_PRS)[0].0.clone();
    daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "INSERT INTO watcher_runs (run_id, watcher_id, watcher_generation, trigger_key, state, started_at)
                     VALUES ('open-claim', 'watcher-prs', 1, 'slot:open', 'claimed', '2026-01-01T00:00:00Z')",
                    [],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("open claim");

    // Pending wake on a live agent: not stranded, even past the timeout.
    recover_stranded(&daemon, now0() + Duration::minutes(45))
        .await
        .expect("recover");
    let state = |d: &AkortDaemon, id: &str| {
        runs(d, ids::WATCHER_PRS)
            .into_iter()
            .find(|r| r.0 == id)
            .map(|r| r.2)
            .expect("run")
    };
    assert_eq!(state(&daemon, &run_id), "woken");
    assert_eq!(state(&daemon, "open-claim"), "expired");

    deliver_watcher_wake(&daemon, &run_id).await;
    recover_stranded(&daemon, now0() + Duration::minutes(10))
        .await
        .expect("within timeout");
    assert_eq!(state(&daemon, &run_id), "woken");
    let later = now0() + Duration::minutes(31);
    recover_stranded(&daemon, later).await.expect("recover");
    assert_eq!(state(&daemon, &run_id), "expired");

    run_due(&daemon, later).await.expect("re-run after expiry");
    let after = runs(&daemon, ids::WATCHER_PRS);
    assert_eq!(after.last().map(|r| r.2.as_str()), Some("woken"));
    shutdown(daemon);
}

#[tokio::test]
async fn the_seeded_watcher_has_a_cursor_and_runs() {
    let (_dir, daemon) = seeded("watchers-seeded-cursor");
    assert_eq!(count(&daemon, "SELECT COUNT(*) FROM watcher_cursors"), 1);
    run_due(&daemon, now0()).await.expect("run due");
    let claims = runs(&daemon, ids::WATCHER_PRS);
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].2, "woken");
    shutdown(daemon);
}

#[tokio::test]
async fn boot_pass_recovers_a_stranded_woken_claim_after_restart() {
    let dir = TestDir::new("watchers-boot");
    let daemon = open_seeded(&dir, clock());
    set_watcher(
        &daemon,
        &owner(),
        ids::WATCHER_PRS,
        v1::WatcherAction::Enable,
    )
    .await
    .map(|r| assert_accepted(&r))
    .expect("enable");
    run_due(&daemon, now0()).await.expect("run due");
    let run_id = runs(&daemon, ids::WATCHER_PRS)[0].0.clone();
    let wake_key: String = {
        let conn = rusqlite::Connection::open_with_flags(
            daemon.database_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open ledger");
        conn.query_row(
            "SELECT outcome FROM watcher_runs WHERE run_id = ?1",
            [&run_id],
            |row| row.get(0),
        )
        .expect("claim wake key")
    };
    assert_eq!(
        wake_key,
        run_intent_key(&run_id),
        "claim persists its wake key"
    );
    deliver_watcher_wake(&daemon, &run_id).await;
    shutdown(daemon);

    let later = Arc::new(akort_daemon_kernel::clock::ManualClock::new(
        now0() + Duration::minutes(45),
    ));
    let reopened = open_seeded(&dir, later);
    akort_daemon_supervisor::maintenance::boot_pass(
        &reopened,
        &akort_daemon_plan_engine::plan_engine::verify::VerifyConfig::default(),
    )
    .await
    .expect("boot pass");
    assert_eq!(runs(&reopened, ids::WATCHER_PRS)[0].2, "expired");
    shutdown(reopened);
}

#[tokio::test]
async fn an_answer_at_revision_zero_is_unconditional_but_answers_once() {
    let (_dir, daemon) = seeded_with_pool("answer-rev-zero").await;
    let asker = spawn_ok(&daemon, ids::AGENT_COORDINATOR, None).await;
    let source = asker.clone();
    daemon
        .host(move |tx| {
            tx.put(v1::OwnerRequest {
                r#ref: Some(tx.make_ref("requests", "req-zero", 1)),
                source_id: source,
                blocking: true,
                body: Some(v1::owner_request::Body::Escalation(Default::default())),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("request");
    let answer = || v1::AnswerRequestRequest {
        meta: meta(local(), 0),
        request_id: "req-zero".into(),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::CustomRef(v1::Ref {
                kind: "notes".into(),
                id: "ok".into(),
                ..Default::default()
            })),
        }),
    };
    assert_accepted(&daemon.submit(&owner(), answer()).await.expect("answer"));
    assert_rejected(
        &daemon
            .submit(&owner(), answer())
            .await
            .expect("second answer"),
        v1::IssueCode::RevisionConflict,
    );
    shutdown(daemon);
}

#[tokio::test]
async fn an_expired_watcher_run_withdraws_its_queued_wake() {
    let (_dir, daemon) = seeded("watchers-expire-withdraw");
    set_watcher(
        &daemon,
        &owner(),
        ids::WATCHER_PRS,
        v1::WatcherAction::Enable,
    )
    .await
    .map(|r| assert_accepted(&r))
    .expect("enable");
    run_due(&daemon, now0()).await.expect("run due");
    let run_id = runs(&daemon, ids::WATCHER_PRS)[0].0.clone();
    assert_accepted(&stop(&daemon, ids::AGENT_PR_WATCH).await);
    assert!(inbox(&daemon, ids::AGENT_PR_WATCH).contains(&run_intent_key(&run_id)));

    recover_stranded(&daemon, now0() + Duration::minutes(31))
        .await
        .expect("recover");
    assert_eq!(runs(&daemon, ids::WATCHER_PRS)[0].2, "expired");
    assert!(
        !inbox(&daemon, ids::AGENT_PR_WATCH).contains(&run_intent_key(&run_id)),
        "a stale watcher wake is never delivered after expiry"
    );
    shutdown(daemon);
}

/// How the scripted runtime answers one dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Ack,
    /// The claim survives (a lost ack); the next drain reconciles it.
    Transient,
    /// Proven never executed: the Send is retired as failed.
    NotExecuted,
}

/// A runtime that answers dispatches from a script (`Ack` once it runs out) and records what it was sent.
#[derive(Default)]
struct Scripted {
    script: std::sync::Mutex<std::collections::VecDeque<Answer>>,
    reconcile_not_executed: std::sync::atomic::AtomicBool,
    /// `(command_id, payload_text, answer)` per dispatch.
    sent: std::sync::Mutex<Vec<(String, String, Answer)>>,
    /// Stops this agent during the next dispatch.
    stop_during_dispatch: std::sync::Mutex<Option<(Arc<AkortDaemon>, String)>>,
    /// Disables then re-enables this watcher during the next dispatch.
    toggle_during_dispatch: std::sync::Mutex<Option<(Arc<AkortDaemon>, String)>>,
}

impl Scripted {
    fn answering(answers: &[Answer]) -> Self {
        let runner = Self::default();
        runner.script.lock().expect("script").extend(answers);
        runner
    }

    fn sent(&self) -> Vec<(String, String, Answer)> {
        self.sent.lock().expect("sent").clone()
    }
}

impl akort_daemon_mission::mission::AgentRunner for Scripted {
    fn dispatch(
        &self,
        intent: akort_daemon_mission::mission::AgentDispatch,
    ) -> akort_daemon_kernel::Io<
        '_,
        Result<
            akort_daemon_mission::mission::DispatchAck,
            akort_daemon_mission::mission::DispatchError,
        >,
    > {
        Box::pin(async move {
            use akort_daemon_mission::mission::DispatchError;
            let answer = self
                .script
                .lock()
                .expect("script")
                .pop_front()
                .unwrap_or(Answer::Ack);
            if let akort_daemon_mission::mission::AgentDispatchAction::Send { payload_text } =
                &intent.action
            {
                self.sent.lock().expect("sent").push((
                    intent.command_id.clone(),
                    payload_text.clone(),
                    answer,
                ));
            }
            let stop = self.stop_during_dispatch.lock().expect("stop").take();
            if let Some((daemon, agent)) = stop {
                assert_accepted(&stop_agent(&daemon, &agent).await);
            }
            let toggle = self.toggle_during_dispatch.lock().expect("toggle").take();
            if let Some((daemon, watcher)) = toggle {
                for action in [v1::WatcherAction::Disable, v1::WatcherAction::Enable] {
                    let receipt = set_watcher(&daemon, &owner(), &watcher, action).await;
                    assert_accepted(&receipt.expect("toggle"));
                }
            }
            match answer {
                Answer::Ack => Ok(akort_daemon_mission::mission::DispatchAck::new(format!(
                    "ack:{}",
                    intent.intent_key
                ))),
                Answer::Transient => Err(DispatchError::Transient("lost ack".into())),
                Answer::NotExecuted => Err(DispatchError::NotExecuted("not executed".into())),
            }
        })
    }

    fn reconcile(
        &self,
        _intent_key: &str,
    ) -> akort_daemon_kernel::Io<
        '_,
        Result<
            akort_daemon_mission::mission::ReconcileOutcome,
            akort_daemon_mission::mission::DispatchError,
        >,
    > {
        let not_executed = self
            .reconcile_not_executed
            .load(std::sync::atomic::Ordering::Relaxed);
        Box::pin(async move {
            Ok(match not_executed {
                true => akort_daemon_mission::mission::ReconcileOutcome::NotExecuted,
                false => {
                    akort_daemon_mission::mission::ReconcileOutcome::Uncertain("unknown".into())
                }
            })
        })
    }
}

/// Every Send outbox row targeting `agent`, in any state.
fn send_rows(daemon: &AkortDaemon, agent: &str) -> i64 {
    count(
        daemon,
        &format!("SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_id = '{agent}'"),
    )
}

async fn push_wake(daemon: &AkortDaemon, agent: &str, key: &str, text: &str) {
    let (agent, key, text) = (agent.to_owned(), key.to_owned(), text.to_owned());
    daemon
        .host(move |tx| {
            akort_daemon_mission::mission::waves::enqueue_system_wake(tx, &agent, &key, text, None)
        })
        .await
        .expect("host")
        .expect("push wake");
}

/// Pins `agent` and settles its current turn, so it is idle for a wake.
async fn idle_agent(daemon: &AkortDaemon) -> String {
    let agent = wave_parent(daemon).await;
    settle_turn(daemon, &agent).await;
    agent
}

#[tokio::test]
async fn an_owner_send_reconciled_not_executed_is_retried() {
    let (_dir, daemon) = seeded_with_pool("send-reconciled-not-executed").await;
    let agent = wave_parent(&daemon).await;
    queue_user_send(&daemon, &agent, "user says hello").await;
    let runner = Scripted::answering(&[Answer::Transient]);
    runner
        .reconcile_not_executed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    for _ in 0..3 {
        daemon.drain_agent_outbox(&runner).await.expect("drain");
    }
    let sent = runner.sent();
    assert_eq!(sent.len(), 2, "requeued and redispatched");
    assert!(sent.iter().all(|(_, text, _)| text == "user says hello"));
    assert_eq!(sent[1].2, Answer::Ack);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM outbox WHERE intent_key = 'user-send-1' AND state = 'done'"
        ),
        1
    );
    shutdown(daemon);
}

#[tokio::test]
async fn a_restart_staged_while_a_wake_is_pending_still_restarts() {
    let (_dir, daemon) = seeded_with_pool("wake-restart").await;
    let parent = idle_agent(&daemon).await;
    push_wake(&daemon, &parent, "nudge:restart", "Restart nudge.").await;
    assert_eq!(continuations(&daemon, &parent, "pending").len(), 1);

    assert_accepted(
        &daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(&parent), 0),
                    context_policy: Some(v1::ContextPolicy::Keep as i32),
                },
            )
            .await
            .expect("restart"),
    );
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(
        count(
            &daemon,
            &format!(
                "SELECT COUNT(*) FROM outbox WHERE kind = 'restart_agent' AND target_id = '{parent}' AND state = 'done'"
            )
        ),
        1,
        "the restart dispatched"
    );
    assert_eq!(
        daemon.read(|s| s.get::<v1::Agent>(&parent).and_then(|a| a.state)),
        Some(v1::AgentState::Running as i32)
    );
    shutdown(daemon);
}

#[tokio::test]
async fn duplicate_pushes_produce_one_send() {
    let (_dir, daemon) = seeded_with_pool("wake-dedupe").await;
    let agent = idle_agent(&daemon).await;
    let before = send_rows(&daemon, &agent);
    push_wake(&daemon, &agent, "nudge:a", "Body A.").await;
    push_wake(&daemon, &agent, "nudge:a", "Body A.").await;
    push_wake(&daemon, &agent, "nudge:b", "Body B.").await;
    assert_eq!(send_rows(&daemon, &agent) - before, 1);
    assert_eq!(inbox(&daemon, &agent), ["nudge:a", "nudge:b"]);

    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.dispatches(), 1);
    assert_eq!((rec.delivered("Body A."), rec.delivered("Body B.")), (1, 1));
    assert_eq!(
        rec.delivered(akort_daemon_mission::mission::waves::WAKE_TEXT),
        0
    );
    assert!(inbox(&daemon, &agent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_wake_survives_daemon_reopen() {
    let (dir, daemon) = seeded_with_pool("wake-reopen").await;
    let agent = idle_agent(&daemon).await;
    push_wake(&daemon, &agent, "nudge:durable", "Durable body.").await;
    shutdown(daemon);

    let reopened = open_seeded(&dir, clock());
    assert_eq!(inbox(&reopened, &agent), ["nudge:durable"]);
    assert_eq!(continuations(&reopened, &agent, "pending").len(), 1);
    let rec = Recorder::default();
    reopened.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered("Durable body."), 1);
    assert!(inbox(&reopened, &agent).is_empty());
    shutdown(reopened);
}

#[tokio::test]
async fn an_uncertain_wake_keeps_its_entries_until_a_later_turn_starts() {
    let (_dir, daemon) = seeded_with_pool("wake-uncertain").await;
    let agent = idle_agent(&daemon).await;
    push_wake(&daemon, &agent, "nudge:1", "First body.").await;
    // The runtime never acks; reconcile cannot prove an outcome and closes the Send as uncertain.
    let runner = Scripted::answering(&[Answer::Transient]);
    daemon.drain_agent_outbox(&runner).await.expect("drain");
    push_wake(&daemon, &agent, "nudge:2", "Second body.").await;
    assert_eq!(
        inbox(&daemon, &agent),
        ["nudge:1", "nudge:2"],
        "copied, not drained"
    );
    assert_eq!(
        continuations(&daemon, &agent, "claimed").len(),
        1,
        "no second wake in flight"
    );

    // Owner-recovery r3 fix 3: an uncertain Send stays held across drains until the Owner closes it.
    daemon.drain_agent_outbox(&runner).await.expect("reconcile");
    daemon.drain_agent_outbox(&runner).await.expect("held");
    assert_eq!(continuations(&daemon, &agent, "claimed").len(), 1);
    assert_eq!(runner.sent().len(), 1, "held, never redispatched");
    resume(&daemon, &agent).await;
    assert_eq!(continuations(&daemon, &agent, "done").len(), 1);
    assert_eq!(inbox(&daemon, &agent), ["nudge:1", "nudge:2"]);
    push_wake(&daemon, &agent, "nudge:3", "Third body.").await;
    daemon.drain_agent_outbox(&runner).await.expect("drain");
    let sent = runner.sent();
    assert_eq!(sent.len(), 2);
    for body in ["First body.", "Second body.", "Third body."] {
        assert!(sent[1].1.contains(body), "{body}");
    }
    assert!(inbox(&daemon, &agent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_wake_drained_by_an_earlier_turn_skips_its_send() {
    let (_dir, daemon) = seeded_with_pool("wake-empty-skip").await;
    let agent = idle_agent(&daemon).await;
    push_wake(&daemon, &agent, "nudge:skip", "Skip body.").await;
    let drained = agent.clone();
    daemon
        .host(move |tx| {
            tx.internal()
                .agents
                .get_mut(&drained)
                .expect("meta")
                .system_inbox
                .clear();
            Ok(())
        })
        .await
        .expect("host")
        .expect("drain elsewhere");
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.dispatches(), 0, "nothing to say");
    assert!(continuations(&daemon, &agent, "pending").is_empty());
    assert_eq!(continuations(&daemon, &agent, "done").len(), 1);
    shutdown(daemon);
}

#[tokio::test]
async fn disable_then_reenable_never_delivers_an_old_generation_wake() {
    let (_dir, daemon) = seeded("watcher-old-generation");
    let watcher = ids::WATCHER_PRS;
    let actor = owner();
    let toggle = |action| set_watcher(&daemon, &actor, watcher, action);
    assert_accepted(&toggle(v1::WatcherAction::Enable).await.expect("enable"));
    run_due(&daemon, now0()).await.expect("run due");
    let run_id = runs(&daemon, watcher)[0].0.clone();
    assert!(inbox(&daemon, ids::AGENT_PR_WATCH).contains(&run_intent_key(&run_id)));

    assert_accepted(&toggle(v1::WatcherAction::Disable).await.expect("disable"));
    assert_eq!(runs(&daemon, watcher)[0].2, "expired");
    assert!(!inbox(&daemon, ids::AGENT_PR_WATCH).contains(&run_intent_key(&run_id)));
    assert_accepted(&toggle(v1::WatcherAction::Enable).await.expect("re-enable"));
    // Drain fences by generation even if the old run wake were still queued.
    push_wake(
        &daemon,
        ids::AGENT_PR_WATCH,
        &run_intent_key(&run_id),
        "Watcher watcher-prs trigger stale (generation 1): state changed; stale.",
    )
    .await;
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered("generation 1): state changed"), 0);
    shutdown(daemon);
}

#[tokio::test]
async fn an_idle_worker_wakes_for_a_committed_wake() {
    let (_dir, daemon) = seeded_with_pool("wake-idle-worker").await;
    let agent = idle_agent(&daemon).await;
    let rec = Arc::new(Recorder::default());
    let worker = daemon
        .spawn_agent_outbox_worker(rec.clone())
        .expect("worker");
    let bound = std::time::Duration::from_secs(10);
    tokio::time::timeout(bound, daemon.outbox_worker_parked())
        .await
        .expect("the worker drained an empty outbox and parked on its armed notify");
    push_wake(&daemon, &agent, "nudge:idle", "Idle body.").await;
    tokio::time::timeout(bound, rec.dispatched.notified())
        .await
        .expect("only the commit notify can wake the parked worker");
    assert_eq!(rec.delivered("Idle body."), 1);
    worker.abort();
    let _ = worker.await;
    shutdown(daemon);
}

#[tokio::test]
async fn an_owner_message_with_the_placeholder_text_is_dispatched() {
    let (_dir, daemon) = seeded_with_pool("wake-placeholder-owner").await;
    let agent = wave_parent(&daemon).await;
    queue_user_send(&daemon, &agent, "[system wake]").await;
    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.dispatches(), 1);
    assert_eq!(rec.delivered("[system wake]"), 1);
    shutdown(daemon);
}

#[tokio::test]
async fn a_watcher_toggled_between_claim_and_dispatch_drops_its_old_wake() {
    let (_dir, daemon) = seeded("watcher-toggle-in-flight");
    let watcher = ids::WATCHER_PRS;
    let actor = owner();
    let toggle = |action| set_watcher(&daemon, &actor, watcher, action);
    assert_accepted(&toggle(v1::WatcherAction::Enable).await.expect("enable"));
    run_due(&daemon, now0()).await.expect("run due");
    let run_id = runs(&daemon, watcher)[0].0.clone();
    let runner = Scripted::answering(&[Answer::Transient]);
    runner
        .reconcile_not_executed
        .store(true, std::sync::atomic::Ordering::Relaxed);
    daemon.drain_agent_outbox(&runner).await.expect("claim");
    assert_eq!(runner.sent().len(), 1);

    assert_accepted(&toggle(v1::WatcherAction::Disable).await.expect("disable"));
    assert_accepted(&toggle(v1::WatcherAction::Enable).await.expect("re-enable"));
    push_wake(
        &daemon,
        ids::AGENT_PR_WATCH,
        &run_intent_key(&run_id),
        "Watcher watcher-prs trigger stale (generation 1): state changed; stale.",
    )
    .await;
    // Proven not executed: the requeued Send is re-claimed and re-copies only current wakes.
    for _ in 0..3 {
        daemon.drain_agent_outbox(&runner).await.expect("drain");
    }
    let stale = runner
        .sent()
        .iter()
        .skip(1)
        .filter(|(_, text, _)| text.contains("generation 1): state changed"))
        .count();
    assert_eq!(stale, 0);
    assert!(!inbox(&daemon, ids::AGENT_PR_WATCH).contains(&run_intent_key(&run_id)));
    shutdown(daemon);
}

/// A probe agent pinned at generation 1, mid-turn, with no wake pending.
async fn mid_turn_probe(daemon: &AkortDaemon) -> String {
    install_probe_policy(daemon).await;
    let spawned = daemon
        .submit(
            &owner(),
            v1::SpawnRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: ids::ROLE_PROBE.into(),
                stages_ref: Some(v1::Ref {
                    kind: "stages".into(),
                    id: "guided".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("spawn");
    assert_accepted(&spawned);
    let agent = spawned.result.expect("agent").id;
    let running = agent.clone();
    daemon
        .host(move |tx| {
            tx.internal()
                .agents
                .get_mut(&running)
                .expect("meta")
                .turn_settled = false;
            Ok(())
        })
        .await
        .expect("host")
        .expect("mid-turn");
    agent
}

/// Queues a next-turn route switch, then ends the turn so the boundary applies it (pin generation 2).
async fn switch_route_at_boundary(daemon: &AkortDaemon, agent: &str) {
    let queued = daemon
        .submit(
            &owner(),
            v1::SetAgentRouteRequest {
                meta: meta(entity(agent), 0),
                agent_id: agent.to_owned(),
                target_route: Some(v1::RouteTarget {
                    environment_id: ids::ENV_LOCAL.into(),
                    harness_key: ids::HARNESS_CODEX.into(),
                    model_key: ids::MODEL_GPT5.into(),
                    pool_key: ids::POOL_CODEX_ATLAS.into(),
                    effort_key: None,
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                }),
                context_policy: Some(v1::ContextPolicy::Keep as i32),
                apply_timing: Some(v1::RouteApplyTiming::NextTurn as i32),
                expected_generation: 1,
                target_account_key: Some(ids::ACCOUNT_CODEX_TEAM.into()),
            },
        )
        .await
        .expect("next-turn route");
    assert_eq!(queued.phase, Some(v1::ReceiptPhase::Accepted as i32));
    let switched = end_turn(daemon, agent)
        .await
        .expect("boundary")
        .expect("route applied");
    assert_eq!(switched.generation, 2);
}

#[tokio::test]
async fn a_wake_survives_a_next_turn_route_change() {
    let (_dir, daemon) = seeded("wake-route-change");
    let agent = mid_turn_probe(&daemon).await;
    push_wake(&daemon, &agent, "nudge:route", "Route body.").await;
    assert!(
        continuations(&daemon, &agent, "pending").is_empty(),
        "mid-turn"
    );
    switch_route_at_boundary(&daemon, &agent).await;

    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(rec.delivered("Route body."), 1);
    assert!(inbox(&daemon, &agent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_stage_nudge_raised_at_a_route_change_boundary_is_delivered() {
    let (_dir, daemon) = seeded("nudge-route-change");
    let agent = mid_turn_probe(&daemon).await;
    let owner_id = agent.clone();
    daemon
        .host(move |tx| {
            tx.put(v1::Stage {
                r#ref: Some(tx.make_ref("stages", "stage-route", 1)),
                owner: Some(tx.make_ref("agents", &owner_id, 1)),
                ordinal: 1,
                name: "stage-route".into(),
                ..Default::default()
            });
            tx.put(v1::StageCheck {
                r#ref: Some(tx.make_ref("stage_checks", "check-route", 1)),
                stage_id: "stage-route".into(),
                ordinal: 1,
                name: "check-route".into(),
                expected_kind: "artifact".into(),
                required: true,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed unmet check");
    switch_route_at_boundary(&daemon, &agent).await;

    let rec = Recorder::default();
    daemon.drain_agent_outbox(&rec).await.expect("drain");
    assert_eq!(
        rec.delivered("Required stage checks are still unmet in: stage-route"),
        1
    );
    assert!(inbox(&daemon, &agent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_released_wake_is_rearmed_after_its_backoff_without_a_new_push() {
    let (_dir, daemon) = seeded_with_pool("wake-rearm").await;
    let agent = idle_agent(&daemon).await;
    push_wake(&daemon, &agent, "nudge:retry", "Retry body.").await;
    let runner = Scripted::answering(&[Answer::NotExecuted]);
    for _ in 0..3 {
        daemon.drain_agent_outbox(&runner).await.expect("drain");
    }
    assert_eq!(runner.sent().len(), 1, "the failure path never re-enqueues");
    assert_eq!(
        inbox(&daemon, &agent),
        ["nudge:retry"],
        "released, not lost"
    );

    let t0 = akort_daemon_runtime::fixture::at(10, 50);
    let tick = |seconds| {
        akort_daemon_supervisor::watchers::rearm_released_wakes(
            &daemon,
            t0 + Duration::seconds(seconds),
        )
    };
    tick(29).await.expect("tick before backoff");
    daemon.drain_agent_outbox(&runner).await.expect("drain");
    assert_eq!(runner.sent().len(), 1, "backoff holds");
    tick(31).await.expect("tick after backoff");
    tick(31).await.expect("second tick re-arms nothing more");
    for _ in 0..3 {
        daemon.drain_agent_outbox(&runner).await.expect("drain");
    }
    let sent = runner.sent();
    assert_eq!(sent.len(), 2, "one re-armed attempt");
    assert_eq!(sent[1].2, Answer::Ack);
    assert!(sent[1].1.contains("Retry body."));
    assert_ne!(sent[0].0, sent[1].0, "the attempt is in the key");
    assert!(inbox(&daemon, &agent).is_empty());
    assert_eq!(
        daemon.read(|s| s.internal.agents[&agent].wake_retry_at_ms),
        None,
        "delivery clears the backoff"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn the_production_maintenance_tick_rearms_a_released_wake_once() {
    let (_dir, daemon) = seeded_with_pool("wake-rearm-tick").await;
    let agent = idle_agent(&daemon).await;
    push_wake(&daemon, &agent, "nudge:tick", "Tick body.").await;
    let runner = Scripted::answering(&[Answer::NotExecuted]);
    daemon.drain_agent_outbox(&runner).await.expect("drain");
    assert_eq!(inbox(&daemon, &agent), ["nudge:tick"]);

    let wake_sends = || {
        runner
            .sent()
            .into_iter()
            .filter(|(_, text, _)| text.contains("Tick body."))
            .count()
    };
    let verify = akort_daemon_plan_engine::plan_engine::verify::VerifyConfig::default();
    let t0 = akort_daemon_runtime::fixture::at(10, 50);
    let tick = |seconds| {
        akort_daemon_supervisor::maintenance::run_maintenance(
            &daemon,
            &verify,
            t0 + Duration::seconds(seconds),
        )
    };
    tick(29).await.expect("tick before backoff");
    daemon.drain_agent_outbox(&runner).await.expect("drain");
    assert_eq!(wake_sends(), 1, "backoff holds");
    tick(31).await.expect("tick after backoff");
    tick(31).await.expect("a second tick re-arms nothing more");
    for _ in 0..3 {
        daemon.drain_agent_outbox(&runner).await.expect("drain");
    }
    assert_eq!(wake_sends(), 2, "exactly one re-armed attempt");
    assert!(inbox(&daemon, &agent).is_empty());
    shutdown(daemon);
}

#[tokio::test]
async fn a_watcher_toggled_during_an_earlier_dispatch_in_the_batch_drops_its_wake() {
    let (_dir, daemon) = seeded("watcher-toggle-batch");
    let watcher = ids::WATCHER_PRS;
    assert_accepted(
        &set_watcher(&daemon, &owner(), watcher, v1::WatcherAction::Enable)
            .await
            .expect("enable"),
    );
    run_due(&daemon, now0()).await.expect("run due");
    assert_eq!(
        continuations(&daemon, ids::AGENT_PR_WATCH, "pending").len(),
        1
    );
    queue_user_send(&daemon, ids::AGENT_COORDINATOR, "earlier in the batch").await;

    let runner = Scripted::default();
    *runner.toggle_during_dispatch.lock().expect("toggle") =
        Some((daemon.clone(), watcher.to_owned()));
    daemon.drain_agent_outbox(&runner).await.expect("drain");
    let sent = runner.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].1, "earlier in the batch");
    assert!(
        continuations(&daemon, ids::AGENT_PR_WATCH, "done").len() == 1,
        "the wake Send was retired with nothing current to deliver"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn a_wake_held_behind_a_failed_owner_send_is_rearmed_by_maintenance() {
    let (_dir, daemon) = seeded_with_pool("wake-behind-owner-send").await;
    let agent = idle_agent(&daemon).await;
    queue_user_send(&daemon, &agent, "owner text").await;
    push_wake(&daemon, &agent, "nudge:held", "Held body.").await;
    assert!(
        continuations(&daemon, &agent, "pending").is_empty(),
        "the owner Send carries it"
    );
    assert!(daemon.read(|s| s.internal.agents[&agent].wake_retry_at_ms.is_some()));

    let runner = Scripted::answering(&[Answer::NotExecuted]);
    for _ in 0..3 {
        daemon.drain_agent_outbox(&runner).await.expect("drain");
    }
    let sent = runner.sent();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].1.contains("owner text") && sent[0].1.contains("Held body."));
    assert_eq!(
        inbox(&daemon, &agent),
        ["nudge:held"],
        "released with the failed Send"
    );

    let t0 = akort_daemon_runtime::fixture::at(10, 50);
    akort_daemon_supervisor::watchers::rearm_released_wakes(&daemon, t0 + Duration::seconds(31))
        .await
        .expect("maintenance tick");
    daemon.drain_agent_outbox(&runner).await.expect("drain");
    let sent = runner.sent();
    assert_eq!(sent.len(), 2, "delivered with no new push");
    assert_eq!(sent[1].2, Answer::Ack);
    assert!(sent[1].1.contains("Held body.") && !sent[1].1.contains("owner text"));
    assert!(inbox(&daemon, &agent).is_empty());
    shutdown(daemon);
}
