use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_daemon_containment::process::{Liveness, ProcessHost};
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::{SettlementBridge, TurnLedger};
use akort_daemon_kernel::outbox::OUTBOX_KIND_SEND;
use akort_daemon_kernel::session::{RuntimeClass, SessionKey};
use akort_daemon_kernel::state::DaemonState;
use akort_daemon_mission::mission::AgentOutboxPayload;
use akort_daemon_mission::mission::title::{TitleFuture, TitleGenerator};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1;
use akort_providers::pool::{FakeAdapter, LaunchSpec, TurnAttempt, TurnObserver, TurnOutcome};
use akort_providers::registry::RuntimeTable;
use common::{TestDir, assert_accepted, assert_rejected, clock, local, meta, mission, owner, rid};
use parking_lot::Mutex;
use tokio::sync::Notify;

struct AliveHost;
impl ProcessHost for AliveHost {
    fn inspect(&self, _: u32, _: &str) -> Liveness {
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

struct RecordingGatedGen {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    seen: Arc<Mutex<Vec<Vec<String>>>>,
    output: String,
}

impl TitleGenerator for RecordingGatedGen {
    fn generate(&self, prompts: Vec<String>) -> TitleFuture {
        let (entered, release, seen, output) = (
            Arc::clone(&self.entered),
            Arc::clone(&self.release),
            Arc::clone(&self.seen),
            self.output.clone(),
        );
        Box::pin(async move {
            seen.lock().push(prompts);
            entered.notify_one();
            release.notified().await;
            Some(output)
        })
    }
}

fn tgt(m: &str, t: &str, a: &str) -> v1::Target {
    v1::Target {
        mission_id: Some(m.into()),
        thread_id: Some(t.into()),
        entity_id: Some(a.into()),
        ..local()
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

fn claude_route(model: &str) -> v1::RouteTarget {
    v1::RouteTarget {
        environment_id: ids::ENV_LOCAL.into(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        model_key: model.into(),
        pool_key: ids::POOL_CLAUDE.into(),
        effort_key: None,
        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
    }
}

async fn mk_mission(d: &AkortDaemon, title: Option<&str>, goal: &str) -> (String, String, String) {
    let mut target = local();
    target.project_id = Some(ids::PROJECT_ATLAS.into());
    let req = v1::CreateMissionRequest {
        meta: meta(target, 0),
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
        (
            m.root_id.clone(),
            s.get::<v1::Agent>(&m.root_id).unwrap().thread_id.clone(),
        )
    });
    (mid, aid, tid)
}

async fn stage_bytes(d: &AkortDaemon, target: &v1::Target, bytes: &[u8]) -> v1::Ref {
    let staged = d
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(target.clone(), 0),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon_kernel::staging::digest(bytes),
                chunk: bytes.to_vec(),
                final_chunk: true,
            },
        )
        .await
        .expect("stage");
    assert_accepted(&staged);
    staged.result.expect("staged ref")
}

async fn send(
    d: &AkortDaemon,
    target: &v1::Target,
    text: &str,
    citations: Vec<v1::MessageCitation>,
    mode: Option<v1::SendDeliveryMode>,
    fresh: bool,
) -> Result<v1::Receipt, tonic::Status> {
    let msg_ref = stage_bytes(d, target, text.as_bytes()).await;
    d.submit(
        &owner(),
        v1::SendRequest {
            meta: meta(target.clone(), 0),
            message_ref: Some(msg_ref),
            citations,
            delivery_mode: mode.map(|m| m as i32),
            fresh_context: fresh,
            expected_turn_id: None,
            attachment_refs: Vec::new(),
        },
    )
    .await
}

async fn pin_claude(d: &AkortDaemon, aid: &str, model: &str) -> u64 {
    let (aid, model) = (aid.to_owned(), model.to_owned());
    d.host(move |tx| {
        tx.put(v1::Pin {
            r#ref: Some(tx.make_ref("pins", &aid, 1)),
            agent_id: aid,
            route: Some(claude_route(&model)),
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

fn rig(d: &Arc<AkortDaemon>) -> (Arc<Hibernator>, Arc<TurnLedger>, PoolRunner) {
    let ledger = Arc::new(TurnLedger::new(d.clone()));
    let bridge = Arc::new(SettlementBridge::new(ledger.clone()));
    let adapter = Arc::new(
        FakeAdapter::new(ids::HARNESS_CLAUDE, RuntimeClass::Multiplexed).with_observer(bridge),
    );
    let registry = RuntimeTable::empty().with(adapter);
    let hib = Arc::new(
        Hibernator::new(
            d.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock(),
            Arc::new(AliveHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(Specs)),
    );
    let runner = PoolRunner::new(d.clone(), &registry, hib.clone(), ledger.clone());
    (hib, ledger, runner)
}

async fn latest_send_text(d: &AkortDaemon, aid: &str) -> String {
    let aid = aid.to_owned();
    let bytes: Vec<u8> = d
        .host(move |tx| {
            let sql = "SELECT payload FROM outbox WHERE kind = ?1 AND target_id = ?2 ORDER BY created_cursor DESC LIMIT 1";
            Ok(tx
                .sql
                .query_row(sql, rusqlite::params![OUTBOX_KIND_SEND, aid], |r| r.get(0))
                .unwrap())
        })
        .await
        .unwrap()
        .unwrap();
    match serde_json::from_slice::<AgentOutboxPayload>(&bytes).unwrap() {
        AgentOutboxPayload::Send { payload_text, .. } => payload_text,
        other => panic!("expected Send, got {other:?}"),
    }
}

#[tokio::test]
async fn p1_2_p1_3_p1_4_idle_queue_unhold_strict_validation_and_steer_restore() {
    let dir = TestDir::new("ux-recheck-p1-234");
    let d = common::open_seeded(&dir, clock());

    let (m_idle, a_idle, t_idle) = mk_mission(&d, Some("Idle queue"), "").await;
    let tgt_idle = tgt(&m_idle, &t_idle, &a_idle);
    let q_idle = send(
        &d,
        &tgt_idle,
        "IDLE_QUEUE_PROMPT",
        vec![],
        Some(v1::SendDeliveryMode::Queue),
        false,
    )
    .await
    .unwrap();
    assert_accepted(&q_idle);
    let q_idle_id = q_idle.result.unwrap().id;
    assert!(d.read(|s| {
        s.get::<v1::QueueItem>(&q_idle_id)
            .unwrap()
            .claim_id
            .is_some()
    }));
    assert_eq!(latest_send_text(&d, &a_idle).await, "IDLE_QUEUE_PROMPT");

    let bad_non_staged = d
        .submit(
            &owner(),
            v1::SendRequest {
                meta: meta(tgt_idle.clone(), 0),
                message_ref: Some(v1::Ref {
                    kind: "message".into(),
                    id: "not-staged".into(),
                    revision: 1,
                    environment_id: ids::ENV_LOCAL.into(),
                }),
                citations: vec![],
                delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
                fresh_context: false,
                expected_turn_id: None,
                attachment_refs: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_rejected(&bad_non_staged, v1::IssueCode::InvalidArgument);

    let bad_utf8_ref = stage_bytes(&d, &tgt_idle, &[0xff, 0xfe, 0xfd]).await;
    let bad_utf8 = d
        .submit(
            &owner(),
            v1::SendRequest {
                meta: meta(tgt_idle.clone(), 0),
                message_ref: Some(bad_utf8_ref),
                citations: vec![],
                delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
                fresh_context: false,
                expected_turn_id: None,
                attachment_refs: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_rejected(&bad_utf8, v1::IssueCode::InvalidArgument);

    let (m_steer, a_steer, t_steer) = mk_mission(&d, Some("Steer restore"), "").await;
    let tgt_steer = tgt(&m_steer, &t_steer, &a_steer);
    pin_claude(&d, &a_steer, ids::MODEL_CLAUDE_OPUS).await;
    let (hib, ledger, runner) = rig(&d);
    assert_accepted(
        &send(&d, &tgt_steer, "Run 1", vec![], None, false)
            .await
            .unwrap(),
    );
    assert_eq!(
        d.drain_agent_outbox_gated(&runner, hib.clone())
            .await
            .unwrap()
            .settled,
        2,
        "the idle thread's promoted Send runs too"
    );
    assert_accepted(
        &send(
            &d,
            &tgt_steer,
            "STEER_DRAFT_BODY",
            vec![cite("sc-restore", "fn old()", "keep comment")],
            Some(v1::SendDeliveryMode::Steer),
            false,
        )
        .await
        .unwrap(),
    );
    let att = d
        .read(|s| s.internal.agents[&a_steer].active_attempt.clone())
        .unwrap();
    let attempt = TurnAttempt {
        intent_key: att.intent_key.clone(),
        turn_id: att.turn_id,
        turn_generation: att.turn_generation,
    };
    let ticket = ledger.ticket(&attempt.intent_key).unwrap();
    SettlementBridge::new(ledger)
        .on_turn_settled(&a_steer, &attempt, TurnOutcome::Completed)
        .await;
    ticket.wait().await;
    let _ = d.drain_agent_outbox_gated(&runner, hib).await;

    let restored = d
        .read(|s| {
            s.rows::<v1::QueueItem>()
                .values()
                .find(|q| q.thread_id == t_steer && q.held)
                .cloned()
        })
        .expect("restored held queue item");
    assert_eq!(restored.text_preview, "STEER_DRAFT_BODY");
    let restored_id = restored.r#ref.as_ref().unwrap().id.clone();
    let restored_rev = restored.r#ref.as_ref().unwrap().revision;
    let restored_meta = d
        .read(|s| s.internal.queued_send_meta.get(&restored_id).cloned())
        .unwrap();
    assert_eq!(restored_meta.citations.len(), 1);
    assert_eq!(restored_meta.citations[0].comment, "keep comment");

    let unhold_target = v1::Target {
        mission_id: Some(m_steer),
        thread_id: Some(t_steer),
        entity_id: Some(restored_id.clone()),
        ..local()
    };
    assert_accepted(
        &d.submit(
            &owner(),
            v1::EditQueueRequest {
                meta: meta(unhold_target, restored_rev),
                item_id: restored_id.clone(),
                edit: Some(v1::edit_queue_request::Edit::SetHeld(false)),
                before_id: None,
            },
        )
        .await
        .unwrap(),
    );
    assert!(d.read(|s| {
        s.get::<v1::QueueItem>(&restored_id)
            .unwrap()
            .claim_id
            .is_some()
    }));
    let promoted = latest_send_text(&d, &a_steer).await;
    assert!(promoted.contains("STEER_DRAFT_BODY") && promoted.contains("keep comment"));
}

#[tokio::test]
async fn p1_3_parked_flush_single_item_and_p1_4_unreadable_promotion_holds() {
    let dir = TestDir::new("ux-recheck-p1-3-parked");
    let d = common::open_seeded(&dir, clock());
    d.host(|tx| {
        tx.put(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", "policy-implementer", 1)),
            scope: Some(v1::fallback_policy::Scope::RoleKey("implementer".into())),
            primary: Some(claude_route("gpt-6.3-astra")),
            ..Default::default()
        });
        Ok(())
    })
    .await
    .unwrap()
    .unwrap();

    let spawn_rcpt = d
        .submit(
            &owner(),
            v1::SpawnRequest {
                meta: meta(mission(ids::MISSION_LIVE), 0),
                parent_id: ids::AGENT_COORDINATOR.into(),
                role_key: "implementer".into(),
                owned_files: vec!["src/f0.rs".into()],
                action: Some(v1::SpawnAction::Implement as i32),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_accepted(&spawn_rcpt);
    let child_id = spawn_rcpt.result.unwrap().id;
    let child_tid = d.read(|s| s.get::<v1::Agent>(&child_id).unwrap().thread_id.clone());
    let child_tgt = tgt(ids::MISSION_LIVE, &child_tid, &child_id);

    let q1 = send(
        &d,
        &child_tgt,
        "PARKED_FIRST",
        vec![cite("p1", "fn parked()", "only first")],
        Some(v1::SendDeliveryMode::Queue),
        false,
    )
    .await
    .unwrap();
    let q2 = send(
        &d,
        &child_tgt,
        "PARKED_SECOND_FRESH",
        vec![],
        Some(v1::SendDeliveryMode::Queue),
        true,
    )
    .await
    .unwrap();
    assert_accepted(&q1);
    assert_accepted(&q2);
    let (q1_id, q2_id) = (q1.result.unwrap().id, q2.result.unwrap().id);

    let (req_id, binding) = d.read(|s| {
        let req = s
            .rows::<v1::OwnerRequest>()
            .values()
            .find(|r| r.source_id == child_id && r.resolution.is_none())
            .expect("card");
        let Some(v1::owner_request::Body::ModelApproval(card)) = &req.body else {
            panic!("model approval")
        };
        (
            req.r#ref.as_ref().unwrap().id.clone(),
            card.binding.clone().unwrap(),
        )
    });
    assert_accepted(
        &d.submit(
            &owner(),
            v1::ApproveModelRequest {
                meta: meta(local(), 0),
                request_id: req_id,
                binding: Some(binding),
            },
        )
        .await
        .unwrap(),
    );

    let sent = latest_send_text(&d, &child_id).await;
    assert!(
        sent.contains("PARKED_FIRST")
            && sent.contains("only first")
            && !sent.contains("PARKED_SECOND_FRESH")
    );
    let items = d.transcript_rows(&child_tid).expect("rows");
    let (q1_item, q2_item, has_owner, has_clear) = d.read(|s| {
        let owner_ok = items.iter().any(|i| {
            matches!(&i.body, Some(v1::transcript_item::Body::Text(seg)) if seg.text == "PARKED_FIRST")
                && i.citations.len() == 1
        });
        let clear = items.iter().any(|i| {
            matches!(
                &i.body,
                Some(v1::transcript_item::Body::Marker(m))
                    if akort_chat_ux::is_context_cleared_marker(m)
            )
        });
        (
            s.get::<v1::QueueItem>(&q1_id).cloned().unwrap(),
            s.get::<v1::QueueItem>(&q2_id).cloned().unwrap(),
            owner_ok,
            clear,
        )
    });
    assert!(
        q1_item.claim_id.is_some()
            && q2_item.claim_id.is_none()
            && !q2_item.held
            && has_owner
            && !has_clear
    );

    let (m_bad, a_bad, t_bad) = mk_mission(&d, Some("Corrupt body"), "Active turn").await;
    common::start_goal_turn(&d, &a_bad).await;
    let q_bad = send(
        &d,
        &tgt(&m_bad, &t_bad, &a_bad),
        "WILL_CORRUPT",
        vec![],
        Some(v1::SendDeliveryMode::Queue),
        false,
    )
    .await
    .unwrap();
    assert_accepted(&q_bad);
    let q_bad_id = q_bad.result.unwrap().id;
    let batch_id = d.read(|s| {
        s.get::<v1::QueueItem>(&q_bad_id)
            .unwrap()
            .message_ref
            .as_ref()
            .unwrap()
            .id
            .clone()
    });
    d.host(move |tx| {
        tx.sql
            .execute("DELETE FROM staged_batches WHERE batch_id = ?1", [batch_id])
            .unwrap();
        Ok(())
    })
    .await
    .unwrap()
    .unwrap();
    let pin_gen = pin_claude(&d, &a_bad, ids::MODEL_CLAUDE_OPUS).await;
    let (tid_cur, tgen_cur) = d.read(|s| {
        (
            s.internal.agents[&a_bad].turn_id.clone(),
            s.internal.agents[&a_bad].turn_generation,
        )
    });
    d.settle_turn(&a_bad, &tid_cur, tgen_cur, pin_gen)
        .await
        .unwrap();
    let held_item = d.read(|s| s.get::<v1::QueueItem>(&q_bad_id).cloned().unwrap());
    let has_fail = d.transcript_rows(&t_bad).expect("rows").iter().any(|i| {
        matches!(
            &i.body,
            Some(v1::transcript_item::Body::Marker(m))
                if m.label.contains("queue_promote_failed:unreadable_body")
        )
    });
    assert!(held_item.held && held_item.claim_id.is_none() && has_fail);
}

#[tokio::test]
async fn p1_7_concurrent_auto_title_and_regenerate_respect_reservation_and_rename() {
    let dir = TestDir::new("ux-recheck-p1-7");
    let (entered, release, seen) = (
        Arc::new(Notify::new()),
        Arc::new(Notify::new()),
        Arc::new(Mutex::new(Vec::new())),
    );
    let generator = Arc::new(RecordingGatedGen {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        seen: Arc::clone(&seen),
        output: "First Prompt Title".into(),
    });
    let d = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_clock(clock())
            .with_atlas_seed()
            .with_title_generator(generator),
    )
    .unwrap();

    let (mid, aid, tid) = mk_mission(&d, Some("New thread"), "").await;
    let target = tgt(&mid, &tid, &aid);
    assert_accepted(
        &send(&d, &target, "First prompt wins", vec![], None, false)
            .await
            .unwrap(),
    );
    assert_accepted(
        &send(
            &d,
            &target,
            "Second prompt ignored",
            vec![],
            Some(v1::SendDeliveryMode::Queue),
            false,
        )
        .await
        .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("generator entered");
    assert!(d.read(|s| s.internal.missions[&mid].auto_title_reserved));
    release.notify_waiters();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let (title, reserved) = d.read(|s| {
            (
                s.get::<v1::Mission>(&mid).unwrap().title.clone(),
                s.internal.missions[&mid].auto_title_reserved,
            )
        });
        if title == "First Prompt Title" && !reserved {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(
        seen.lock().as_slice(),
        &[vec!["First prompt wins".to_owned()]]
    );

    let (d_regen, mid_regen) = (d.clone(), mid.clone());
    let regen_task = tokio::spawn(async move {
        d_regen
            .submit(
                &owner(),
                v1::RegenerateMissionTitleRequest {
                    meta: meta(mission(&mid_regen), 0),
                },
            )
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("regen entered");
    assert_accepted(
        &d.submit(
            &owner(),
            v1::RenameMissionRequest {
                meta: meta(mission(&mid), 0),
                title: "User Concurrent Rename".into(),
            },
        )
        .await
        .unwrap(),
    );
    release.notify_waiters();
    assert_rejected(&regen_task.await.unwrap(), v1::IssueCode::RevisionConflict);
    let m_final = d.read(|s| s.get::<v1::Mission>(&mid).cloned().unwrap());
    assert_eq!(m_final.title, "User Concurrent Rename");
    assert!(m_final.title_locked_by_user);
}
