use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::common;
use akort_daemon_containment::process::{Liveness, ProcessHost};
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::{Settled, SettlementBridge, TurnLedger};
use akort_daemon_kernel::session::{RuntimeClass, SessionKey};
use akort_daemon_kernel::state::DaemonState;
use akort_daemon_kernel::usage::{CallUsage, UsageSample};
use akort_daemon_mission::harness::session_store as store;
use akort_daemon_mission::mission::title::{TitleFuture, TitleGenerator};
use akort_daemon_routing::routing::governance;
use akort_daemon_runtime::bound;
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_proto::v1;
use akort_providers::pool::{
    FakeAdapter, FakeCall, LaunchSpec, TurnAttempt, TurnObserver, TurnOutcome,
};
use akort_providers::registry::RuntimeTable;
use common::{TestDir, assert_accepted, clock, entity, local, meta, mission, owner, rid};
use parking_lot::Mutex;
use tokio::sync::Notify;

type Seen = Arc<Mutex<Vec<Vec<String>>>>;

struct HarnessEnv;
impl ProcessHost for HarnessEnv {
    fn inspect(&self, _: u32, _: &str) -> Liveness {
        Liveness::Alive
    }
}
impl LaunchSpecSource for HarnessEnv {
    fn launch_spec(&self, _: &DaemonState, _: &SessionKey) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec {
            cwd: std::env::temp_dir(),
            ..Default::default()
        })
    }
}

struct RecGen(Arc<Notify>, Option<Arc<Notify>>, Seen, String);
impl RecGen {
    fn new(out: &str, gated: bool) -> (Arc<Self>, Arc<Notify>, Seen) {
        let (e, s) = (Arc::new(Notify::new()), Arc::new(Mutex::new(Vec::new())));
        let r = gated.then(|| Arc::new(Notify::new()));
        (Arc::new(Self(e.clone(), r, s.clone(), out.into())), e, s)
    }
}
impl TitleGenerator for RecGen {
    fn generate(&self, prompts: Vec<String>) -> TitleFuture {
        let (e, r) = (self.0.clone(), self.1.clone());
        let (s, o) = (self.2.clone(), self.3.clone());
        Box::pin(async move {
            s.lock().push(prompts);
            e.notify_one();
            if let Some(gate) = r {
                gate.notified().await;
            }
            Some(o)
        })
    }
}

pub(crate) struct Rig(
    pub(crate) Arc<AkortDaemon>,
    pub(crate) Arc<FakeAdapter>,
    pub(crate) Arc<Hibernator>,
    pub(crate) Arc<TurnLedger>,
    pub(crate) PoolRunner,
);

impl Rig {
    pub(crate) fn new(d: &Arc<AkortDaemon>) -> Self {
        Self::with(d, |hibernator| hibernator)
    }

    pub(crate) fn with(d: &Arc<AkortDaemon>, tune: impl FnOnce(Hibernator) -> Hibernator) -> Self {
        let ledger = Arc::new(TurnLedger::new(d.clone()));
        let obs = Arc::new(SettlementBridge::new(ledger.clone()));
        let ad = FakeAdapter::new(ids::HARNESS_CLAUDE, RuntimeClass::Multiplexed);
        let adapter = Arc::new(ad.with_observer(obs));
        let reg = RuntimeTable::empty().with(adapter.clone());
        let env = Arc::new(HarnessEnv);
        let samp = Arc::new(FakeSampler::new(10.0));
        let hib = Hibernator::new(d.clone(), samp, clock(), env.clone())
            .with_registry(&reg)
            .with_launch_specs(env);
        let hib = Arc::new(tune(hib));
        let runner = PoolRunner::new(d.clone(), &reg, hib.clone(), ledger.clone());
        Self(d.clone(), adapter, hib, ledger, runner)
    }

    pub(crate) async fn drain(&self) {
        let end = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < end {
            let fut = self.0.drain_agent_outbox_gated(&self.4, self.2.clone());
            let rep = fut.await.unwrap();
            if rep.settled == 1 {
                return;
            }
            assert!(rep.failed == 0 && rep.uncertain == 0, "drain: {rep:?}");
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        panic!("expected 1 settled outbox item");
    }

    pub(crate) async fn settle(&self, aid: &str) {
        let (att, model) = self.0.read(|s| {
            let m = s.get::<v1::Pin>(aid).and_then(|p| p.route.as_ref());
            (
                s.internal.agents[aid].active_attempt.clone().unwrap(),
                m.map(|r| r.model_key.clone()),
            )
        });
        let attempt = TurnAttempt {
            intent_key: att.intent_key.clone(),
            turn_id: att.turn_id,
            turn_generation: att.turn_generation,
        };
        if let Some(model_key) = model {
            let mut call = CallUsage::default();
            (call.call_key, call.model_key) = (format!("c-{}", attempt.turn_generation), model_key);
            let sample = UsageSample {
                call: Some(call),
                ..Default::default()
            };
            self.3.record_usage(aid, &attempt, sample);
        }
        let ticket = self.3.ticket(&attempt.intent_key).unwrap();
        let b = SettlementBridge::new(self.3.clone());
        b.on_turn_settled(aid, &attempt, TurnOutcome::Completed)
            .await;
        assert_eq!(ticket.wait().await, Some(Settled::Settled));
    }
}

pub(crate) fn tgt(m: &str, t: &str, a: &str) -> v1::Target {
    let mut b = local();
    (b.mission_id, b.thread_id, b.entity_id) = (Some(m.into()), Some(t.into()), Some(a.into()));
    b
}

fn route(model: &str) -> v1::RouteTarget {
    let mut r = v1::RouteTarget::default();
    (r.environment_id, r.harness_key) = (ids::ENV_LOCAL.into(), ids::HARNESS_CLAUDE.into());
    (r.model_key, r.pool_key) = (model.into(), ids::POOL_CLAUDE.into());
    r.execution_mode = Some(v1::RouteExecutionMode::LocalExecution as i32);
    r
}

async fn ok<R: akort_daemon_runtime::daemon::Command + 'static>(
    d: &AkortDaemon,
    req: R,
) -> v1::Receipt {
    let r = d.submit(&owner(), req).await.unwrap();
    assert_accepted(&r);
    r
}

pub(crate) async fn mk_mission(d: &AkortDaemon, title: &str) -> (String, String, String) {
    let mut t = local();
    t.project_id = Some(ids::PROJECT_ATLAS.into());
    let mut req = v1::CreateMissionRequest::default();
    (req.meta, req.title) = (meta(t, 0), Some(title.into()));
    req.runtime_mode = Some(v1::RuntimeMode::ApprovalRequired as i32);
    req.interaction_mode = Some(v1::InteractionMode::Default as i32);
    req.worktree_policy = Some(v1::WorktreePolicy::SharedCheckout as i32);
    let mid = ok(d, req).await.result.unwrap().id;
    let (aid, tid) = d.read(|s| {
        let root = &s.get::<v1::Mission>(&mid).unwrap().root_id;
        let tid = s.get::<v1::Agent>(root).unwrap().thread_id.clone();
        (root.clone(), tid)
    });
    (mid, aid, tid)
}

pub(crate) async fn stage(d: &AkortDaemon, t: &v1::Target, text: &str) -> v1::Ref {
    let mut req = v1::StageBatchRequest::default();
    (req.meta, req.batch_id) = (meta(t.clone(), 0), rid());
    req.purpose = Some(v1::StagePurpose::MessageBody as i32);
    req.digest = akort_daemon_kernel::staging::digest(text.as_bytes());
    (req.chunk, req.final_chunk) = (text.as_bytes().to_vec(), true);
    ok(d, req).await.result.unwrap()
}

async fn send(d: &AkortDaemon, t: &v1::Target, text: &str, queue: bool) -> v1::Receipt {
    let message_ref = Some(stage(d, t, text).await);
    let delivery_mode = queue.then_some(v1::SendDeliveryMode::Queue as i32);
    let req = v1::SendRequest {
        meta: meta(t.clone(), 0),
        message_ref,
        delivery_mode,
        ..Default::default()
    };
    ok(d, req).await
}

fn open_gen(path: &Path, seed: bool, g: Arc<RecGen>) -> Arc<AkortDaemon> {
    let cfg = DaemonConfig::new(path)
        .with_clock(clock())
        .with_title_generator(g);
    AkortDaemon::open(if seed { cfg.with_atlas_seed() } else { cfg }).unwrap()
}

async fn pinned_rig(dir: &TestDir, title: &str) -> (Arc<AkortDaemon>, Rig, String, v1::Target) {
    let d = common::open_seeded(dir, clock());
    let (mid, aid, tid) = mk_mission(&d, title).await;
    let a = aid.clone();
    let res = d.host(move |tx| {
        let mut pin = v1::Pin::default();
        (pin.agent_id, pin.generation) = (a.clone(), 1);
        pin.r#ref = Some(tx.make_ref("pins", &a, 1));
        pin.route = Some(route(ids::MODEL_CLAUDE_OPUS));
        pin.account_key = ids::ACCOUNT_CLAUDE_TEAM.into();
        tx.put(pin);
        Ok(())
    });
    res.await.unwrap().unwrap();
    let r = Rig::new(&d);
    (d, r, aid.clone(), tgt(&mid, &tid, &aid))
}

#[tokio::test]
async fn r2_p0_1_parked_hibernated_account_never_resumes_pre_clear_native_session() {
    let dir = TestDir::new("ux-r2-p0-1");
    let (d, r, aid, target) = pinned_rig(&dir, "Parked clear").await;

    send(&d, &target, "SECRET_PRE_CLEAR_A", false).await;
    r.drain().await;
    r.settle(&aid).await;

    let key_a = SessionKey {
        agent_id: aid.clone(),
        harness_key: ids::HARNESS_CLAUDE.into(),
        provider_key: ids::HARNESS_CLAUDE.into(),
        account_key: ids::ACCOUNT_CLAUDE_TEAM.into(),
    };
    let ext_of = |k: SessionKey| {
        let d = d.clone();
        async move {
            let f = move |tx: &mut akort_daemon_kernel::storage::Tx| {
                let row = store::load(tx.sql, &k)?.unwrap();
                Ok(row.external_session_id.unwrap())
            };
            bound::harness::write(&d, f).await.unwrap()
        }
    };
    let ext_a1 = ext_of(key_a.clone()).await;

    let clear = v1::ClearContextRequest {
        meta: meta(target.clone(), 0),
    };
    ok(&d, clear).await;
    r.2.hibernate(&key_a).await.expect("hibernate A");

    let sw = |acct: &str, expected_generation: u64| {
        let mut req = v1::SetAgentRouteRequest::default();
        (req.meta, req.agent_id) = (meta(entity(&aid), 0), aid.clone());
        (req.target_route, req.target_account_key) =
            (Some(route(ids::MODEL_CLAUDE_OPUS)), Some(acct.into()));
        req.expected_generation = expected_generation;
        req.context_policy = Some(v1::ContextPolicy::Keep as i32);
        req.apply_timing = Some(v1::RouteApplyTiming::Immediate as i32);
        req
    };
    ok(&d, sw(ids::ACCOUNT_CLAUDE_MAX, 1)).await;
    send(&d, &target, "POST_CLEAR_ON_B", false).await;
    r.drain().await;
    r.settle(&aid).await;
    assert!(!d.read(|s| s.internal.agents[&aid].pending_fresh_context));

    ok(&d, sw(ids::ACCOUNT_CLAUDE_TEAM, 2)).await;
    send(&d, &target, "RETURN_TO_A_FRESH", false).await;
    r.drain().await;
    r.settle(&aid).await;

    let resumed = r.1.calls().into_iter().any(|c| {
        matches!(c, FakeCall::Resume { external_session_id, .. } if external_session_id == ext_a1)
    });
    assert!(!resumed, "pre-clear session {ext_a1} was resumed");
    let ext_a2 = ext_of(key_a.clone()).await;
    assert_ne!(ext_a2, ext_a1);
    let last = r.1.delivered_turns().pop().unwrap();
    assert!(last.text.contains("RETURN_TO_A_FRESH") && !last.text.contains("SECRET_PRE_CLEAR_A"));
    if let Some(rep) = &last.replay {
        let clean = rep
            .messages
            .iter()
            .all(|m| !m.text.contains("SECRET_PRE_CLEAR_A"));
        assert!(clean);
    }

    send(&d, &target, "SECOND_TURN_REUSES_NEW_A", false).await;
    r.drain().await;
    assert_eq!(ext_of(key_a).await, ext_a2);
}

#[tokio::test]
async fn r2_p1_2_idle_promotion_preserves_queue_and_edit_queue_receipts() {
    let dir = TestDir::new("ux-r2-p1-2");
    let (d, r, aid, target) = pinned_rig(&dir, "Receipts").await;
    let fetch_ref = |cid: String| {
        let d = d.clone();
        async move {
            let q = v1::ReceiptQuery {
                environment_id: ids::ENV_LOCAL.into(),
                device_id: owner().device,
                client_request_id: cid,
            };
            match d.get_receipt(&owner(), q).await.unwrap().lookup {
                Some(v1::receipt_lookup::Lookup::Receipt(rcpt)) => rcpt.result.unwrap(),
                other => panic!("expected receipt, got {other:?}"),
            }
        }
    };

    let q = send(&d, &target, "IDLE_QUEUE", true).await;
    let q_ref = q.result.clone().unwrap();
    assert_eq!(q_ref.kind, "queue");
    r.drain().await;
    let got_q = fetch_ref(q.client_request_id).await;
    assert_eq!((got_q.kind, got_q.id), ("queue".into(), q_ref.id));

    let q2 = send(&d, &target, "HELD_ITEM", true).await;
    let hid = q2.result.unwrap().id;
    let edit = |held, rev| {
        let mut e = v1::EditQueueRequest::default();
        (e.meta, e.item_id) = (meta(entity(&hid), rev), hid.clone());
        e.edit = Some(v1::edit_queue_request::Edit::SetHeld(held));
        e
    };
    ok(&d, edit(true, 1)).await;
    r.settle(&aid).await;

    let unhold = ok(&d, edit(false, 2)).await;
    r.drain().await;
    let got_e = fetch_ref(unhold.client_request_id).await;
    assert_eq!((got_e.kind, got_e.id), ("queue".into(), hid));
}

#[tokio::test]
async fn r2_p1_3_parked_route_recovery_drains_queued_followups() {
    let dir = TestDir::new("ux-r2-p1-3");
    let d = common::open_seeded(&dir, clock());
    let pol = d.host(|tx| {
        let r#ref = Some(tx.make_ref("policies", "policy-implementer", 1));
        let scope = Some(v1::fallback_policy::Scope::RoleKey("implementer".into()));
        let primary = Some(route("gpt-6.3-astra"));
        tx.put(v1::FallbackPolicy {
            r#ref,
            scope,
            primary,
            ..Default::default()
        });
        Ok(())
    });
    pol.await.unwrap().unwrap();
    let r = Rig::new(&d);

    let mut sp = v1::SpawnRequest {
        meta: meta(mission(ids::MISSION_LIVE), 0),
        ..Default::default()
    };
    (sp.parent_id, sp.role_key) = (ids::AGENT_COORDINATOR.into(), "implementer".into());
    (sp.owned_files, sp.action) = (
        vec!["src/a.rs".into()],
        Some(v1::SpawnAction::Implement as i32),
    );
    let cid = ok(&d, sp).await.result.unwrap().id;
    let ctid = d.read(|s| s.get::<v1::Agent>(&cid).unwrap().thread_id.clone());
    let ctgt = tgt(ids::MISSION_LIVE, &ctid, &cid);

    for text in ["PARKED_1", "PARKED_2"] {
        let queued = send(&d, &ctgt, text, true).await.result.unwrap();
        let item = d.read(|s| s.get::<v1::QueueItem>(&queued.id).cloned().unwrap());
        assert!(item.claim_id.is_none() && !item.held, "{text} waits");
    }

    let (req_id, binding) = d.read(|s| {
        let mut reqs = s.rows::<v1::OwnerRequest>().values();
        let req = reqs
            .find(|r| r.source_id == cid && r.resolution.is_none())
            .unwrap();
        let Some(v1::owner_request::Body::ModelApproval(c)) = &req.body else {
            panic!("card")
        };
        let id = req.r#ref.as_ref().unwrap().id.clone();
        (id, c.binding.clone().unwrap())
    });
    let mut app = v1::ApproveModelRequest::default();
    (app.meta, app.request_id, app.binding) = (meta(local(), 0), req_id, Some(binding));
    ok(&d, app).await;

    r.drain().await;
    assert!(r.1.delivered_turns()[0].text.contains("PARKED_1"));
    // Turn 1 consumed the Once approval; ungate policy so warm reuse of the promoted follow-up dispatches cleanly.
    let ungate = d.host(|tx| {
        let now = tx.now.timestamp_millis();
        governance::put_policy(tx.sql, "implementer", "gpt-6.3-astra", false, None, now).unwrap();
        Ok(())
    });
    ungate.await.unwrap().unwrap();
    r.settle(&cid).await;
    r.drain().await;
    assert!(r.1.delivered_turns()[1].text.contains("PARKED_2"));
}

#[tokio::test]
async fn r2_p1_4_daemon_restart_recovers_pending_auto_title_on_startup_and_followup() {
    let p_fn = |name: &'static str, prompt: &'static str| {
        let dir = TestDir::new(name);
        let path = dir.path().to_path_buf();
        let h = std::thread::spawn(move || {
            let mut b = tokio::runtime::Builder::new_current_thread();
            let rt = b.enable_all().build().unwrap();
            rt.block_on(async move {
                let (stalled, entered, _) = RecGen::new("Never", true);
                let d = open_gen(&path, true, stalled);
                let (mid, aid, tid) = mk_mission(&d, "New thread").await;
                let target = tgt(&mid, &tid, &aid);
                send(&d, &target, prompt, false).await;
                let w = tokio::time::timeout(Duration::from_secs(5), entered.notified());
                w.await.unwrap();
                (mid, target)
            })
        });
        let (mid, target) = h.join().unwrap();
        (dir, mid, target)
    };
    let wait_title = |d: Arc<AkortDaemon>, mid: String, exp: &'static str| async move {
        let f = async {
            while d.read(|s| s.get::<v1::Mission>(&mid).unwrap().title != exp) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let r = tokio::time::timeout(Duration::from_secs(5), f).await;
        r.expect("title timeout");
    };

    let (dir1, mid1, _) = p_fn("ux-r2-p1-4a", "ORIGINAL_STARTUP_PROMPT");
    let (g1, _, seen1) = RecGen::new("Startup Recovered Title", false);
    let d2 = open_gen(dir1.path(), false, g1);
    wait_title(d2, mid1, "Startup Recovered Title").await;
    assert_eq!(seen1.lock().as_slice(), &[vec!["ORIGINAL_STARTUP_PROMPT"]]);

    let (dir2, mid2, tgt2) = p_fn("ux-r2-p1-4b", "ORIGINAL_FOLLOWUP_PROMPT");
    let (g2, _, seen2) = RecGen::new("Followup Recovered Title", false);
    let p2 = dir2.path().to_path_buf();
    let d4 = std::thread::spawn(move || open_gen(&p2, false, g2))
        .join()
        .unwrap();
    assert!(seen2.lock().is_empty());
    send(&d4, &tgt2, "LATER_SECOND_PROMPT", true).await;
    wait_title(d4, mid2, "Followup Recovered Title").await;
    assert_eq!(seen2.lock().as_slice(), &[vec!["ORIGINAL_FOLLOWUP_PROMPT"]]);
}

#[tokio::test]
async fn r2_p1_6_regenerate_title_uses_shared_prompt_selection() {
    let dir = TestDir::new("ux-r2-p1-6");
    let (g, _, seen) = RecGen::new("Regenerated Shared Title", false);
    let d = open_gen(dir.path(), true, g);
    let (mid1, _, tid1) = mk_mission(&d, "Initial Title").await;
    let (mid2, _, tid2) = mk_mission(&d, "Fallback Title").await;
    let seed = d.host(move |tx| {
        let ro = v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32;
        let ra = v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32;
        for i in 1..=8u64 {
            let rows = [
                (format!("o-{i}"), &tid1, i * 2, format!("  owner {i}  "), ro),
                (format!("a-{i}"), &tid1, i * 2 + 1, format!("reply {i}"), ra),
                (format!("f-{i}"), &tid2, i, format!("  fallback {i}  "), ra),
            ];
            for (id, tid, ordinal, text, role) in rows {
                let mut item = v1::TranscriptItem::default();
                (item.thread_id, item.ordinal) = (tid.clone(), ordinal);
                item.r#ref = Some(tx.make_ref("transcript", &id, 1));
                let mut seg = v1::TextSegment::default();
                (seg.text, seg.author_role) = (text, Some(role));
                item.body = Some(v1::transcript_item::Body::Text(seg));
                tx.put(item);
            }
        }
        Ok(())
    });
    seed.await.unwrap().unwrap();

    for mid in [&mid1, &mid2] {
        let req = v1::RegenerateMissionTitleRequest {
            meta: meta(mission(mid), 0),
        };
        ok(&d, req).await;
    }
    let exp_o: Vec<_> = (3..=8).rev().map(|i| format!("owner {i}")).collect();
    let exp_f: Vec<_> = (3..=8).rev().map(|i| format!("fallback {i}")).collect();
    assert_eq!(seen.lock().as_slice(), &[exp_o, exp_f]);
}
