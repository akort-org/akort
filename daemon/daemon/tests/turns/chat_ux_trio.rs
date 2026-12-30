use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_daemon_containment::process::{Liveness, ProcessHost};
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::{SettlementBridge, TurnLedger};
use akort_daemon_kernel::outbox::{OUTBOX_KIND_SEND, OUTBOX_KIND_STEER};
use akort_daemon_kernel::session::{MigratedThreadMeta, RuntimeClass, SessionKey};
use akort_daemon_kernel::state::DaemonState;
use akort_daemon_mission::harness::session_store as store;
use akort_daemon_mission::mission::title::{TitleFuture, TitleGenerator};
use akort_daemon_mission::mission::{AgentOutboxPayload, ENVELOPE_FRESH_CONTEXT};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1;
use akort_providers::pool::{
    FakeAdapter, FakeCall, LaunchSpec, TurnAttempt, TurnObserver, TurnOutcome,
};
use akort_providers::registry::RuntimeTable;
use common::{
    TestDir, assert_accepted, assert_rejected, clock, entity, local, meta, mission, owner, rid,
};
use tokio::sync::Notify;

fn target_of(m: &str, t: &str, a: &str) -> v1::Target {
    v1::Target {
        mission_id: Some(m.into()),
        thread_id: Some(t.into()),
        entity_id: Some(a.into()),
        ..local()
    }
}

async fn send(
    d: &AkortDaemon,
    tgt: &v1::Target,
    text: &str,
    citations: Vec<v1::MessageCitation>,
    mode: Option<v1::SendDeliveryMode>,
    fresh: bool,
) -> Result<v1::Receipt, tonic::Status> {
    let stage = v1::StageBatchRequest {
        meta: meta(tgt.clone(), 0),
        batch_id: rid(),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
        chunk: text.as_bytes().to_vec(),
        final_chunk: true,
    };
    let staged = d.submit(&owner(), stage).await.expect("stage");
    assert_accepted(&staged);
    let req = v1::SendRequest {
        meta: meta(tgt.clone(), 0),
        message_ref: staged.result,
        citations,
        delivery_mode: mode.map(|m| m as i32),
        fresh_context: fresh,
        expected_turn_id: None,
        attachment_refs: Vec::new(),
    };
    d.submit(&owner(), req).await
}

async fn rename(d: &AkortDaemon, mid: &str, rev: u64, title: &str) -> v1::Receipt {
    let req = v1::RenameMissionRequest {
        meta: meta(mission(mid), rev),
        title: title.into(),
    };
    d.submit(&owner(), req).await.expect("rename")
}

async fn clear(d: &AkortDaemon, tgt: &v1::Target) -> v1::Receipt {
    let req = v1::ClearContextRequest {
        meta: meta(tgt.clone(), 0),
    };
    d.submit(&owner(), req).await.expect("clear")
}

async fn mk_mission(d: &AkortDaemon, title: Option<&str>, goal: &str) -> (String, String, String) {
    let mut tgt = local();
    tgt.project_id = Some(ids::PROJECT_ATLAS.into());
    let req = v1::CreateMissionRequest {
        meta: meta(tgt, 0),
        goal: goal.into(),
        stages_ref: None,
        runtime_mode: Some(v1::RuntimeMode::ApprovalRequired as i32),
        interaction_mode: Some(v1::InteractionMode::Default as i32),
        worktree_policy: Some(v1::WorktreePolicy::SharedCheckout as i32),
        title: title.map(str::to_owned),
        initial_route: None,
        target_folders: Vec::new(),
    };
    let r = d.submit(&owner(), req).await.expect("create mission");
    assert_accepted(&r);
    let mid = r.result.expect("mission ref").id;
    let (aid, tid) = d.read(|s| {
        let m = s.get::<v1::Mission>(&mid).unwrap();
        let a = s.get::<v1::Agent>(&m.root_id).unwrap();
        (m.root_id.clone(), a.thread_id.clone())
    });
    (mid, aid, tid)
}

async fn pin_claude(d: &AkortDaemon, aid: &str) -> u64 {
    let aid = aid.to_owned();
    d.host(move |tx| {
        let route = v1::RouteTarget {
            environment_id: ids::ENV_LOCAL.into(),
            harness_key: ids::HARNESS_CLAUDE.into(),
            model_key: ids::MODEL_CLAUDE_OPUS.into(),
            pool_key: ids::POOL_CLAUDE.into(),
            effort_key: None,
            execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
        };
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", &aid, 1)),
            agent_id: aid,
            route: Some(route),
            account_key: ids::ACCOUNT_CLAUDE_TEAM.into(),
            generation: 1,
            ..Default::default()
        });
        Ok(1)
    })
    .await
    .unwrap()
    .unwrap()
}

async fn load_handle(d: &AkortDaemon, key: &SessionKey) -> store::SessionHandle {
    let key = key.clone();
    d.host(move |tx| Ok(store::load(tx.sql, &key).unwrap().unwrap()))
        .await
        .unwrap()
        .unwrap()
}

async fn latest_outbox(d: &AkortDaemon, kind: &str, aid: &str) -> Vec<u8> {
    let (kind, aid) = (kind.to_owned(), aid.to_owned());
    d.host(move |tx| {
        let sql = "SELECT payload FROM outbox WHERE kind = ?1 AND target_id = ?2 ORDER BY created_cursor DESC LIMIT 1";
        Ok(tx.sql.query_row(sql, rusqlite::params![kind, aid], |r| r.get(0)).unwrap())
    })
    .await
    .unwrap()
    .unwrap()
}

async fn latest_send_text(d: &AkortDaemon, aid: &str) -> String {
    let bytes = latest_outbox(d, OUTBOX_KIND_SEND, aid).await;
    match serde_json::from_slice::<AgentOutboxPayload>(&bytes).unwrap() {
        AgentOutboxPayload::Send { payload_text, .. } => payload_text,
        other => panic!("expected Send, got {other:?}"),
    }
}

fn cite(id: &str, quoted: &str, comment: &str) -> v1::MessageCitation {
    v1::MessageCitation {
        id: id.into(),
        source_item_id: "ti-assistant-1".into(),
        quoted_text: quoted.into(),
        comment: comment.into(),
        start_offset: 0,
        end_offset: quoted.len() as u32,
        prefix: String::new(),
        suffix: String::new(),
    }
}

struct GatedGen(Arc<Notify>, String);
impl TitleGenerator for GatedGen {
    fn generate(&self, _prompts: Vec<String>) -> TitleFuture {
        let (g, out) = (Arc::clone(&self.0), self.1.clone());
        Box::pin(async move {
            g.notified().await;
            Some(out)
        })
    }
}

struct AliveHost;
impl ProcessHost for AliveHost {
    fn inspect(&self, _pid: u32, _start: &str) -> Liveness {
        Liveness::Alive
    }
}

struct Specs;
impl LaunchSpecSource for Specs {
    fn launch_spec(&self, _: &DaemonState, _: &SessionKey) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec {
            cwd: std::env::temp_dir(),
            ..LaunchSpec::default()
        })
    }
}

#[tokio::test]
async fn citations_persist_clean_transcript_and_format_outbox_payload() {
    let dir = TestDir::new("ux-citations");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("Citations thread"), "").await;
    let tgt = target_of(&mid, &tid, &aid);

    let dup = vec![cite("c1", "fn a()", "r"), cite("c1", "fn b()", "")];
    let bad = send(&d, &tgt, "dup", dup, None, false).await;
    assert_eq!(bad.unwrap_err().code(), tonic::Code::InvalidArgument);

    let cites = vec![
        cite("c1", "let x: Vec<String> = vec![];", "Make this a BTreeSet"),
        cite("c2", "return Err(invalid())", ""),
    ];
    let r = send(&d, &tgt, "Apply this refactor.", cites.clone(), None, false)
        .await
        .unwrap();
    assert_accepted(&r);
    let id = r.result.unwrap().id;
    let item = common::transcript_item(&d, &id).unwrap();
    assert_eq!(item.citations, cites);
    let Some(v1::transcript_item::Body::Text(seg)) = item.body else {
        panic!("expected text");
    };
    assert_eq!(seg.text, "Apply this refactor.");
    assert!(!seg.text.contains("<assistant_citations>"));

    let payload = latest_send_text(&d, &aid).await;
    assert!(payload.contains("<assistant_citations>"));
    assert!(payload.contains("<quoted_text>let x: Vec&lt;String&gt; = vec![];</quoted_text>"));
    assert!(payload.contains("<owner_comment>Make this a BTreeSet</owner_comment>"));
    assert!(payload.contains("Apply this refactor."));
}

#[tokio::test]
async fn create_mission_rename_regenerate_and_async_auto_title_respect_user_lock() {
    let dir = TestDir::new("ux-titles");
    let gate = Arc::new(Notify::new());
    let generator = Arc::new(GatedGen(
        Arc::clone(&gate),
        "Fix SQLite WAL contention".into(),
    ));
    let cfg = DaemonConfig::new(dir.path())
        .with_clock(clock())
        .with_atlas_seed()
        .with_title_generator(generator);
    let d = AkortDaemon::open(cfg).unwrap();

    let (m_exp, _, _) = mk_mission(&d, Some("Custom Name"), "Fix tests").await;
    let exp = d.read(|s| s.get::<v1::Mission>(&m_exp).cloned().unwrap());
    assert_eq!(exp.title, "Custom Name");
    assert!(exp.title_locked_by_user && exp.last_title_regeneration_at_ms == 0);

    let (m_goal, _, _) = mk_mission(&d, None, "Please fix flaky auth middleware timeouts").await;
    let fg = d.read(|s| s.get::<v1::Mission>(&m_goal).cloned().unwrap());
    assert!(!fg.title_locked_by_user && fg.last_title_regeneration_at_ms > 0);
    assert!(fg.title.contains("Fix flaky auth middleware"));

    let (m_auto, a_auto, t_auto) = mk_mission(&d, Some("New thread"), "").await;
    let before = d.read(|s| s.get::<v1::Mission>(&m_auto).cloned().unwrap());
    assert_eq!(before.title, "New thread");
    assert!(!before.title_locked_by_user && before.last_title_regeneration_at_ms == 0);

    let auto_tgt = target_of(&m_auto, &t_auto, &a_auto);
    let fut = send(
        &d,
        &auto_tgt,
        "Please debug SQLite WAL lock",
        vec![],
        None,
        false,
    );
    let sent = tokio::time::timeout(Duration::from_secs(2), fut)
        .await
        .expect("send must not block")
        .unwrap();
    assert_accepted(&sent);
    assert_eq!(
        d.read(|s| s.get::<v1::Mission>(&m_auto).unwrap().title.clone()),
        "New thread"
    );

    gate.notify_one();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let m = d.read(|s| s.get::<v1::Mission>(&m_auto).cloned().unwrap());
        if m.title == "Fix SQLite WAL contention" {
            assert!(!m.title_locked_by_user && m.last_title_regeneration_at_ms > 0);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "auto-title timed out"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let rev = d.read(|s| {
        s.get::<v1::Mission>(&m_auto)
            .unwrap()
            .r#ref
            .as_ref()
            .unwrap()
            .revision
    });
    assert_rejected(
        &rename(&d, &m_auto, rev + 99, "Stale").await,
        v1::IssueCode::RevisionConflict,
    );
    assert_accepted(&rename(&d, &m_auto, rev, "  Manual Title  ").await);
    let locked = d.read(|s| s.get::<v1::Mission>(&m_auto).cloned().unwrap());
    assert_eq!(locked.title, "Manual Title");
    assert!(locked.title_locked_by_user);

    gate.notify_one();
    let regen_req = v1::RegenerateMissionTitleRequest {
        meta: meta(mission(&m_auto), 0),
    };
    assert_accepted(&d.submit(&owner(), regen_req).await.unwrap());
    let rm = d.read(|s| s.get::<v1::Mission>(&m_auto).cloned().unwrap());
    assert_eq!(rm.title, "Fix SQLite WAL contention");
    assert!(!rm.title_locked_by_user && rm.last_title_regeneration_at_ms > 0);

    // User rename racing with in-flight auto-title must never be overwritten.
    let (m_race, a_race, t_race) = mk_mission(&d, Some("New thread"), "").await;
    let rtgt = target_of(&m_race, &t_race, &a_race);
    assert_accepted(
        &send(&d, &rtgt, "Investigate memory spike", vec![], None, false)
            .await
            .unwrap(),
    );
    assert_accepted(&rename(&d, &m_race, 0, "Owner Wins").await);
    gate.notify_one();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let final_race = d.read(|s| s.get::<v1::Mission>(&m_race).cloned().unwrap());
    assert_eq!(final_race.title, "Owner Wins");
    assert!(final_race.title_locked_by_user);
}

#[tokio::test]
async fn delivery_modes_auto_queue_steer_restart_and_queue_promotion() {
    let dir = TestDir::new("ux-delivery");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("Delivery test"), "Initial running turn").await;
    common::start_goal_turn(&d, &aid).await;
    let tgt = target_of(&mid, &tid, &aid);

    let leg = send(&d, &tgt, "legacy", vec![], None, false).await.unwrap();
    assert_rejected(&leg, v1::IssueCode::GateBlocked);

    let steer_mode = Some(v1::SendDeliveryMode::Steer);
    let bad = send(&d, &tgt, "bad", vec![], steer_mode, true).await;
    assert_eq!(bad.unwrap_err().code(), tonic::Code::InvalidArgument);

    let sc = cite("sc1", "integration suite", "focus on unit tests first");
    let steered = send(
        &d,
        &tgt,
        "Pivot to unit tests",
        vec![sc.clone()],
        steer_mode,
        false,
    )
    .await
    .unwrap();
    assert_accepted(&steered);
    let sid = steered.result.unwrap().id;
    assert_eq!(
        common::transcript_item(&d, &sid).unwrap().citations,
        vec![sc]
    );
    let sbytes = latest_outbox(&d, OUTBOX_KIND_STEER, &aid).await;
    match serde_json::from_slice::<AgentOutboxPayload>(&sbytes).unwrap() {
        AgentOutboxPayload::Steer {
            method,
            payload_text,
            ..
        } => {
            assert_eq!(method, v1::SteerMethod::SendNow as i32);
            assert!(payload_text.contains("<assistant_citations>"));
            assert!(payload_text.contains("Pivot to unit tests"));
        }
        other => panic!("expected Steer, got {other:?}"),
    }

    let auto_mode = Some(v1::SendDeliveryMode::Auto);
    let qc = vec![cite("qc1", "old", "verify")];
    let aq = send(&d, &tgt, "Follow-up after turn", qc, auto_mode, false)
        .await
        .unwrap();
    assert_accepted(&aq);
    let qref = aq.result.unwrap();
    assert_eq!(qref.kind, "queue");
    assert!(d.read(|s| s.internal.queued_send_meta.contains_key(&qref.id)));

    let pin_gen = pin_claude(&d, &aid).await;
    let (turn_id, turn_gen) = d.read(|s| {
        let m = &s.internal.agents[&aid];
        (m.turn_id.clone(), m.turn_generation)
    });
    d.settle_turn(&aid, &turn_id, turn_gen, pin_gen)
        .await
        .unwrap();
    // Promoted QueueItem stays claimed (with metadata intact) until runtime ack.
    let claimed = d.read(|s| s.get::<v1::QueueItem>(&qref.id).cloned());
    assert!(claimed.as_ref().is_some_and(|q| q.claim_id.is_some()));
    assert!(d.read(|s| s.internal.queued_send_meta.contains_key(&qref.id)));
    let promoted = latest_send_text(&d, &aid).await;
    assert!(promoted.contains("<assistant_citations>") && promoted.contains("verify"));
    assert!(promoted.contains("Follow-up after turn"));

    let stop = v1::StopAgentRequest {
        meta: meta(entity(&aid), 0),
        turn_id: String::new(),
    };
    assert_accepted(&d.submit(&owner(), stop).await.unwrap());
    let restart_mode = Some(v1::SendDeliveryMode::Restart);
    assert_accepted(
        &send(&d, &tgt, "Restart after stop", vec![], restart_mode, false)
            .await
            .unwrap(),
    );
    let st = d.read(|s| s.get::<v1::Agent>(&aid).unwrap().state);
    assert_eq!(st, Some(v1::AgentState::Waiting as i32));
    assert_eq!(latest_send_text(&d, &aid).await, "Restart after stop");
    let idle_steer = send(&d, &tgt, "idle", vec![], steer_mode, false)
        .await
        .unwrap();
    assert_rejected(&idle_steer, v1::IssueCode::GateBlocked);
}

#[tokio::test]
async fn restart_active_with_fresh_context_stamps_marker_watermark_and_safe_restart() {
    let dir = TestDir::new("ux-restart-fresh");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("Restart fresh"), "Active work").await;
    common::start_goal_turn(&d, &aid).await;
    let tgt = target_of(&mid, &tid, &aid);

    let restart_mode = Some(v1::SendDeliveryMode::Restart);
    let c = vec![cite("rf1", "quoted line", "use fresh session")];
    let r = send(&d, &tgt, "Start completely fresh", c, restart_mode, true)
        .await
        .unwrap();
    assert_accepted(&r);
    let new_id = r.result.unwrap().id;
    let items = d.transcript_rows(&tid).expect("rows");
    let (pending, wm) = d.read(|s| {
        let m = &s.internal.agents[&aid];
        (m.pending_fresh_context, m.fresh_context_watermark)
    });
    // Fresh context clear is deferred until SafeRestart owns the next turn.
    assert!(!pending);
    assert_eq!(wm, None);
    let is_clear = |i: &&v1::TranscriptItem| matches!(&i.body, Some(v1::transcript_item::Body::Marker(m)) if akort_chat_ux::is_context_cleared_marker(m));
    assert!(items.iter().find(is_clear).is_none());
    assert!(
        items
            .iter()
            .any(|i| i.r#ref.as_ref().map(|r| r.id.as_str()) == Some(new_id.as_str()))
    );

    let bytes = latest_outbox(&d, OUTBOX_KIND_STEER, &aid).await;
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        json.get(ENVELOPE_FRESH_CONTEXT),
        Some(&serde_json::Value::Bool(true))
    );
    match serde_json::from_slice::<AgentOutboxPayload>(&bytes).unwrap() {
        AgentOutboxPayload::Steer {
            method,
            payload_text,
            ..
        } => {
            assert_eq!(method, v1::SteerMethod::SafeRestart as i32);
            assert!(payload_text.contains("<assistant_citations>"));
            assert!(payload_text.contains("Start completely fresh"));
        }
        other => panic!("expected SafeRestart, got {other:?}"),
    }
}

#[tokio::test]
async fn clear_context_retires_native_session_and_suppresses_migrated_replay() {
    let dir = TestDir::new("ux-clear-harness");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("Clear test"), "").await;
    let tgt = target_of(&mid, &tid, &aid);
    pin_claude(&d, &aid).await;

    let key = SessionKey {
        agent_id: aid.clone(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        provider_key: ids::HARNESS_CLAUDE.into(),
        account_key: ids::ACCOUNT_CLAUDE_TEAM.into(),
    };
    let ledger = Arc::new(TurnLedger::new(d.clone()));
    let bridge = Arc::new(SettlementBridge::new(ledger.clone()));
    let adapter = Arc::new(
        FakeAdapter::new(ids::HARNESS_CLAUDE, RuntimeClass::Multiplexed).with_observer(bridge),
    );
    let registry = RuntimeTable::empty().with(adapter.clone());
    let sampler = Arc::new(FakeSampler::new(10.0));
    let hib = Arc::new(
        Hibernator::new(d.clone(), sampler, clock(), Arc::new(AliveHost))
            .with_registry(&registry)
            .with_launch_specs(Arc::new(Specs)),
    );
    let runner = PoolRunner::new(d.clone(), &registry, hib.clone(), ledger.clone());

    assert_accepted(
        &send(&d, &tgt, "First before clear", vec![], None, false)
            .await
            .unwrap(),
    );
    assert_eq!(
        d.drain_agent_outbox_gated(&runner, hib.clone())
            .await
            .unwrap()
            .settled,
        1
    );
    let h1 = load_handle(&d, &key).await;
    let ext1 = h1.external_session_id.clone().unwrap();
    assert_eq!(h1.session_gen, 1);
    assert_rejected(&clear(&d, &tgt).await, v1::IssueCode::GateBlocked);

    let att1 = d
        .read(|s| s.internal.agents[&aid].active_attempt.clone())
        .unwrap();
    let t1 = TurnAttempt {
        intent_key: att1.intent_key,
        turn_id: att1.turn_id,
        turn_generation: att1.turn_generation,
    };
    let ticket = ledger.ticket(&t1.intent_key).unwrap();
    SettlementBridge::new(ledger.clone())
        .on_turn_settled(&aid, &t1, TurnOutcome::Completed)
        .await;
    ticket.wait().await;

    assert_accepted(&clear(&d, &tgt).await);
    assert_eq!(
        d.read(|s| s.get::<v1::Agent>(&aid).unwrap().state),
        Some(v1::AgentState::Waiting as i32)
    );
    assert!(d.read(|s| s.internal.agents[&aid].pending_fresh_context));

    assert_accepted(
        &send(&d, &tgt, "Fresh after clear", vec![], None, false)
            .await
            .unwrap(),
    );
    assert_eq!(
        d.drain_agent_outbox_gated(&runner, hib.clone())
            .await
            .unwrap()
            .settled,
        1
    );
    let h2 = load_handle(&d, &key).await;
    let ext2 = h2.external_session_id.clone().unwrap();
    assert_eq!(h2.session_gen, 2);
    assert_ne!(ext1, ext2);
    assert!(!d.read(|s| s.internal.agents[&aid].pending_fresh_context));
    assert!(
        adapter
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Terminate(id) if id == &ext1))
    );
    let delivered = adapter.delivered_turns();
    assert_eq!(delivered.len(), 2);
    assert!(delivered[1].replay.is_none() && delivered[1].text.contains("Fresh after clear"));

    // Migrated thread replay with last_delivered_ordinal == 0 must be suppressed by fresh watermark.
    let (mm, am, tm) = mk_mission(&d, Some("Migrated"), "Old import").await;
    common::start_goal_turn(&d, &am).await;
    let (turn, pin_generation) = d.active_turn(&am).unwrap();
    let generation = d.active_turn_generation(&am).unwrap();
    d.settle_turn(&am, &turn, generation, pin_generation)
        .await
        .unwrap();
    let mkey = SessionKey {
        agent_id: am.clone(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        provider_key: ids::HARNESS_CLAUDE.into(),
        account_key: ids::ACCOUNT_CLAUDE_TEAM.into(),
    };
    let mtgt = target_of(&mm, &tm, &am);
    d.host({
        let am = am.clone();
        move |tx| {
            let sql = "INSERT INTO session_handles (agent_id, harness_key, provider_key, account_key, state, launch_marker_state, last_delivered_ordinal) VALUES (?1, 'claude', 'claude', ?2, 'warm', 'running', 0)";
            tx.sql.execute(sql, rusqlite::params![am, ids::ACCOUNT_CLAUDE_TEAM]).unwrap();
            let mig = MigratedThreadMeta {
                source_flavor: "claude".into(),
                source_thread_id: "old-thread".into(),
                source_provider: Some("claude".into()),
                source_model: Some(ids::MODEL_CLAUDE_OPUS.into()),
                native_session_id: None,
                imported_through_ordinal: 1,
            };
            store::write_migrated_thread_meta(tx.sql, &am, &mig).unwrap();
            Ok(())
        }
    })
    .await
    .unwrap()
    .unwrap();
    assert_accepted(&clear(&d, &mtgt).await);
    let prepared = d
        .host(move |tx| {
            let att = TurnAttempt {
                intent_key: "send:post".into(),
                turn_id: "turn-post".into(),
                turn_generation: 2,
            };
            Ok(store::prepare_delivery(tx, &mkey, &att).unwrap())
        })
        .await
        .unwrap()
        .unwrap();
    assert!(prepared.replay.is_none() && !prepared.is_migration_continuation);
}
