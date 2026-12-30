//! Wake inbox × transcript handoff: a hibernated lead resumed through a handoff replay gets each wake exactly once, via its Send payload.

use std::sync::Arc;

use crate::common;
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::TurnLedger;
use akort_daemon_kernel::session::{
    HandleState, LaunchMarker, PoolError, Prepared, RuntimeClass, SessionBinding, SessionHandle,
    SessionKey, SessionLaunch,
};
use akort_daemon_mission::harness::session_store::{self as store, PreparedDelivery};
use akort_daemon_runtime::bound;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1;
use akort_providers::pool::{FakeAdapter, LaunchSpec, RuntimeAdapter, TurnAttempt, TurnRequest};
use akort_providers::registry::RuntimeTable;
use common::*;

struct Specs;

impl LaunchSpecSource for Specs {
    fn launch_spec(
        &self,
        _: &akort_daemon_kernel::state::DaemonState,
        _: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec::default())
    }
}

struct Rig {
    _dir: TestDir,
    daemon: Arc<AkortDaemon>,
    fake: Arc<FakeAdapter>,
    hibernator: Arc<Hibernator>,
    runner: PoolRunner,
    lead: String,
}

async fn put_empty_pool(daemon: &AkortDaemon) {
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
}

/// A lead whose warm Claude session is hibernated, so its next turn needs a native resume.
async fn rig(label: &str) -> Rig {
    let dir = TestDir::new(label);
    let daemon = open_seeded(&dir, clock());
    put_empty_pool(&daemon).await;
    let lead = spawn_ok(&daemon, ids::AGENT_COORDINATOR, None).await;
    let fake = Arc::new(FakeAdapter::new("claude", RuntimeClass::Multiplexed));
    let key = SessionKey {
        agent_id: lead.clone(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: "acct".into(),
    };
    let spec = LaunchSpec::default();
    let binding = SessionBinding::fresh(fake.prepare(&key, &spec).await.expect("prepare"));
    let launch = fake.spawn(&key, &spec, &binding).await.expect("spawn");
    let seeded = key.clone();
    bound::harness::write(&daemon, move |tx| {
        let mut agent = tx
            .get::<v1::Agent>(&seeded.agent_id)
            .cloned()
            .expect("lead");
        agent.state = Some(v1::AgentState::Waiting as i32);
        tx.put(agent);
        store::put_live_pin(tx, &seeded);
        // F520: the dispatch gate needs a complete route identity and a healthy account.
        let mut pin = tx.get::<v1::Pin>(&seeded.agent_id).cloned().expect("pin");
        if let Some(route) = pin.route.as_mut() {
            route.model_key = "claude-sonnet".into();
            route.pool_key = "claude-pool".into();
        }
        tx.put(pin);
        if tx.get::<v1::Account>(&seeded.account_key).is_none() {
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", &seeded.account_key, 1)),
                harness_key: seeded.harness_key.clone(),
                label: seeded.account_key.clone(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            akort_daemon_routing::routing::accounts::register_source(
                tx,
                &seeded.harness_key,
                &seeded.account_key,
                &seeded.account_key,
                0,
                akort_daemon_routing::routing::accounts::SourceBinding::OwnHome,
            )
            .expect("source");
        }
        store::put_handle(
            tx,
            &SessionHandle {
                key: seeded.clone(),
                external_session_id: Some(launch.external_session_id.clone()),
                state: HandleState::Warm,
                process_gen: 1,
                session_gen: binding.session_gen,
                resume_attempt_id: Some(binding.resume_attempt_id.clone()),
                launch_marker: LaunchMarker::Running,
                control_channel_uri: launch.control_channel_uri.clone(),
                process_group_token: None,
                session_bind_token: Some(launch.session_bind_token.clone()),
                last_delivered_ordinal: 0,
                last_activity_ms: 0,
                checkpoint_ref: None,
            },
        )
    })
    .await
    .expect("seed lead session");
    let registry = RuntimeTable::empty().with(fake.clone() as Arc<dyn RuntimeAdapter>);
    let hibernator = Arc::new(
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock(),
            Arc::new(akort_daemon_containment::process::ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(Specs)),
    );
    let runner = PoolRunner::new(
        daemon.clone(),
        &registry,
        hibernator.clone(),
        Arc::new(TurnLedger::new(daemon.clone())),
    );
    hibernator.hibernate(&key).await.expect("hibernate lead");
    // The native session cannot be resumed, so the gate's cold resume continues through a transcript handoff.
    fake.fail_next_launch(PoolError::ResumeUnsupported("no native resume".into()));
    Rig {
        _dir: dir,
        daemon,
        fake,
        hibernator,
        runner,
        lead,
    }
}

impl Rig {
    /// Drains the gated outbox until the runtime received a turn, letting gate-started resumes finish in between.
    async fn deliver(&self) -> TurnRequest {
        for _ in 0..8 {
            self.daemon
                .drain_agent_outbox_gated(&self.runner, self.hibernator.clone())
                .await
                .expect("drain");
            if let Some(turn) = self.fake.delivered_turns().into_iter().next() {
                return turn;
            }
            self.hibernator.join_resumes().await;
        }
        panic!(
            "no turn delivered; outbox: {:?}",
            outbox(&self.daemon, &self.lead)
        );
    }

    fn inbox_len(&self) -> usize {
        let lead = self.lead.clone();
        self.daemon.read(move |s| {
            s.internal
                .agents
                .get(&lead)
                .map_or(0, |m| m.system_inbox.len())
        })
    }
}

fn outbox(daemon: &AkortDaemon, agent: &str) -> Vec<(String, String)> {
    let conn = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open ledger");
    let mut stmt = conn
        .prepare(
            "SELECT intent_key, state FROM outbox WHERE target_id = ?1 ORDER BY created_cursor",
        )
        .expect("prepare");
    stmt.query_map([agent], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

/// How often `needle` reaches the runtime across the replayed transcript and the turn's own input.
fn deliveries(turn: &TurnRequest, needle: &str) -> usize {
    let replayed = turn
        .replay
        .iter()
        .flat_map(|replay| &replay.messages)
        .filter(|message| message.text.contains(needle))
        .count();
    replayed + turn.text.matches(needle).count()
}

async fn spawn_ok(daemon: &AkortDaemon, parent: &str, wave: Option<(&str, u64)>) -> String {
    let receipt = daemon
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
        .expect("spawn");
    assert_accepted(&receipt);
    receipt.result.expect("agent ref").id
}

#[tokio::test]
async fn a_wave_finished_while_hibernated_is_delivered_once_through_a_handoff_resume() {
    let rig = rig("hooks-replay-wave").await;
    let wave_id = uuid::Uuid::now_v7().to_string();
    assert_accepted(
        &rig.daemon
            .submit(
                &owner(),
                v1::OpenWaveRequest {
                    meta: meta(mission(ids::MISSION_LIVE), 0),
                    wave_id: wave_id.clone(),
                    parent_id: rig.lead.clone(),
                    rule: Some(v1::WaveRule::All as i32),
                    expected_count: None,
                    failure_policy: Some(v1::WaveFailurePolicy::WaitAllTerminal as i32),
                },
            )
            .await
            .expect("open wave"),
    );
    let member = spawn_ok(&rig.daemon, &rig.lead, Some((&wave_id, 1))).await;
    assert_accepted(
        &rig.daemon
            .submit(
                &owner(),
                v1::SealWaveRequest {
                    meta: meta(mission(ids::MISSION_LIVE), 0),
                    wave_id: wave_id.clone(),
                    expected_generation: 1,
                },
            )
            .await
            .expect("seal"),
    );
    assert_accepted(
        &rig.daemon
            .submit(
                &owner(),
                v1::StopAgentRequest {
                    meta: meta(entity(&member), 0),
                    turn_id: String::new(),
                },
            )
            .await
            .expect("stop member"),
    );
    assert_eq!(rig.inbox_len(), 1, "the barrier queued one wake");

    let turn = rig.deliver().await;
    assert!(
        turn.replay.is_some(),
        "the resume continued via a transcript handoff"
    );
    let results = format!("wave-results-{wave_id}-");
    assert_eq!(deliveries(&turn, &format!("Wave {wave_id} finished")), 1);
    assert_eq!(deliveries(&turn, &results), 1, "child results named once");
    assert_eq!(rig.fake.delivered_turns().len(), 1);
    assert_eq!(rig.inbox_len(), 0, "the delivered wake left the inbox");
    shutdown(rig.daemon);
}

#[tokio::test]
async fn an_attachment_free_wake_is_not_replayed_alongside_its_send() {
    let rig = rig("hooks-replay-nudge").await;
    let lead = rig.lead.clone();
    rig.daemon
        .host(move |tx| {
            akort_daemon_mission::mission::waves::enqueue_system_wake(
                tx,
                &lead,
                "stage_nudge:replay",
                "Required stage checks are still unmet.".into(),
                None,
            )
        })
        .await
        .expect("host")
        .expect("nudge");

    let turn = rig.deliver().await;
    assert!(
        turn.replay.is_some(),
        "the resume continued via a transcript handoff"
    );
    assert_eq!(deliveries(&turn, "stage checks are still unmet"), 1);
    assert_eq!(rig.inbox_len(), 0);
    shutdown(rig.daemon);
}

#[tokio::test]
async fn a_delivered_notice_replays_its_attachment_as_a_reference() {
    let rig = rig("hooks-replay-history").await;
    let lead = rig.lead.clone();
    rig.daemon
        .host(move |tx| {
            let thread_id = tx.get::<v1::Agent>(&lead).expect("lead").thread_id.clone();
            let ordinal = tx.transcripts().max_ordinal(&thread_id).expect("newest") + 1;
            let results = tx.make_ref("artifacts", "watch-results-old", 1);
            // A watcher report an earlier turn already carried, as `on_send_started` leaves it.
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", "notice-old", 1)),
                thread_id,
                turn_id: "turn-earlier".into(),
                ordinal,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    author_id: "system".into(),
                    text: "Watcher w-old reports. Result: artifacts watch-results-old.".into(),
                    continuation_ref: Some(results),
                    author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerSystem as i32),
                    author_label: Some("System".into()),
                })),
                ..Default::default()
            });
            akort_daemon_mission::mission::waves::enqueue_system_wake(
                tx,
                &lead,
                "stage_nudge:history",
                "Required stage checks are still unmet.".into(),
                None,
            )
        })
        .await
        .expect("host")
        .expect("seed");

    let turn = rig.deliver().await;
    let replay = turn.replay.as_ref().expect("handoff replay");
    let historical: Vec<_> = replay
        .messages
        .iter()
        .filter(|message| message.text.contains("watch-results-old"))
        .collect();
    assert_eq!(
        historical.len(),
        1,
        "history replays once, as its reference"
    );
    assert!(historical[0].text.starts_with("Watcher w-old reports."));
    assert_eq!(deliveries(&turn, "stage checks are still unmet"), 1);
    shutdown(rig.daemon);
}

/// A watcher report carrying a sealed staged result bound to `bound_to` for `purpose`, already delivered by an earlier session; a later handoff must replay it as text.
async fn assert_delivered_staged_notice_replays_as_text(
    label: &str,
    purpose: v1::StagePurpose,
    bound_to: Option<&str>,
) {
    let rig = rig(label).await;
    let lead = rig.lead.clone();
    let bound_to = bound_to.unwrap_or(&rig.lead).to_owned();
    rig.daemon
        .host(move |tx| {
            let thread_id = tx.get::<v1::Agent>(&lead).expect("lead").thread_id.clone();
            let target = v1::Target {
                environment_id: tx.env.to_owned(),
                thread_id: Some(thread_id),
                entity_id: Some(bound_to),
                ..Default::default()
            };
            let staged = akort_daemon_kernel::state::StagedBinding {
                principal_id: "watcher-run".into(),
                environment_id: tx.env.to_owned(),
                target_key: akort_daemon_kernel::staging::target_key(&target),
            };
            tx.internal()
                .staged_bindings
                .insert("watch-batch".into(), staged);
            let body = b"full watcher output";
            tx.sql
                .execute(
                    "INSERT INTO staged_batches (batch_id, purpose, digest, body, sealed_cursor, sealed_at_ms) VALUES ('watch-batch', ?1, ?2, ?3, 1, 1)",
                    rusqlite::params![
                        purpose as i32,
                        akort_daemon_kernel::staging::digest(body),
                        body.as_slice()
                    ],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            let result = tx.make_ref(akort_daemon_kernel::staging::STAGED_BATCH_KIND, "watch-batch", 1);
            akort_daemon_mission::mission::waves::enqueue_system_wake(
                tx,
                &lead,
                "watch:staged",
                "Watcher w-staged reports. Result: staged_batch watch-batch.".into(),
                Some(result),
            )?;
            // An earlier session's turn carried it, as `on_send_started` leaves it.
            let meta = tx.internal().agents.get_mut(&lead).expect("lead meta");
            let notice = meta.system_inbox.remove(0).transcript_id;
            let mut item = tx
                .transcripts()
                .get(&notice)
                .expect("rows")
                .expect("notice");
            item.turn_id = "turn-earlier".into();
            tx.put(item);
            akort_daemon_mission::mission::waves::enqueue_system_wake(
                tx,
                &lead,
                "stage_nudge:staged",
                "Required stage checks are still unmet.".into(),
                None,
            )
        })
        .await
        .expect("host")
        .expect("seed");

    let turn = rig.deliver().await;
    let replay = turn.replay.as_ref().expect("handoff replay");
    let notices: Vec<_> = replay
        .messages
        .iter()
        .filter(|message| message.text.contains("Watcher w-staged reports."))
        .collect();
    assert_eq!(notices.len(), 1, "the notice replays once");
    assert!(
        !notices[0].text.contains("full watcher output"),
        "an attachment never replays as the notice body"
    );
    assert_eq!(deliveries(&turn, "stage checks are still unmet"), 1);
    shutdown(rig.daemon);
}

#[tokio::test]
async fn a_delivered_notice_with_a_watcher_owned_staged_result_replays_as_text() {
    assert_delivered_staged_notice_replays_as_text(
        "hooks-replay-staged-watcher",
        v1::StagePurpose::MessageBody,
        Some("watcher-w-staged"),
    )
    .await;
}

#[tokio::test]
async fn a_delivered_notice_with_a_staged_result_of_another_purpose_replays_as_text() {
    assert_delivered_staged_notice_replays_as_text(
        "hooks-replay-staged-purpose",
        v1::StagePurpose::ReviewVerdict,
        None,
    )
    .await;
}

/// An agent whose thread holds `items` owner texts at ordinals 1..=`items`, pinned on `acct` at a known generation.
struct Replayed {
    _dir: TestDir,
    daemon: Arc<AkortDaemon>,
    agent: String,
    thread_id: String,
    pin_generation: i64,
}

fn claude_key(agent: &str, account: &str) -> SessionKey {
    SessionKey {
        agent_id: agent.into(),
        harness_key: "claude".into(),
        provider_key: "anthropic".into(),
        account_key: account.into(),
    }
}

/// Items 5 and 9 belong to turns `turn-early` and `turn-in`.
async fn replayed(label: &str, items: u64) -> Replayed {
    let dir = TestDir::new(label);
    let daemon = open_seeded(&dir, clock());
    put_empty_pool(&daemon).await;
    let agent = spawn_ok(&daemon, ids::AGENT_COORDINATOR, None).await;
    let thread_id = format!("thread-{label}");
    let (pinned, thread) = (claude_key(&agent, "acct"), thread_id.clone());
    let pin_generation = bound::harness::write(&daemon, move |tx| {
        let mut row = tx
            .get::<v1::Agent>(&pinned.agent_id)
            .cloned()
            .expect("agent");
        row.thread_id = thread.clone();
        tx.put(row);
        store::put_live_pin(tx, &pinned);
        for ordinal in 1..=items {
            let turn_id = match ordinal {
                5 => "turn-early",
                9 => "turn-in",
                _ => "",
            };
            tx.put(v1::TranscriptItem {
                r#ref: Some(tx.make_ref("transcript", &format!("{thread}-{ordinal}"), 1)),
                thread_id: thread.clone(),
                turn_id: turn_id.into(),
                ordinal,
                body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                    text: format!("msg-{ordinal}"),
                    ..Default::default()
                })),
                ..Default::default()
            });
        }
        Ok(tx.get::<v1::Pin>(&pinned.agent_id).expect("pin").generation as i64)
    })
    .await
    .expect("seed thread");
    Replayed {
        _dir: dir,
        daemon,
        agent,
        thread_id,
        pin_generation,
    }
}

impl Replayed {
    fn prefix(&self, account: &str) -> String {
        akort_daemon_mission::handoff::packet_prefix(&claude_key(&self.agent, account))
    }

    async fn row(&self, account: &str, last_delivered: i64) {
        let key = claude_key(&self.agent, account);
        bound::harness::write(&self.daemon, move |tx| {
            store::put_handle(
                tx,
                &SessionHandle {
                    key,
                    external_session_id: Some("native".into()),
                    state: HandleState::Warm,
                    process_gen: 1,
                    session_gen: 1,
                    resume_attempt_id: None,
                    launch_marker: LaunchMarker::Running,
                    control_channel_uri: None,
                    process_group_token: None,
                    session_bind_token: Some("bind".into()),
                    last_delivered_ordinal: last_delivered,
                    last_activity_ms: 0,
                    checkpoint_ref: None,
                },
            )
        })
        .await
        .expect("row");
    }

    async fn packet(
        &self,
        id: String,
        to_generation: i64,
        (covered_from, covered_to): (i64, i64),
        artifact_ref: String,
    ) {
        let thread_id = self.thread_id.clone();
        bound::harness::write(&self.daemon, move |tx| {
            tx.sql.execute(
                "INSERT INTO handoff_packets (packet_id, thread_id, from_generation, to_generation, covered_from, covered_to, artifact_ref)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    id,
                    thread_id,
                    to_generation - 1,
                    to_generation,
                    covered_from,
                    covered_to,
                    artifact_ref
                ],
            )?;
            Ok(())
        })
        .await
        .expect("packet");
    }

    async fn transcript_packet(&self, account: &str, to_generation: i64, covered: (i64, i64)) {
        self.packet(
            format!("{}pin{to_generation}", self.prefix(account)),
            to_generation,
            covered,
            format!("transcript:{}", self.thread_id),
        )
        .await;
    }

    async fn prepare(&self, account: &str, turn_id: &str) -> PreparedDelivery {
        let key = claude_key(&self.agent, account);
        let attempt = TurnAttempt {
            intent_key: "i".into(),
            turn_id: turn_id.into(),
            turn_generation: 1,
        };
        bound::harness::write(&self.daemon, move |tx| {
            store::prepare_delivery(tx, &key, &attempt)
        })
        .await
        .expect("prepare")
    }

    /// `(generation of the selected packet, covered_from, covered_to)`.
    async fn replay(&self, account: &str, turn_id: &str) -> Option<(i64, i64, i64)> {
        let prefix = self.prefix(account);
        let replay = self.prepare(account, turn_id).await.replay?;
        let generation = replay
            .packet_id
            .strip_prefix(&format!("{prefix}pin"))
            .unwrap_or_else(|| panic!("unexpected packet {}", replay.packet_id))
            .parse()
            .expect("generation");
        Some((generation, replay.covered_from, replay.covered_to))
    }
}

#[tokio::test]
async fn replay_honors_packet_bounds() {
    let t = replayed("hooks-replay-bounds", 10).await;
    let pin = t.pin_generation;
    t.transcript_packet("acct", pin - 1, (1, 4)).await;
    t.transcript_packet("acct", pin, (1, 8)).await;
    t.transcript_packet("acct", pin + 1, (1, 10)).await;

    t.row("acct", 0).await;
    assert_eq!(
        t.replay("acct", "turn-in").await,
        Some((pin, 1, 8)),
        "a packet newer than the pin is never selected"
    );
    assert_eq!(
        t.replay("acct", "turn-none").await,
        Some((pin, 1, 8)),
        "the replay stops at the packet's own covered_to"
    );
    assert_eq!(
        t.replay("acct", "turn-early").await,
        Some((pin, 1, 4)),
        "the replay stops before the turn's input"
    );

    t.row("acct", 3).await;
    assert_eq!(t.replay("acct", "turn-in").await, Some((pin, 4, 8)));

    t.row("acct", 8).await;
    assert_eq!(
        t.replay("acct", "turn-in").await,
        None,
        "nothing past the delivered ordinal"
    );

    t.row("acct2", 3).await;
    t.transcript_packet("acct2", pin - 1, (1, 4)).await;
    t.transcript_packet("acct2", pin, (1, 3)).await;
    assert_eq!(
        t.replay("acct2", "turn-in").await,
        Some((pin - 1, 4, 4)),
        "a fully delivered newer packet falls back to the greatest older one that covers more"
    );
    shutdown(t.daemon);
}

#[tokio::test]
async fn owner_packets_ignored_by_replay() {
    let t = replayed("hooks-replay-owner", 10).await;
    let pin = t.pin_generation as u64;
    let owner_artifact =
        akort_daemon_mission::handoff::owner_artifact_id(&t.agent, pin, "restart:k1");
    for account in ["acct", "acct2", "acct3"] {
        t.row(account, 0).await;
        t.packet(
            format!("{}owner:k1", t.prefix(account)),
            pin as i64,
            (1, 10),
            owner_artifact.clone(),
        )
        .await;
    }

    t.transcript_packet("acct", pin as i64, (1, 6)).await;
    assert_eq!(
        t.replay("acct", "turn-in").await,
        Some((pin as i64, 1, 6)),
        "the owner packet covers more but is never selected"
    );

    assert!(
        t.prepare("acct2", "turn-in").await.replay.is_none(),
        "an owner packet alone selects nothing"
    );

    let compact = akort_daemon_mission::handoff::artifact_id(&t.agent, pin);
    let (chunk_id, text) = (format!("{compact}/0"), "compact packet text".to_owned());
    bound::harness::write(&t.daemon, move |tx| {
        tx.put(v1::Chunk {
            r#ref: Some(tx.make_ref("chunks", &chunk_id, 1)),
            ordinal: 0,
            digest: "digest".into(),
            data: text.into_bytes(),
        });
        Ok(())
    })
    .await
    .expect("chunk");
    t.packet(
        format!("{}pin{pin}", t.prefix("acct3")),
        pin as i64,
        (1, 7),
        compact,
    )
    .await;
    let replay = t.prepare("acct3", "turn-in").await.replay.expect("compact");
    assert!(
        replay
            .summary
            .as_deref()
            .is_some_and(|summary| summary.starts_with("compact packet text")),
        "{:?}",
        replay.summary
    );
    assert!(replay.messages.is_empty());
    assert_eq!((replay.covered_from, replay.covered_to), (1, 7));
    shutdown(t.daemon);
}

#[tokio::test]
async fn fresh_watermark_survives_reserve_and_retry() {
    let t = replayed("hooks-replay-fresh", 10).await;
    let key = claude_key(&t.agent, "acct");
    let seeded = key.clone();
    bound::harness::write(&t.daemon, move |tx| {
        store::put_handle(
            tx,
            &SessionHandle {
                key: seeded,
                external_session_id: None,
                state: HandleState::Closed,
                process_gen: 1,
                session_gen: 0,
                resume_attempt_id: None,
                launch_marker: LaunchMarker::Idle,
                control_channel_uri: None,
                process_group_token: None,
                session_bind_token: None,
                last_delivered_ordinal: 0,
                last_activity_ms: 0,
                checkpoint_ref: Some("fresh:7".into()),
            },
        )
    })
    .await
    .expect("closed target");

    let reserve = |key: SessionKey| {
        let daemon = t.daemon.clone();
        async move {
            let binding = SessionBinding::fresh(Prepared::default());
            bound::harness::write(&daemon, move |tx| {
                let turn = store::turn_fence(tx, &key.agent_id);
                store::reserve_fresh(tx, &key, &binding, turn)
            })
            .await
            .expect("reserve")
        }
    };
    let reserved = reserve(key.clone()).await;
    assert_eq!(reserved.checkpoint_ref.as_deref(), Some("fresh:7"));

    let (revert, fence) = (key.clone(), reserved.fence());
    let reverted = bound::harness::write(&t.daemon, move |tx| {
        store::revert_unstarted(tx, &revert, fence)
    })
    .await
    .expect("revert");
    assert_eq!(reverted.state, HandleState::Closed);
    assert_eq!(reverted.checkpoint_ref.as_deref(), Some("fresh:7"));

    let retried = reserve(key.clone()).await;
    assert_eq!(retried.checkpoint_ref.as_deref(), Some("fresh:7"));
    let (cancel, fence) = (key.clone(), retried.fence());
    let cancelled = bound::harness::write(&t.daemon, move |tx| {
        store::cancel_reservation(tx, &cancel, fence)
    })
    .await
    .expect("cancel");
    assert_eq!(cancelled.resume_attempt_id, None);
    assert_eq!(cancelled.checkpoint_ref.as_deref(), Some("fresh:7"));

    let reserved = reserve(key.clone()).await;
    let launch = SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "native-fresh".into(),
        control_channel_uri: None,
        session_bind_token: reserved.session_bind_token.clone().expect("bind token"),
        process_group_token: None,
    };
    let (launching, fence) = (key.clone(), reserved.fence());
    let turn = bound::harness::write(&t.daemon, move |tx| {
        let turn = store::turn_fence(tx, &launching.agent_id);
        match store::mark_spawning(tx, &launching, fence, turn, None)? {
            store::Spawn::Authorized(spawning) => Ok(spawning),
            store::Spawn::Cancelled(_, block) => panic!("cancelled: {block:?}"),
        }
    })
    .await
    .expect("spawning");
    let (recorded_key, recorded_launch, fence) = (key.clone(), launch.clone(), turn.fence());
    let recorded = bound::harness::write(&t.daemon, move |tx| {
        store::record_launch(tx, &recorded_key, fence, &recorded_launch)
    })
    .await
    .expect("record");
    assert_eq!(
        recorded.last_delivered_ordinal, 7,
        "launch seeds the watermark"
    );
    assert_eq!(
        recorded.checkpoint_ref.as_deref(),
        Some("fresh:7"),
        "only the launch commit consumes the ref"
    );

    let (committing, fence) = (key.clone(), recorded.fence());
    let warm = bound::harness::write(&t.daemon, move |tx| {
        store::commit_resumed(tx, &committing, fence, &launch, 1)
    })
    .await
    .expect("commit");
    assert_eq!(warm.state, HandleState::Warm);
    assert_eq!(warm.last_delivered_ordinal, 7);
    assert_eq!(warm.checkpoint_ref, None);
    shutdown(t.daemon);
}

#[tokio::test]
async fn session_gen_named_hibernation_packet_replays() {
    let t = replayed("hooks-replay-session-gen-hibernation", 10).await;
    let old_session_gen = t.pin_generation + 1;
    let id = format!("{}{old_session_gen}", t.prefix("acct"));
    t.packet(
        id.clone(),
        old_session_gen + 1,
        (1, 8),
        format!("transcript:{}", t.thread_id),
    )
    .await;
    t.row("acct", 0).await;
    let prepared = t.prepare("acct", "turn-in").await;
    assert_eq!(prepared.replay.map(|r| r.packet_id), Some(id));
    shutdown(t.daemon);
}

#[tokio::test]
async fn account_prefix_does_not_cross_packet_ownership() {
    let t = replayed("hooks-replay-account-prefix", 10).await;
    t.transcript_packet("acct", t.pin_generation - 1, (1, 3))
        .await;
    t.transcript_packet("acct:extra", t.pin_generation, (1, 8))
        .await;
    t.row("acct", 0).await;
    let prepared = t.prepare("acct", "turn-in").await;
    assert_eq!(
        prepared.replay.map(|r| r.packet_id),
        Some(format!("{}pin{}", t.prefix("acct"), t.pin_generation - 1))
    );
    shutdown(t.daemon);
}

#[tokio::test]
async fn held_fresh_retry_does_not_restore_discarded_history() {
    let t = replayed("hooks-replay-held-fresh", 10).await;
    let key = claude_key(&t.agent, "acct");
    t.row("acct", 0).await;
    let recovery_key = key.clone();
    let waiting = bound::harness::write(&t.daemon, move |tx| {
        let mut row = store::load(tx.sql, &recovery_key)?.expect("handle");
        row.state = HandleState::Closed;
        row.external_session_id = None;
        row.launch_marker = LaunchMarker::Idle;
        row.checkpoint_ref = Some("fresh:7".into());
        store::put_handle(tx, &row)?;
        let turn = store::turn_fence(tx, &recovery_key.agent_id);
        let binding = SessionBinding::fresh(Prepared::default());
        let reserved = store::reserve_fresh(tx, &recovery_key, &binding, turn)?;
        let store::Spawn::Authorized(spawning) =
            store::mark_spawning(tx, &recovery_key, reserved.fence(), turn, None)?
        else {
            panic!("fresh reservation was cancelled");
        };
        let held = store::hold_for_recovery(tx, &recovery_key, spawning.fence())?;
        let launch = SessionLaunch {
            external_session_id: "failed-native".into(),
            session_bind_token: held.session_bind_token.clone().expect("binding"),
            pid: None,
            start_identity: None,
            control_channel_uri: None,
            process_group_token: None,
        };
        assert!(store::record_held_launch(
            tx,
            &recovery_key,
            held.session_gen,
            held.resume_attempt_id.as_deref().expect("attempt"),
            &launch
        )?);
        store::release_with_handoff(tx, &recovery_key, held.fence())
    })
    .await
    .expect("release");
    bound::harness::write(&t.daemon, move |tx| {
        let turn = store::turn_fence(tx, &key.agent_id);
        let reserved = store::reserve_resume(tx, &key, waiting.fence(), true)?;
        let store::Spawn::Authorized(spawning) =
            store::mark_spawning(tx, &key, reserved.fence(), turn, None)?
        else {
            panic!("retry reservation was cancelled");
        };
        let launch = SessionLaunch {
            external_session_id: "recovered-native".into(),
            session_bind_token: spawning.session_bind_token.clone().expect("binding"),
            pid: None,
            start_identity: None,
            control_channel_uri: None,
            process_group_token: None,
        };
        store::record_launch(tx, &key, spawning.fence(), &launch)?;
        store::commit_resumed(tx, &key, spawning.fence(), &launch, 1)?;
        Ok(())
    })
    .await
    .expect("retry launch");
    let replay = t
        .prepare("acct", "turn-in")
        .await
        .replay
        .expect("handoff replay");
    assert!(
        replay.messages.iter().all(|m| m.ordinal > 7),
        "retry replayed discarded ordinals: {:?}",
        replay
            .messages
            .iter()
            .map(|m| m.ordinal)
            .collect::<Vec<_>>()
    );
    shutdown(t.daemon);
}

#[tokio::test]
async fn compact_text_honors_the_advertised_bounds() {
    let t = replayed("hooks-replay-compact-bounds", 10).await;
    let agent = t.agent.clone();
    let prepared = bound::harness::write(&t.daemon, move |tx| {
        let pin = tx.get::<v1::Pin>(&agent).cloned().expect("pin");
        let mut from = pin.clone();
        from.generation -= 1;
        from.account_key = "prior".into();
        akort_daemon_mission::handoff::commit(tx, Some(&from), &pin, v1::ContextPolicy::Compact)
            .expect("compact producer");
        let key = akort_daemon_mission::handoff::Route::of_pin(&pin).session_key(&agent);
        let mut row = store::load(tx.sql, &claude_key(&agent, "acct"))?.expect("handle");
        row.key = key.clone();
        row.last_delivered_ordinal = 3;
        store::put_handle(tx, &row)?;
        store::prepare_delivery(
            tx,
            &key,
            &TurnAttempt {
                intent_key: "review".into(),
                turn_id: "turn-early".into(),
                turn_generation: 1,
            },
        )
    });
    t.row("acct", 0).await;
    let replay = prepared.await.expect("prepare").replay.expect("replay");
    assert_eq!((replay.covered_from, replay.covered_to), (4, 4));
    let summary = replay.summary.expect("compact text");
    assert!(
        !summary.contains("msg-3") && !summary.contains("msg-5"),
        "compact text exceeded advertised bounds: {summary}"
    );
    shutdown(t.daemon);
}

#[tokio::test]
async fn boot_reconciles_a_held_session_after_stop_releases_its_pin() {
    let t = replayed("hooks-replay-unpinned-recovery", 10).await;
    t.row("acct", 0).await;
    let key = claude_key(&t.agent, "acct");
    let held_key = key.clone();
    bound::harness::write(&t.daemon, move |tx| {
        let row = store::load(tx.sql, &held_key)?.expect("handle");
        store::hold_for_recovery(tx, &held_key, row.fence())?;
        tx.remove::<v1::Pin>(&held_key.agent_id);
        Ok(())
    })
    .await
    .expect("hold then unpin");
    let fake = Arc::new(FakeAdapter::new("claude", RuntimeClass::InProcess));
    let registry = RuntimeTable::empty().with(fake as Arc<dyn RuntimeAdapter>);
    let hibernator = Hibernator::new(
        t.daemon.clone(),
        Arc::new(FakeSampler::new(10.0)),
        clock(),
        Arc::new(akort_daemon_containment::process::ProcfsHost),
    )
    .with_registry(&registry);
    let reconciled = hibernator
        .reconcile_on_boot()
        .await
        .expect("boot must reconcile unpinned handles");
    assert_eq!(reconciled.len(), 1);
    shutdown(t.daemon);
}

#[test]
fn retire_marker_parses_command_id_verbatim() {
    let key = claude_key("a", "acct");
    let intent =
        akort_daemon_mission::mission::restart_intent_key("a", "owner", "device", "ref@fresh:7");
    let row = SessionHandle {
        key,
        state: HandleState::Hibernating,
        launch_marker: LaunchMarker::Idle,
        external_session_id: Some("native".into()),
        process_gen: 2,
        session_gen: 1,
        resume_attempt_id: None,
        control_channel_uri: None,
        process_group_token: None,
        session_bind_token: None,
        last_delivered_ordinal: 0,
        last_activity_ms: 0,
        checkpoint_ref: Some(format!("retire:{intent}")),
    };
    assert_eq!(store::retiring_intent(&row), Some(intent));
}

#[tokio::test]
async fn held_fresh_floor_applies_to_whichever_packet_wins() {
    let t = replayed("hooks-replay-held-fresh-with-older-packet", 10).await;
    let key = claude_key(&t.agent, "acct");
    t.row("acct", 0).await;
    let pinned = key.clone();
    bound::harness::write(&t.daemon, move |tx| {
        for _ in 0..3 {
            store::put_live_pin(tx, &pinned);
        }
        Ok(())
    })
    .await
    .expect("set independent pin generation");
    t.transcript_packet("acct", t.pin_generation + 2, (1, 7))
        .await;
    let recovery_key = key.clone();
    let waiting = bound::harness::write(&t.daemon, move |tx| {
        let mut row = store::load(tx.sql, &recovery_key)?.expect("handle");
        row.state = HandleState::Closed;
        row.external_session_id = None;
        row.launch_marker = LaunchMarker::Idle;
        row.checkpoint_ref = Some("fresh:7".into());
        store::put_handle(tx, &row)?;
        let turn = store::turn_fence(tx, &recovery_key.agent_id);
        let binding = SessionBinding::fresh(Prepared::default());
        let reserved = store::reserve_fresh(tx, &recovery_key, &binding, turn)?;
        let store::Spawn::Authorized(spawning) =
            store::mark_spawning(tx, &recovery_key, reserved.fence(), turn, None)?
        else {
            panic!("fresh reservation was cancelled");
        };
        let held = store::hold_for_recovery(tx, &recovery_key, spawning.fence())?;
        let launch = SessionLaunch {
            external_session_id: "failed-native".into(),
            session_bind_token: held.session_bind_token.clone().expect("binding"),
            pid: None,
            start_identity: None,
            control_channel_uri: None,
            process_group_token: None,
        };
        assert!(store::record_held_launch(
            tx,
            &recovery_key,
            held.session_gen,
            held.resume_attempt_id.as_deref().expect("attempt"),
            &launch
        )?);
        store::release_with_handoff(tx, &recovery_key, held.fence())
    })
    .await
    .expect("release");
    bound::harness::write(&t.daemon, move |tx| {
        let turn = store::turn_fence(tx, &key.agent_id);
        let reserved = store::reserve_resume(tx, &key, waiting.fence(), true)?;
        let store::Spawn::Authorized(spawning) =
            store::mark_spawning(tx, &key, reserved.fence(), turn, None)?
        else {
            panic!("retry reservation was cancelled");
        };
        let launch = SessionLaunch {
            external_session_id: "recovered-native".into(),
            session_bind_token: spawning.session_bind_token.clone().expect("binding"),
            pid: None,
            start_identity: None,
            control_channel_uri: None,
            process_group_token: None,
        };
        store::record_launch(tx, &key, spawning.fence(), &launch)?;
        store::commit_resumed(tx, &key, spawning.fence(), &launch, 1)?;
        Ok(())
    })
    .await
    .expect("retry launch");
    let replay = t
        .prepare("acct", "turn-in")
        .await
        .replay
        .expect("handoff replay");
    assert!(
        replay.messages.iter().all(|m| m.ordinal > 7),
        "retry replayed discarded ordinals: {:?}",
        replay
            .messages
            .iter()
            .map(|m| m.ordinal)
            .collect::<Vec<_>>()
    );
    shutdown(t.daemon);
}

#[tokio::test]
async fn boot_reads_a_verified_native_checkpoint_with_a_pending_discard() {
    use akort_daemon_harness::hibernation::{CheckpointManifest, Reconciled, write_checkpoint};

    for carries_fresh in [false, true] {
        let t = replayed("hooks-replay-boot-checkpoint", 10).await;
        let key = claude_key(&t.agent, "acct");
        t.row("acct", 0).await;
        let hibernating_key = key.clone();
        let state_dir = t.daemon.state_dir().to_owned();
        bound::harness::write(&t.daemon, move |tx| {
            let mut row = store::load(tx.sql, &hibernating_key)?.expect("handle");
            if carries_fresh {
                row.checkpoint_ref = Some("fresh:7".into());
                store::put_handle(tx, &row)?;
            }
            let turn = store::turn_fence(tx, &hibernating_key.agent_id);
            let row = store::begin_hibernate(tx, &hibernating_key, row.fence(), turn)?;
            let manifest = CheckpointManifest::of(&row, turn, 0);
            let checkpoint = write_checkpoint(&state_dir, &manifest).expect("write checkpoint");
            let recorded =
                store::record_checkpoint(tx, &hibernating_key, row.fence(), &checkpoint)?;
            assert_eq!(
                recorded.checkpoint_ref.as_deref(),
                Some(
                    if carries_fresh {
                        format!("fresh:7|{checkpoint}")
                    } else {
                        checkpoint
                    }
                    .as_str()
                )
            );
            Ok(())
        })
        .await
        .expect("crash after checkpoint recorded");
        let fake = Arc::new(FakeAdapter::new("claude", RuntimeClass::InProcess));
        let registry = RuntimeTable::empty().with(fake as Arc<dyn RuntimeAdapter>);
        let hibernator = Hibernator::new(
            t.daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock(),
            Arc::new(akort_daemon_containment::process::ProcfsHost),
        )
        .with_registry(&registry);
        let reconciled = hibernator.reconcile_on_boot().await.expect("boot");
        assert_eq!(
            reconciled,
            vec![(key, Reconciled::Hibernated)],
            "watermark present = {carries_fresh}"
        );
        shutdown(t.daemon);
    }
}

#[tokio::test]
async fn pending_discard_floor_clips_whichever_packet_is_selected() {
    let t = replayed("hooks-replay-floor-clip", 10).await;
    let pin = t.pin_generation;
    t.transcript_packet("acct", pin, (1, 9)).await;
    let key = claude_key(&t.agent, "acct");
    t.row("acct", 0).await;
    bound::harness::write(&t.daemon, move |tx| {
        let mut row = store::load(tx.sql, &key)?.expect("handle");
        row.checkpoint_ref = Some("fresh:7|handoff:unused".into());
        store::put_handle(tx, &row)
    })
    .await
    .expect("pending discard");
    assert_eq!(
        t.replay("acct", "turn-in").await,
        Some((pin, 8, 8)),
        "route packets start after the discard floor, not at ordinal 1"
    );
    t.packet(
        format!("{}12", t.prefix("acct")),
        2,
        (1, 9),
        format!("transcript:{}", t.thread_id),
    )
    .await;
    let replay = t.prepare("acct", "turn-in").await.replay.expect("replay");
    assert!(replay.messages.iter().all(|m| m.ordinal > 7), "{replay:?}");
    shutdown(t.daemon);
}
