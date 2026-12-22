mod common;

use std::sync::Arc;

use akort_daemon::AkortDaemon;
use akort_daemon::fixture::ids;
use akort_daemon::harness::hibernation::Hibernator;
use akort_daemon::harness::memory::FakeSampler;
use akort_daemon::harness::pool::{
    AdapterRegistry, FakeAdapter, FakeCall, LaunchSpec, RuntimeClass, SessionKey, TurnAttempt,
    TurnObserver, TurnOutcome,
};
use akort_daemon::harness::runner::PoolRunner;
use akort_daemon::harness::session_store as store;
use akort_daemon::harness::settle::{SettlementBridge, TurnLedger};
use akort_daemon::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_daemon::process::{Liveness, ProcessHost};
use akort_daemon::state::DaemonState;
use akort_daemon::v1;
use common::{TestDir, assert_accepted, clock, entity, local, meta, owner, rid};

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

async fn send(
    d: &AkortDaemon,
    target: &v1::Target,
    text: &str,
    citations: Vec<v1::MessageCitation>,
    mode: Option<v1::SendDeliveryMode>,
    fresh: bool,
) -> Result<v1::Receipt, tonic::Status> {
    let staged = d
        .submit(
            &owner(),
            v1::StageBatchRequest {
                meta: meta(target.clone(), 0),
                batch_id: rid(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: akort_daemon::staging::digest(text.as_bytes()),
                chunk: text.as_bytes().to_vec(),
                final_chunk: true,
            },
        )
        .await
        .expect("stage");
    assert_accepted(&staged);
    d.submit(
        &owner(),
        v1::SendRequest {
            meta: meta(target.clone(), 0),
            message_ref: staged.result,
            citations,
            delivery_mode: mode.map(|m| m as i32),
            fresh_context: fresh,
            expected_turn_id: None,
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

fn rig(
    d: &Arc<AkortDaemon>,
) -> (
    Arc<FakeAdapter>,
    Arc<Hibernator>,
    Arc<TurnLedger>,
    PoolRunner,
) {
    let ledger = Arc::new(TurnLedger::new(d.clone()));
    let bridge = Arc::new(SettlementBridge::new(ledger.clone()));
    let adapter = Arc::new(
        FakeAdapter::new(ids::HARNESS_CLAUDE, RuntimeClass::Multiplexed).with_observer(bridge),
    );
    let registry = AdapterRegistry::empty().with(adapter.clone());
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
    (adapter, hib, ledger, runner)
}

async fn drain_one(d: &AkortDaemon, runner: &PoolRunner, hib: &Arc<Hibernator>) {
    assert_eq!(
        d.drain_agent_outbox_gated(runner, hib.clone())
            .await
            .unwrap()
            .settled,
        1
    );
}

async fn settle_active(d: &AkortDaemon, ledger: &Arc<TurnLedger>, aid: &str) {
    let att = d
        .read(|s| s.internal.agents[aid].active_attempt.clone())
        .expect("active attempt");
    let attempt = TurnAttempt {
        intent_key: att.intent_key.clone(),
        turn_id: att.turn_id,
        turn_generation: att.turn_generation,
    };
    let ticket = ledger.ticket(&attempt.intent_key).expect("ledger ticket");
    SettlementBridge::new(ledger.clone())
        .on_turn_settled(aid, &attempt, TurnOutcome::Completed)
        .await;
    ticket.wait().await;
}

#[tokio::test]
async fn p0_1_route_change_compact_and_keep_after_clear_never_replays_pre_clear_history() {
    let dir = TestDir::new("ux-recheck-p0-1");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("Clear route test"), "").await;
    let target = tgt(&mid, &tid, &aid);
    pin_claude(&d, &aid, ids::MODEL_CLAUDE_OPUS).await;
    let (adapter, hib, ledger, runner) = rig(&d);

    assert_accepted(
        &send(&d, &target, "SECRET_PRE_CLEAR_TOKEN", vec![], None, false)
            .await
            .unwrap(),
    );
    drain_one(&d, &runner, &hib).await;
    settle_active(&d, &ledger, &aid).await;
    assert_accepted(
        &d.submit(
            &owner(),
            v1::ClearContextRequest {
                meta: meta(target.clone(), 0),
            },
        )
        .await
        .unwrap(),
    );

    for (model, policy, expected_gen, expected_len) in [
        ("claude-sonnet-4", v1::ContextPolicy::Compact, 1, 2),
        (ids::MODEL_CLAUDE_OPUS, v1::ContextPolicy::Keep, 2, 3),
    ] {
        let sw = d
            .submit(
                &owner(),
                v1::SetAgentRouteRequest {
                    meta: meta(entity(&aid), 0),
                    agent_id: aid.clone(),
                    target_route: Some(claude_route(model)),
                    target_account_key: Some(ids::ACCOUNT_CLAUDE_TEAM.into()),
                    expected_generation: expected_gen,
                    context_policy: Some(policy as i32),
                    apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
                },
            )
            .await
            .unwrap();
        assert_accepted(&sw);
        drain_one(&d, &runner, &hib).await;
        let turns = adapter.delivered_turns();
        assert_eq!(turns.len(), expected_len);
        let turn = &turns[expected_len - 1];
        assert!(!turn.text.contains("SECRET_PRE_CLEAR_TOKEN"));
        if let Some(replay) = &turn.replay {
            assert!(
                replay
                    .summary
                    .as_deref()
                    .is_none_or(|s| !s.contains("SECRET_PRE_CLEAR_TOKEN"))
            );
            assert!(
                replay
                    .messages
                    .iter()
                    .all(|m| !m.text.contains("SECRET_PRE_CLEAR_TOKEN"))
            );
            assert!(replay.messages.is_empty() && replay.summary.is_none());
        }
        settle_active(&d, &ledger, &aid).await;
    }
}

#[tokio::test]
async fn p0_2_safe_restart_owns_next_turn_and_preserves_queued_followup() {
    let dir = TestDir::new("ux-recheck-p0-2");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("SafeRestart queue test"), "").await;
    let target = tgt(&mid, &tid, &aid);
    pin_claude(&d, &aid, ids::MODEL_CLAUDE_OPUS).await;
    let (adapter, hib, ledger, runner) = rig(&d);

    assert_accepted(
        &send(&d, &target, "Active turn 1", vec![], None, false)
            .await
            .unwrap(),
    );
    drain_one(&d, &runner, &hib).await;

    let queued = send(
        &d,
        &target,
        "QUEUED_FOLLOWUP_KEEP_ME",
        vec![cite("qf1", "prior code", "check invariant")],
        Some(v1::SendDeliveryMode::Queue),
        false,
    )
    .await
    .unwrap();
    assert_accepted(&queued);
    let qid = queued.result.unwrap().id;
    assert_accepted(
        &send(
            &d,
            &target,
            "SAFE_RESTART_BODY",
            vec![],
            Some(v1::SendDeliveryMode::Restart),
            false,
        )
        .await
        .unwrap(),
    );

    settle_active(&d, &ledger, &aid).await;
    assert!(d.read(|s| s.get::<v1::QueueItem>(&qid).unwrap().claim_id.is_none()));
    assert!(d.read(|s| s.internal.queued_send_meta.contains_key(&qid)));

    drain_one(&d, &runner, &hib).await;
    assert!(
        adapter.delivered_turns()[1]
            .text
            .contains("SAFE_RESTART_BODY")
    );

    settle_active(&d, &ledger, &aid).await;
    assert!(d.read(|s| s.get::<v1::QueueItem>(&qid).unwrap().claim_id.is_some()));

    drain_one(&d, &runner, &hib).await;
    let turns = adapter.delivered_turns();
    assert_eq!(turns.len(), 3);
    assert!(
        turns[2].text.contains("QUEUED_FOLLOWUP_KEEP_ME")
            && turns[2].text.contains("check invariant")
    );
    assert!(d.read(|s| s.get::<v1::QueueItem>(&qid).is_none()));
    assert!(d.read(|s| !s.internal.queued_send_meta.contains_key(&qid)));
}

#[tokio::test]
async fn p1_1_fresh_restart_defers_clear_until_ownership_and_places_divider_after_old_output() {
    let dir = TestDir::new("ux-recheck-p1-1");
    let d = common::open_seeded(&dir, clock());
    let (adapter, hib, ledger, runner) = rig(&d);

    let (m1, a1, t1) = mk_mission(&d, Some("Stale fresh restart"), "").await;
    let tgt1 = tgt(&m1, &t1, &a1);
    pin_claude(&d, &a1, ids::MODEL_CLAUDE_OPUS).await;
    assert_accepted(
        &send(&d, &tgt1, "Turn 1", vec![], None, false)
            .await
            .unwrap(),
    );
    drain_one(&d, &runner, &hib).await;
    assert_accepted(
        &send(
            &d,
            &tgt1,
            "Stale restart",
            vec![],
            Some(v1::SendDeliveryMode::Restart),
            true,
        )
        .await
        .unwrap(),
    );
    assert_accepted(
        &d.submit(
            &owner(),
            v1::StopAgentRequest {
                meta: meta(entity(&a1), 0),
                turn_id: String::new(),
            },
        )
        .await
        .unwrap(),
    );
    let _ = d.drain_agent_outbox_gated(&runner, hib.clone()).await;
    let (has_clear_1, pending_1) = d.read(|s| {
        let clear = s
            .rows::<v1::TranscriptItem>()
            .values()
            .filter(|i| i.thread_id == t1)
            .any(|i| {
                matches!(
                    &i.body,
                    Some(v1::transcript_item::Body::Marker(m))
                        if akort_proto::is_context_cleared_marker(m)
                )
            });
        (clear, s.internal.agents[&a1].pending_fresh_context)
    });
    assert!(!has_clear_1 && !pending_1);

    let (m2, a2, t2) = mk_mission(&d, Some("Accepted fresh restart"), "").await;
    let tgt2 = tgt(&m2, &t2, &a2);
    pin_claude(&d, &a2, ids::MODEL_CLAUDE_OPUS).await;
    assert_accepted(
        &send(&d, &tgt2, "Old turn", vec![], None, false)
            .await
            .unwrap(),
    );
    drain_one(&d, &runner, &hib).await;
    let key2 = SessionKey {
        agent_id: a2.clone(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        provider_key: ids::HARNESS_CLAUDE.into(),
        account_key: ids::ACCOUNT_CLAUDE_TEAM.into(),
    };
    let ext_before = d
        .host({
            let k = key2.clone();
            move |tx| {
                Ok(store::load(tx.sql, &k)
                    .unwrap()
                    .unwrap()
                    .external_session_id
                    .unwrap())
            }
        })
        .await
        .unwrap()
        .unwrap();

    let restart_rcpt = send(
        &d,
        &tgt2,
        "START_FRESH_NOW",
        vec![],
        Some(v1::SendDeliveryMode::Restart),
        true,
    )
    .await
    .unwrap();
    assert_accepted(&restart_rcpt);
    let restart_item_id = restart_rcpt.result.unwrap().id;
    let late_ord: u64 = d
        .host({
            let (t2, a2) = (t2.clone(), a2.clone());
            move |tx| {
                let ord = tx
                    .rows::<v1::TranscriptItem>()
                    .values()
                    .filter(|i| i.thread_id == t2)
                    .map(|i| i.ordinal)
                    .max()
                    .unwrap_or(0)
                    + 1;
                let id = tx.next_id("transcript");
                let turn_id = tx.internal_ref().agents[&a2].turn_id.clone();
                tx.put(v1::TranscriptItem {
                    r#ref: Some(tx.make_ref("transcript", &id, 1)),
                    thread_id: t2,
                    turn_id,
                    ordinal: ord,
                    body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
                        author_id: a2,
                        text: "LATE_OLD_TURN_OUTPUT".into(),
                        author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
                        author_label: Some("Agent".into()),
                        ..Default::default()
                    })),
                    ..Default::default()
                });
                Ok(ord)
            }
        })
        .await
        .unwrap()
        .unwrap();

    settle_active(&d, &ledger, &a2).await;
    drain_one(&d, &runner, &hib).await;
    let (marker_ord, restart_ord, wm, pending) = d.read(|s| {
        let items: Vec<_> = s
            .rows::<v1::TranscriptItem>()
            .values()
            .filter(|i| i.thread_id == t2)
            .cloned()
            .collect();
        let marker = items
            .iter()
            .find(|i| {
                matches!(
                    &i.body,
                    Some(v1::transcript_item::Body::Marker(m))
                        if akort_proto::is_context_cleared_marker(m)
                )
            })
            .expect("divider");
        let owner_item = items
            .iter()
            .find(|i| i.r#ref.as_ref().map(|r| r.id.as_str()) == Some(restart_item_id.as_str()))
            .expect("owner item");
        let m = &s.internal.agents[&a2];
        (
            marker.ordinal,
            owner_item.ordinal,
            m.fresh_context_watermark,
            m.pending_fresh_context,
        )
    });
    assert!(
        marker_ord > late_ord && restart_ord > marker_ord && wm == Some(marker_ord) && !pending
    );
    assert!(
        adapter
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::Terminate(id) if id == &ext_before))
    );
    let last_turn = adapter.delivered_turns().pop().unwrap();
    assert!(
        last_turn.replay.is_none()
            && last_turn.text.contains("START_FRESH_NOW")
            && !last_turn.text.contains("LATE_OLD_TURN_OUTPUT")
    );
}

#[tokio::test]
async fn p2_4_transcript_replay_preserves_citations() {
    let dir = TestDir::new("ux-recheck-p2-4");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("Replay citations"), "").await;
    let c = cite(
        "rc1",
        "fn important() -> bool",
        "preserve this quote in replay",
    );
    assert_accepted(
        &send(
            &d,
            &tgt(&mid, &tid, &aid),
            "Update the function.",
            vec![c],
            None,
            false,
        )
        .await
        .unwrap(),
    );
    let key = SessionKey {
        agent_id: aid,
        harness_key: ids::HARNESS_CLAUDE.into(),
        provider_key: ids::HARNESS_CLAUDE.into(),
        account_key: ids::ACCOUNT_CLAUDE_TEAM.into(),
    };
    let replayed = d
        .host(move |tx| Ok(store::transcript_replay(tx, &key, 1, 10).unwrap()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(replayed.len(), 1);
    assert!(replayed[0].text.contains("<assistant_citations>"));
    assert!(replayed[0].text.contains("fn important() -&gt; bool"));
    assert!(replayed[0].text.contains("preserve this quote in replay"));
    assert!(replayed[0].text.contains("Update the function."));
}

async fn stage(d: &AkortDaemon, target: &v1::Target, text: &str) -> Option<v1::Ref> {
    let request = v1::StageBatchRequest {
        meta: meta(target.clone(), 0),
        batch_id: rid(),
        purpose: Some(v1::StagePurpose::MessageBody as i32),
        ordinal: 0,
        digest: akort_daemon::staging::digest(text.as_bytes()),
        chunk: text.as_bytes().to_vec(),
        final_chunk: true,
    };
    let staged = d.submit(&owner(), request).await.expect("stage");
    assert_accepted(&staged);
    staged.result
}

/// A fresh Restart for `expected`, plain and through the attachments wrapper.
async fn restart_both_ways(
    d: &AkortDaemon,
    target: &v1::Target,
    expected: &str,
) -> [v1::Receipt; 2] {
    let send = v1::SendRequest {
        meta: meta(target.clone(), 0),
        message_ref: stage(d, target, "RESTART_BODY").await,
        delivery_mode: Some(v1::SendDeliveryMode::Restart as i32),
        fresh_context: true,
        expected_turn_id: Some(expected.to_owned()),
        ..Default::default()
    };
    let wrapped = v1::SendWithAttachmentsRequest {
        meta: meta(target.clone(), 0),
        send: Some(v1::SendRequest {
            meta: None,
            ..send.clone()
        }),
        attachment_refs: Vec::new(),
    };
    [
        d.submit(&owner(), send).await.expect("send"),
        d.submit(&owner(), wrapped).await.expect("wrapped send"),
    ]
}

fn turn_of(d: &AkortDaemon, aid: &str) -> String {
    d.read(|s| s.internal.agents[aid].turn_id.clone())
}

/// Everything a Restart could touch.
fn effects(d: &AkortDaemon, aid: &str, tid: &str) -> String {
    let outbox = common::count(d, "SELECT COUNT(*) FROM outbox");
    d.read(|s| {
        let items = s.rows::<v1::TranscriptItem>();
        let items = items.values().filter(|i| i.thread_id == tid).count();
        format!(
            "{outbox} {items} {} {:?} {:?} {:?}",
            s.rows::<v1::QueueItem>().len(),
            s.get::<v1::Agent>(aid),
            s.get::<v1::Pin>(aid),
            s.internal.agents[aid],
        )
    })
}

#[tokio::test]
async fn a_restart_for_another_turn_is_refused_before_it_does_anything() {
    let dir = TestDir::new("ux-expected-turn-stale");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("Expected turn"), "").await;
    let target = tgt(&mid, &tid, &aid);
    pin_claude(&d, &aid, ids::MODEL_CLAUDE_OPUS).await;
    let (adapter, hib, ledger, runner) = rig(&d);
    let refuse = async |expected: &str, when: &str| {
        let before = effects(&d, &aid, &tid);
        for receipt in restart_both_ways(&d, &target, expected).await {
            common::assert_rejected(&receipt, v1::IssueCode::StaleTurn);
        }
        assert_eq!(effects(&d, &aid, &tid), before, "{when}");
    };

    // The idle path would cancel this unsent message.
    let waiting = send(&d, &target, "NOT_YET_SENT", vec![], None, false).await;
    assert_accepted(&waiting.unwrap());
    refuse("turn-of-someone-else", "idle, with a message still to send").await;
    drain_one(&d, &runner, &hib).await;
    assert!(adapter.delivered_turns()[0].text.contains("NOT_YET_SENT"));

    let first = turn_of(&d, &aid);
    refuse("turn-of-someone-else", "running another turn").await;
    settle_active(&d, &ledger, &aid).await;
    let next = send(&d, &target, "TURN_TWO", vec![], None, false).await;
    assert_accepted(&next.unwrap());
    drain_one(&d, &runner, &hib).await;
    assert_ne!(turn_of(&d, &aid), first);
    refuse(&first, "running the next turn").await;
    settle_active(&d, &ledger, &aid).await;
    refuse(&first, "waiting after the next turn").await;

    let last = turn_of(&d, &aid);
    let stop = v1::StopAgentRequest {
        meta: meta(entity(&aid), 0),
        turn_id: String::new(),
    };
    assert_accepted(&d.submit(&owner(), stop).await.unwrap());
    refuse(&last, "stopped on that very turn").await;
    assert_eq!(adapter.delivered_turns().len(), 2);
}

#[tokio::test]
async fn a_restart_for_the_current_turn_or_without_one_still_runs() {
    let dir = TestDir::new("ux-expected-turn-current");
    let d = common::open_seeded(&dir, clock());
    for (ix, expects) in [true, false].into_iter().enumerate() {
        let (mid, aid, tid) = mk_mission(&d, Some("Expected turn"), "").await;
        let target = tgt(&mid, &tid, &aid);
        pin_claude(&d, &aid, ids::MODEL_CLAUDE_OPUS).await;
        let (adapter, hib, ledger, runner) = rig(&d);
        let first = send(&d, &target, "TURN_ONE", vec![], None, false).await;
        assert_accepted(&first.unwrap());
        drain_one(&d, &runner, &hib).await;

        let request = v1::SendRequest {
            meta: meta(target.clone(), 0),
            message_ref: stage(&d, &target, "RESTART_BODY").await,
            delivery_mode: Some(v1::SendDeliveryMode::Restart as i32),
            expected_turn_id: expects.then(|| turn_of(&d, &aid)),
            ..Default::default()
        };
        assert_accepted(&d.submit(&owner(), request).await.unwrap());
        settle_active(&d, &ledger, &aid).await;
        drain_one(&d, &runner, &hib).await;
        let turns = adapter.delivered_turns();
        assert_eq!(turns.len(), 2, "case {ix}");
        assert!(turns[1].text.contains("RESTART_BODY"));
    }

    let (mid, aid, tid) = mk_mission(&d, Some("Through the wrapper"), "").await;
    let target = tgt(&mid, &tid, &aid);
    pin_claude(&d, &aid, ids::MODEL_CLAUDE_OPUS).await;
    let (_, hib, _, runner) = rig(&d);
    let first = send(&d, &target, "TURN_ONE", vec![], None, false).await;
    assert_accepted(&first.unwrap());
    drain_one(&d, &runner, &hib).await;
    let turn = turn_of(&d, &aid);
    let [_, wrapped] = restart_both_ways(&d, &target, &turn).await;
    assert_accepted(&wrapped);
}

#[tokio::test]
async fn an_expected_turn_needs_a_name_and_a_mode_that_acts_on_it() {
    let dir = TestDir::new("ux-expected-turn-invalid");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("Expected turn"), "").await;
    let target = tgt(&mid, &tid, &aid);
    use v1::SendDeliveryMode as M;
    for (mode, expected) in [
        (Some(M::Restart), ""),
        (None, "turn-1"),
        (Some(M::Auto), "turn-1"),
        (Some(M::Queue), "turn-1"),
        (Some(M::Steer), ""),
    ] {
        let request = v1::SendRequest {
            meta: meta(target.clone(), 0),
            message_ref: stage(&d, &target, "BODY").await,
            delivery_mode: mode.map(|m| m as i32),
            expected_turn_id: Some(expected.to_owned()),
            ..Default::default()
        };
        let before = effects(&d, &aid, &tid);
        match d.submit(&owner(), request).await {
            Ok(receipt) => common::assert_rejected(&receipt, v1::IssueCode::InvalidArgument),
            Err(status) => assert_eq!(status.code(), tonic::Code::InvalidArgument),
        }
        assert_eq!(effects(&d, &aid, &tid), before, "{mode:?} {expected:?}");
    }
}

#[tokio::test]
async fn a_quoted_steer_reaches_only_the_turn_it_expects() {
    let dir = TestDir::new("ux-expected-turn-steer");
    let d = common::open_seeded(&dir, clock());
    let (mid, aid, tid) = mk_mission(&d, Some("Expected turn"), "").await;
    let target = tgt(&mid, &tid, &aid);
    pin_claude(&d, &aid, ids::MODEL_CLAUDE_OPUS).await;
    let (_, hib, ledger, runner) = rig(&d);
    let steer = async |expected: Option<&str>| {
        let request = v1::SendRequest {
            meta: meta(target.clone(), 0),
            message_ref: stage(&d, &target, "STEER_BODY").await,
            citations: vec![cite("q1", "quoted", "look here")],
            delivery_mode: Some(v1::SendDeliveryMode::Steer as i32),
            expected_turn_id: expected.map(str::to_owned),
            ..Default::default()
        };
        d.submit(&owner(), request).await.expect("steer")
    };
    let refuse = async |expected: Option<&str>, code: v1::IssueCode, when: &str| {
        let before = effects(&d, &aid, &tid);
        common::assert_rejected(&steer(expected).await, code);
        assert_eq!(effects(&d, &aid, &tid), before, "{when}");
    };
    let mut last = String::new();
    for text in ["TURN_ONE", "TURN_TWO"] {
        assert_accepted(&send(&d, &target, text, vec![], None, false).await.unwrap());
        drain_one(&d, &runner, &hib).await;
        let current = turn_of(&d, &aid);
        if !last.is_empty() {
            refuse(
                Some(&last),
                v1::IssueCode::StaleTurn,
                "running the next turn",
            )
            .await;
            for expected in [Some(current.as_str()), None] {
                let receipt = steer(expected).await;
                assert_accepted(&receipt);
                let id = receipt.result.unwrap().id;
                let item = d
                    .read(|s| s.get::<v1::TranscriptItem>(&id).cloned())
                    .unwrap();
                assert_eq!((item.turn_id, item.citations.len()), (current.clone(), 1));
            }
        }
        settle_active(&d, &ledger, &aid).await;
        last = current;
        refuse(
            Some(&last),
            v1::IssueCode::StaleTurn,
            "idle after that turn",
        )
        .await;
    }
    refuse(None, v1::IssueCode::GateBlocked, "idle, as before").await;
}
