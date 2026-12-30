use std::sync::Arc;

use crate::common::*;
use akort_client::identity::{ForwardOptions, sign_forwarded_command};
use akort_client::shadow::atlas::*;
use akort_client::{
    AkortClient, AkortStore, BackendMode, ClientError, Collection, Command, DeviceSigner, GrpcAuth,
    InterestPhase, InterestSpec, PairingInput, ScenarioInput, SendOptions, ShadowBackend,
    ShadowControls, StoreSnapshot, connect_with_auth, v1,
};

fn live(s: &StoreSnapshot, interest: &str) -> bool {
    s.interest(interest)
        .is_some_and(|i| i.phase == InterestPhase::Live && i.applied_cursor.is_some())
}
fn rid(r: &Option<v1::Ref>) -> String {
    r.as_ref().map(|r| r.id.clone()).unwrap_or_default()
}
fn rrev(r: &Option<v1::Ref>) -> u64 {
    r.as_ref().map_or(0, |r| r.revision)
}

fn cite(id: &str, quote: &str, comment: &str) -> v1::MessageCitation {
    v1::MessageCitation {
        id: id.into(),
        source_item_id: "ti-source-1".into(),
        quoted_text: quote.into(),
        comment: comment.into(),
        start_offset: 0,
        end_offset: quote.len() as u32,
        prefix: String::new(),
        suffix: String::new(),
    }
}

fn is_cleared_marker(item: &v1::TranscriptItem) -> bool {
    matches!(
        &item.body,
        Some(v1::transcript_item::Body::Marker(m)) if akort_chat_ux::is_context_cleared_marker(m)
    )
}

fn ok(r: &v1::Receipt) {
    assert_eq!(phase(r), v1::ReceiptPhase::Completed);
}

async fn set_held(store: &AkortStore, id: &str, held: bool) {
    ok(&store
        .edit_queue(id, akort_client::QueueEdit::SetHeld(held))
        .await
        .unwrap());
}

async fn set_held_wait(store: &AkortStore, tid: &str, id: &str, held: bool, rev: u64) {
    set_held(store, id, held).await;
    let tid = tid.to_owned();
    until(store, move |s| {
        s.queue_view(&tid)
            .iter()
            .any(|q| q.held == held && q.revision >= rev)
    })
    .await;
}

async fn send_mode(
    store: &AkortStore,
    tid: &str,
    body: &str,
    mode: v1::SendDeliveryMode,
) -> v1::Receipt {
    send_opt(store, tid, body, opts(mode, false, vec![], vec![])).await
}

async fn regen_ok(store: &AkortStore, mid: &str) {
    ok(&store.regenerate_mission_title(mid).await.unwrap());
}

async fn set_pause(store: &AkortStore, mid: &str, paused: bool) {
    let (r, want) = match paused {
        true => (store.pause_tree(mid).await.unwrap(), v1::PausePhase::Paused),
        false => (store.resume_tree(mid).await.unwrap(), v1::PausePhase::Live),
    };
    ok(&r);
    wait_mission(store, mid, move |m| m.pause_phase == Some(want as i32)).await;
}

async fn wait_tx(store: &AkortStore, tid: &str, q: usize, n: usize) -> Arc<StoreSnapshot> {
    let tid = tid.to_owned();
    until(store, move |s| {
        s.queue_view(&tid).len() == q && s.thread_transcript(&tid).len() == n
    })
    .await
}

async fn wait_state(store: &AkortStore, aid: &str, state: v1::AgentState) {
    let aid = aid.to_owned();
    until(store, move |s| s.agents[&aid].state == Some(state as i32)).await;
}

async fn send_opt(store: &AkortStore, tid: &str, body: &str, o: SendOptions) -> v1::Receipt {
    store.send_message_with_options(tid, body, o).await.unwrap()
}

fn opts(
    mode: v1::SendDeliveryMode,
    fresh: bool,
    citations: Vec<v1::MessageCitation>,
    attachment_refs: Vec<v1::Ref>,
) -> SendOptions {
    SendOptions {
        citations,
        delivery_mode: Some(mode),
        fresh_context: fresh,
        attachment_refs,
        ..Default::default()
    }
}

async fn wait_mission(
    store: &AkortStore,
    mid: &str,
    f: impl Fn(&v1::Mission) -> bool + Send + 'static,
) -> v1::Mission {
    let id = mid.to_owned();
    let snap = until(store, move |s| s.missions.get(&id).is_some_and(&f)).await;
    snap.missions[mid].clone()
}

async fn create_mission_raw(store: &AkortStore, goal: &str, title: Option<&str>) -> v1::Receipt {
    store
        .create_mission(
            PROJECT_ATLAS,
            goal,
            title.map(str::to_owned),
            v1::RuntimeMode::ApprovalRequired,
            v1::InteractionMode::Default,
            v1::WorktreePolicy::IsolatedPerLane,
            None,
        )
        .await
        .unwrap()
}

async fn wait_item(store: &AkortStore, thread_id: &str, item_id: &str) -> v1::TranscriptItem {
    let (tid, iid) = (thread_id.to_owned(), item_id.to_owned());
    let snap = until(store, move |s| {
        s.thread_transcript(&tid)
            .into_iter()
            .any(|i| rid(&i.r#ref) == iid)
    })
    .await;
    snap.thread_transcript(thread_id)
        .into_iter()
        .find(|i| rid(&i.r#ref) == item_id)
        .cloned()
        .expect("transcript item synced")
}

fn assert_rejected(r: &v1::Receipt, code: v1::IssueCode) {
    assert_eq!(
        (phase(r), issue_code(r)),
        (v1::ReceiptPhase::Rejected, Some(code))
    );
}

async fn start_store(client: Arc<dyn AkortClient>) -> AkortStore {
    let store = AkortStore::new(client, scope());
    store.open_environment_interest();
    store.start();
    until(&store, |s| live(s, "environment")).await;
    store
}

async fn setup_store() -> (Arc<dyn AkortClient>, ShadowControls, AkortStore) {
    let c = connect_with_auth(BackendMode::Shadow, Some(GrpcAuth::owner(DEVICE, "")))
        .await
        .unwrap();
    let store = start_store(c.client.clone()).await;
    (c.client, c.shadow.clone().expect("shadow controls"), store)
}

async fn create_synced_mission(
    store: &AkortStore,
    goal: &str,
    title: Option<&str>,
) -> (String, String, String) {
    let created = create_mission_raw(store, goal, title).await;
    ok(&created);
    let mid = rid(&created.result);
    let m = mid.clone();
    let snap = until(store, move |s| {
        s.missions
            .get(&m)
            .is_some_and(|m| s.agents.contains_key(&m.root_id))
    })
    .await;
    let root_id = snap.missions[&mid].root_id.clone();
    let tid = snap.agents[&root_id].thread_id.clone();
    let (ti, qi) = (format!("transcript-{tid}"), format!("queue-{tid}"));
    for (id, col, page_size) in [
        (ti.clone(), Collection::Transcript, 200),
        (qi.clone(), Collection::Queue, 50),
    ] {
        store.open_interest(InterestSpec {
            interest_id: id,
            collection: col,
            target: v1::Target {
                thread_id: Some(tid.clone()),
                ..Default::default()
            },
            filter: String::new(),
            page_size,
        });
    }
    until(store, move |s| live(s, &ti) && live(s, &qi)).await;
    (mid, root_id, tid)
}

async fn new_mission(store: &AkortStore, title: &str) -> (String, String, String) {
    create_synced_mission(store, "", Some(title)).await
}

#[tokio::test]
async fn citations_sync_to_snapshot_and_reject_violations() {
    let (client, _controls, store) = setup_store().await;
    let (_, _, thread_id) = new_mission(&store, "Citations check").await;

    let c1 = cite("c-1", "fn retry_loop()", "Use exponential backoff here");
    let receipt = send_opt(
        &store,
        &thread_id,
        "Please apply this retry change",
        SendOptions {
            citations: vec![c1.clone()],
            ..Default::default()
        },
    )
    .await;
    assert_eq!(phase(&receipt), v1::ReceiptPhase::Accepted);
    let item = wait_item(&store, &thread_id, &rid(&receipt.result)).await;
    assert_eq!(item.citations, vec![c1.clone()]);

    let too_many: Vec<v1::MessageCitation> = (0..=akort_proto::MAX_CITATIONS_PER_MESSAGE)
        .map(|i| cite(&format!("c-{i}"), "quoted", ""))
        .collect();
    for bad_opts in [
        SendOptions {
            citations: too_many,
            ..Default::default()
        },
        opts(v1::SendDeliveryMode::Steer, true, vec![c1.clone()], vec![]),
    ] {
        let err = store
            .send_message_with_options(&thread_id, "bad", bad_opts)
            .await
            .unwrap_err();
        assert!(matches!(err, ClientError::InvalidArgument(_)));
    }

    let raw_rejected = client
        .send(v1::SendRequest {
            meta: meta(
                v1::Target {
                    thread_id: Some(thread_id),
                    ..target()
                },
                0,
            ),
            message_ref: None,
            citations: vec![c1],
            delivery_mode: Some(v1::SendDeliveryMode::Steer as i32),
            fresh_context: true,
            expected_turn_id: None,
            attachment_refs: Vec::new(),
        })
        .await
        .unwrap();
    assert_rejected(&raw_rejected, v1::IssueCode::InvalidArgument);
}

#[tokio::test]
async fn auto_title_rename_and_regenerate_sync_cleanly() {
    let (_client, controls, store) = setup_store().await;
    let (mission_id, _, thread_id) = new_mission(&store, "New thread").await;
    let before = &store.snapshot().missions[&mission_id];
    assert_eq!(
        (
            before.title.as_str(),
            before.title_locked_by_user,
            before.last_title_regeneration_at_ms
        ),
        ("New thread", false, 0)
    );

    send_opt(
        &store,
        &thread_id,
        "Hey, could you fix the flaky reconnect test in stream.rs? It fails on CI.",
        SendOptions::default(),
    )
    .await;
    let auto_titled = wait_mission(&store, &mission_id, |m| {
        m.title != "New thread" && m.last_title_regeneration_at_ms > 0
    })
    .await;
    assert_eq!(
        auto_titled.title,
        "Fix the flaky reconnect test in stream.rs"
    );
    assert!(!auto_titled.title_locked_by_user);
    let first_regen_ms = auto_titled.last_title_regeneration_at_ms;
    let current_rev = rrev(&auto_titled.r#ref);

    let conflict = store
        .rename_mission(&mission_id, "Stale rename", Some(current_rev + 99))
        .await
        .unwrap();
    assert_rejected(&conflict, v1::IssueCode::RevisionConflict);

    ok(&store
        .rename_mission(&mission_id, "Reconnect Stream Fix", Some(current_rev))
        .await
        .unwrap());
    let m = wait_mission(&store, &mission_id, |m| m.title == "Reconnect Stream Fix").await;
    assert!(m.title_locked_by_user);

    let steered = send_mode(
        &store,
        &thread_id,
        "Also implement OAuth token rotation across regions",
        v1::SendDeliveryMode::Steer,
    )
    .await;
    wait_item(&store, &thread_id, &rid(&steered.result)).await;
    let m = &store.snapshot().missions[&mission_id];
    assert_eq!(
        (m.title.as_str(), m.title_locked_by_user),
        ("Reconnect Stream Fix", true)
    );

    inject(&controls, ScenarioInput::AdvanceClock { seconds: 60 }).await;
    regen_ok(&store, &mission_id).await;
    let after = wait_mission(&store, &mission_id, move |m| {
        !m.title_locked_by_user && m.last_title_regeneration_at_ms > first_regen_ms
    })
    .await;
    assert_eq!(
        after.title,
        "Also implement OAuth token rotation across regions"
    );
    assert!(
        after.title.chars().count() <= akort_chat_ux::MAX_GENERATED_MISSION_TITLE_CHARS
            && !after.title.contains('\n')
    );

    let (goal_mid, _, _) =
        create_synced_mission(&store, "Please add dark mode toggle to settings", None).await;
    let gm = &store.snapshot().missions[&goal_mid];
    assert_eq!(gm.title, "Add dark mode toggle to settings");
    assert!(!gm.title_locked_by_user && gm.last_title_regeneration_at_ms > 0);

    let (norm_mid, _, _) = new_mission(&store, "  ### \"Fix   Auth\"  ").await;
    let m = &store.snapshot().missions[&norm_mid];
    assert_eq!(
        (
            m.title.as_str(),
            m.title_locked_by_user,
            m.last_title_regeneration_at_ms
        ),
        ("Fix Auth", true, 0)
    );
    assert_rejected(
        &create_mission_raw(&store, "", Some("!!!")).await,
        v1::IssueCode::InvalidArgument,
    );
    for invalid in [
        "---",
        &"a".repeat(akort_chat_ux::MAX_MISSION_TITLE_BYTES + 1),
    ] {
        assert!(matches!(
            store.rename_mission(&norm_mid, invalid, None).await,
            Err(ClientError::InvalidArgument(_))
        ));
    }
    store
        .rename_mission(&norm_mid, "  **Custom   Title**  ", None)
        .await
        .unwrap();
    wait_mission(&store, &norm_mid, |m| m.title == "Custom Title").await;
    let long_title = format!("Refactor {}", "subsystem ".repeat(11));
    store
        .rename_mission(&norm_mid, &long_title, None)
        .await
        .unwrap();
    let trimmed = long_title.trim().to_owned();
    wait_mission(&store, &norm_mid, move |m| m.title == trimmed).await;
    regen_ok(&store, &norm_mid).await;
    let m = wait_mission(&store, &norm_mid, |m| {
        !m.title_locked_by_user && m.last_title_regeneration_at_ms > 0
    })
    .await;
    assert!(
        m.title.chars().count() <= akort_chat_ux::MAX_GENERATED_MISSION_TITLE_CHARS
            && !m.title.contains('\n')
    );
}

#[tokio::test]
async fn delivery_modes_fresh_context_and_clear_context() {
    use v1::SendDeliveryMode as M;
    let (_client, _controls, store) = setup_store().await;
    let (_, root_id, thread_id) = new_mission(&store, "Delivery modes").await;
    let send = |b: &'static str, m: M, f: bool, c: Vec<v1::MessageCitation>| {
        send_opt(&store, &thread_id, b, opts(m, f, c, vec![]))
    };

    assert_rejected(
        &send("Idle steer", M::Steer, false, vec![]).await,
        v1::IssueCode::GateBlocked,
    );

    let auto_start = send("Start turn", M::Auto, true, vec![]).await;
    assert_eq!(phase(&auto_start), v1::ReceiptPhase::Accepted);
    wait_state(&store, &root_id, v1::AgentState::Running).await;
    let snap = wait_tx(&store, &thread_id, 0, 2).await;
    let items = snap.thread_transcript(&thread_id);
    assert!(is_cleared_marker(items[0]));
    let first_turn_id = items[1].turn_id.clone();

    for rejected in [
        store.send_message(&thread_id, "Busy send").await.unwrap(),
        store.clear_context(&thread_id).await.unwrap(),
    ] {
        assert_rejected(&rejected, v1::IssueCode::GateBlocked);
    }

    ok(&send("Queued Auto", M::Auto, false, vec![]).await);
    wait_tx(&store, &thread_id, 1, 2).await;

    let steer_cite = cite("steer-1", "let x = 1;", "Make this const");
    let steered = send("Steer mid-turn", M::Steer, false, vec![steer_cite.clone()]).await;
    ok(&steered);
    let steer_item = wait_item(&store, &thread_id, &rid(&steered.result)).await;
    assert_eq!(
        (steer_item.turn_id.as_str(), &steer_item.citations),
        (first_turn_id.as_str(), &vec![steer_cite])
    );

    let restart_cite = cite("restart-1", "old plan", "Drop this approach");
    let restarted = send(
        "Restart fresh",
        M::Restart,
        true,
        vec![restart_cite.clone()],
    )
    .await;
    assert_eq!(
        (phase(&restarted), restarted.revision),
        (v1::ReceiptPhase::Accepted, auto_start.revision + 1)
    );
    let restart_item = wait_item(&store, &thread_id, &rid(&restarted.result)).await;
    assert_ne!(restart_item.turn_id, first_turn_id);
    assert_eq!(restart_item.citations, vec![restart_cite]);
    assert_eq!(
        store
            .snapshot()
            .thread_transcript(&thread_id)
            .into_iter()
            .filter(|i| is_cleared_marker(i))
            .count(),
        2
    );

    ok(&store
        .stop_agent(&root_id, &restart_item.turn_id)
        .await
        .unwrap());
    wait_state(&store, &root_id, v1::AgentState::Stopped).await;

    let before_len = store.snapshot().thread_transcript(&thread_id).len();
    let cleared = store.clear_context(&thread_id).await.unwrap();
    ok(&cleared);
    let marker_item = wait_item(&store, &thread_id, &rid(&cleared.result)).await;
    let snap = store.snapshot();
    assert_eq!(snap.thread_transcript(&thread_id).len(), before_len + 1);
    assert_eq!(
        snap.agents[&root_id].state,
        Some(v1::AgentState::Stopped as i32)
    );
    assert!(is_cleared_marker(&marker_item));

    assert_eq!(
        phase(&send("Resume", M::Restart, false, vec![]).await),
        v1::ReceiptPhase::Accepted
    );
    wait_state(&store, &root_id, v1::AgentState::Running).await;
}

#[tokio::test]
async fn queued_metadata_survives_promotion_and_idle_queue_promotes() {
    let (_client, controls, store) = setup_store().await;
    let (mission_id, root_id, thread_id) = new_mission(&store, "Queue promo").await;
    let send_q = |body: &'static str, c: v1::MessageCitation, att: Vec<v1::Ref>| {
        send_opt(
            &store,
            &thread_id,
            body,
            opts(v1::SendDeliveryMode::Queue, true, vec![c], att),
        )
    };

    let c_idle = cite("q-idle", "idle quote", "run now");
    ok(&send_q("Queue idle", c_idle.clone(), vec![]).await);
    wait_state(&store, &root_id, v1::AgentState::Running).await;
    let snap = wait_tx(&store, &thread_id, 0, 2).await;
    let items = snap.thread_transcript(&thread_id);
    assert!(is_cleared_marker(items[0]) && items[1].citations == vec![c_idle]);
    let active_turn = items[1].turn_id.clone();

    let art_ref = store
        .upload_artifact(
            "text/plain",
            "notes.txt",
            b"attached".to_vec(),
            Some(thread_id.clone()),
            Some(mission_id),
        )
        .await
        .unwrap()
        .artifact_ref
        .expect("artifact ref");

    let c_settle = cite("q-settle", "settle quote", "keep me");
    let q_id = rid(
        &send_q("Queued meta", c_settle.clone(), vec![art_ref.clone()])
            .await
            .result,
    );
    wait_tx(&store, &thread_id, 1, 2).await;

    let bad = store
        .steer_agent(
            &root_id,
            &active_turn,
            v1::SteerMethod::SendNow,
            None,
            Some(q_id),
        )
        .await
        .unwrap();
    assert_rejected(&bad, v1::IssueCode::InvalidArgument);
    assert_eq!(store.snapshot().queue_view(&thread_id).len(), 1);

    let boundary = || ScenarioInput::TurnBoundary {
        agent_id: root_id.clone(),
    };
    controls.inject(boundary()).await.unwrap();
    let snap = wait_tx(&store, &thread_id, 0, 4).await;
    let items = snap.thread_transcript(&thread_id);
    assert!(is_cleared_marker(items[2]) && items[3].citations == vec![c_settle]);
    assert_eq!(items[3].attachments[0].id, art_ref.id);

    let c_unhold = cite("q-unhold", "held quote", "unhold promo");
    let held_id = rid(&send_q("Held", c_unhold.clone(), vec![]).await.result);
    wait_tx(&store, &thread_id, 1, 4).await;
    set_held_wait(&store, &thread_id, &held_id, true, 2).await;
    controls.inject(boundary()).await.unwrap();
    set_held_wait(&store, &thread_id, &held_id, false, 3).await;
    assert_eq!(store.snapshot().thread_transcript(&thread_id).len(), 4);
    controls.inject(boundary()).await.unwrap();
    let snap = wait_tx(&store, &thread_id, 0, 6).await;
    let items = snap.thread_transcript(&thread_id);
    assert!(is_cleared_marker(items[4]) && items[5].citations == vec![c_unhold]);
    let turn3 = items[5].turn_id.clone();

    let c_restart = cite("q-restart", "restart quote", "safe restart promo");
    let rq_id = rid(
        &send_q("Restart promo", c_restart.clone(), vec![art_ref.clone()])
            .await
            .result,
    );
    let promo = store
        .steer_agent(
            &root_id,
            &turn3,
            v1::SteerMethod::SafeRestart,
            None,
            Some(rq_id),
        )
        .await
        .unwrap();
    assert_eq!(phase(&promo), v1::ReceiptPhase::Accepted);
    let snap = wait_tx(&store, &thread_id, 0, 8).await;
    let items = snap.thread_transcript(&thread_id);
    assert!(
        is_cleared_marker(items[6])
            && items[7].citations == vec![c_restart]
            && items[7].attachments[0].id == art_ref.id
    );
}

#[tokio::test]
async fn mesh_forwarding_accepts_chat_ux_rpcs() {
    let (client, _controls) = ShadowBackend::atlas();
    let client = client.with_device_id(DEVICE);
    let offer = client
        .create_pairing_offer(v1::CreatePairingOfferRequest {
            requested_scopes: vec!["read".into(), "write".into(), "forward".into()],
            ..Default::default()
        })
        .await
        .unwrap();
    client
        .pair_with_offer(PairingInput::Qr(offer.qr.unwrap()))
        .await
        .unwrap();
    let store = start_store(Arc::new(client.clone())).await;
    let (mid, _, root_thread) = new_mission(&store, "Forward Target").await;

    let signer = DeviceSigner::new(client.device_keys(), DEVICE, "principal-owner", ENV_LOCAL);
    let now = epoch_time().timestamp_millis().max(0) as u64;
    let fwd_opts = ForwardOptions {
        operation_scope: "write",
        dispatch_fence: 0,
        expires_at_ms: now + 60_000,
    };
    let mk_meta = |tid: Option<String>| {
        meta(
            v1::Target {
                mission_id: Some(mid.clone()),
                thread_id: tid,
                owner_epoch: 1,
                ..target()
            },
            0,
        )
    };
    for cmd in [
        Command::RenameMission(v1::RenameMissionRequest {
            meta: mk_meta(None),
            title: "Forwarded Title".into(),
        }),
        Command::RegenerateMissionTitle(v1::RegenerateMissionTitleRequest {
            meta: mk_meta(None),
        }),
        Command::ClearContext(v1::ClearContextRequest {
            meta: mk_meta(Some(root_thread.clone())),
        }),
    ] {
        let env = sign_forwarded_command(&signer, &cmd, fwd_opts, now).unwrap();
        ok(&client.forward_signed_command(env).await.unwrap());
    }
    wait_mission(&store, &mid, |m| {
        m.title == "Forwarded Title"
            && !m.title_locked_by_user
            && m.last_title_regeneration_at_ms > 0
    })
    .await;
    let snap = wait_tx(&store, &root_thread, 0, 1).await;
    assert!(is_cleared_marker(snap.thread_transcript(&root_thread)[0]));
}

#[tokio::test]
async fn queue_promotion_matches_daemon_state_predicate() {
    use v1::SendDeliveryMode as M;
    let (_client, controls, store) = setup_store().await;

    let (_, wq_root, wq_tid) = new_mission(&store, "Wait queue").await;
    send_mode(&store, &wq_tid, "Go now", M::Queue).await;
    wait_state(&store, &wq_root, v1::AgentState::Running).await;
    wait_tx(&store, &wq_tid, 0, 1).await;

    let (w_mid, w_root, w_tid) = new_mission(&store, "Wait unhold").await;
    set_pause(&store, &w_mid, true).await;
    let qid = rid(&send_mode(&store, &w_tid, "Held wait", M::Queue)
        .await
        .result);
    wait_tx(&store, &w_tid, 1, 0).await;
    set_held_wait(&store, &w_tid, &qid, true, 2).await;
    set_pause(&store, &w_mid, false).await;
    set_held(&store, &qid, false).await;
    wait_state(&store, &w_root, v1::AgentState::Running).await;
    wait_tx(&store, &w_tid, 0, 1).await;

    let (_, d_root, d_tid) = new_mission(&store, "Done state").await;
    let (_, f_root, f_tid) = new_mission(&store, "Fail state").await;
    let (_, r_root, r_tid) = new_mission(&store, "Settled run").await;
    send_mode(&store, &r_tid, "Active", M::Auto).await;
    wait_state(&store, &r_root, v1::AgentState::Running).await;
    wait_tx(&store, &r_tid, 0, 1).await;
    inject(
        &controls,
        ScenarioInput::CompleteChild {
            agent_id: d_root.clone(),
        },
    )
    .await;
    wait_state(&store, &d_root, v1::AgentState::Done).await;
    inject(
        &controls,
        ScenarioInput::FatalConfig {
            agent_id: f_root.clone(),
        },
    )
    .await;
    wait_state(&store, &f_root, v1::AgentState::Failed).await;
    inject(&controls, ScenarioInput::TurnBoundary { agent_id: r_root }).await;

    for (tid, base_tx) in [(d_tid, 0usize), (f_tid, 0), (r_tid, 1)] {
        let qid = rid(&send_mode(&store, &tid, "Stay queued", M::Queue)
            .await
            .result);
        wait_tx(&store, &tid, 1, base_tx).await;
        set_held_wait(&store, &tid, &qid, true, 2).await;
        set_held_wait(&store, &tid, &qid, false, 3).await;
        assert_eq!(store.snapshot().thread_transcript(&tid).len(), base_tx);
    }
}

#[tokio::test]
async fn regenerate_mission_title_uses_shared_window_and_fallback() {
    use v1::SendDeliveryMode as M;
    let (_client, controls, store) = setup_store().await;
    let (mid, _, tid) = new_mission(&store, "Keep Me").await;

    send_mode(&store, &tid, "Build payment webhook retry engine", M::Auto).await;
    for filler in ["hey", "hi", "hello", "please", "hey", "hi"] {
        send_mode(&store, &tid, filler, M::Steer).await;
    }
    wait_tx(&store, &tid, 0, 7).await;
    regen_ok(&store, &mid).await;
    let kept = wait_mission(&store, &mid, |m| {
        !m.title_locked_by_user && m.last_title_regeneration_at_ms > 0
    })
    .await;
    assert_eq!(kept.title, "Keep Me");

    send_mode(&store, &tid, "Audit webhook signature", M::Steer).await;
    wait_tx(&store, &tid, 0, 8).await;
    inject(&controls, ScenarioInput::AdvanceClock { seconds: 5 }).await;
    regen_ok(&store, &mid).await;
    wait_mission(&store, &mid, |m| m.title == "Audit webhook signature").await;

    regen_ok(&store, MISSION_LIVE).await;
    let fb = wait_mission(&store, MISSION_LIVE, |m| {
        m.last_title_regeneration_at_ms > 0
    })
    .await;
    assert_eq!(
        fb.title,
        "Wave 03 · Live updates · 4/6 leads done · Barrier armed"
    );
}

#[tokio::test]
async fn an_edit_from_an_older_version_never_replaces_a_newer_one() {
    let (_client, _controls, store) = setup_store().await;
    let (_, _, tid) = new_mission(&store, "Queue versions").await;
    send_mode(&store, &tid, "Start turn", v1::SendDeliveryMode::Auto).await;
    ok(&send_mode(&store, &tid, "Original", v1::SendDeliveryMode::Queue).await);
    let thread = tid.clone();
    let snap = until(&store, move |s| !s.queue_view(&thread).is_empty()).await;
    let opened = snap.queue_view(&tid)[0].clone();

    let theirs = akort_client::QueueEdit::Replace("Theirs".into());
    ok(&store.edit_queue(&opened.item_id, theirs).await.unwrap());
    let (thread, seen) = (tid.clone(), opened.revision);
    let snap = until(&store, move |s| s.queue_view(&thread)[0].revision > seen).await;
    let current = snap.queue_view(&tid)[0].revision;

    let mine = || akort_client::QueueEdit::Replace("Mine".into());
    let late = store.edit_queue_at(&opened.item_id, opened.revision, mine());
    assert_rejected(&late.await.unwrap(), v1::IssueCode::RevisionConflict);
    let kept = store.snapshot().queue_view(&tid)[0].text.clone();
    assert_eq!(kept.as_deref(), Some("Theirs"));
    ok(&store
        .edit_queue_at(&opened.item_id, current, mine())
        .await
        .unwrap());
}

#[tokio::test]
async fn a_restart_applies_only_to_the_turn_it_expects() {
    use v1::SendDeliveryMode as M;
    let (_client, controls, store) = setup_store().await;
    let taken = |r: &v1::Receipt| assert_eq!(phase(r), v1::ReceiptPhase::Accepted, "{r:?}");
    let (_, root_id, thread_id) = new_mission(&store, "Expected turn").await;
    taken(&send_mode(&store, &thread_id, "Turn one", M::Auto).await);
    let turn_of = |text: &'static str| {
        let (store, thread_id) = (store.clone(), thread_id.clone());
        async move {
            let has = move |i: &v1::TranscriptItem| matches!(&i.body, Some(v1::transcript_item::Body::Text(t)) if t.text == text);
            let tid = thread_id.clone();
            let snap = until(&store, move |s| {
                s.thread_transcript(&tid).into_iter().any(has)
            })
            .await;
            let item = snap
                .thread_transcript(&thread_id)
                .into_iter()
                .find(|i| has(i));
            item.unwrap().turn_id.clone()
        }
    };
    let restart = |body: &'static str, turn: &str, refs: Vec<v1::Ref>| {
        let options = SendOptions {
            expected_turn_id: Some(turn.to_owned()),
            ..opts(M::Restart, true, vec![cite("c-1", "quoted", "")], refs)
        };
        send_opt(&store, &thread_id, body, options)
    };
    let first = turn_of("Turn one").await;
    taken(&restart("Turn two", &first, vec![]).await);
    let second = turn_of("Turn two").await;
    assert_ne!(first, second);
    wait_state(&store, &root_id, v1::AgentState::Running).await;

    let sends = controls.dispatch_count("send");
    let before = store.snapshot().thread_transcript(&thread_id).len();
    assert_rejected(
        &restart("Too late", &first, vec![]).await,
        v1::IssueCode::StaleTurn,
    );
    let artifact = store
        .upload_artifact(
            "text/plain",
            "note.txt",
            b"note".to_vec(),
            Some(thread_id.clone()),
            None,
        )
        .await
        .unwrap()
        .artifact_ref
        .unwrap();
    assert_rejected(
        &restart("Too late with a file", &first, vec![artifact.clone()]).await,
        v1::IssueCode::StaleTurn,
    );
    assert_eq!(controls.dispatch_count("send"), sends);
    assert_eq!(
        store.snapshot().thread_transcript(&thread_id).len(),
        before,
        "no divider, no message"
    );
    taken(&restart("Turn three", &second, vec![artifact]).await);
    let third = turn_of("Turn three").await;

    ok(&store.stop_agent(&root_id, &third).await.unwrap());
    wait_state(&store, &root_id, v1::AgentState::Stopped).await;
    assert_rejected(
        &restart("After the end", &third, vec![]).await,
        v1::IssueCode::StaleTurn,
    );
    wait_state(&store, &root_id, v1::AgentState::Stopped).await;
    taken(&send_mode(&store, &thread_id, "Without a turn", M::Restart).await);
    wait_state(&store, &root_id, v1::AgentState::Running).await;
}

#[tokio::test]
async fn a_quoted_steer_reaches_only_the_turn_it_expects() {
    use v1::SendDeliveryMode as M;
    let (_client, controls, store) = setup_store().await;
    let (_, root_id, tid) = new_mission(&store, "Expected turn").await;
    let started = send_mode(&store, &tid, "Turn one", M::Auto).await;
    let turn = wait_item(&store, &tid, &rid(&started.result)).await.turn_id;
    wait_state(&store, &root_id, v1::AgentState::Running).await;
    let steer = |expected: Option<&str>| {
        let options = SendOptions {
            expected_turn_id: expected.map(str::to_owned),
            ..opts(M::Steer, false, vec![cite("c-1", "quoted", "")], vec![])
        };
        send_opt(&store, &tid, "Steer with a quote", options)
    };
    let sends = controls.dispatch_count("send");
    let stale = steer(Some("turn-of-someone-else")).await;
    assert_rejected(&stale, v1::IssueCode::StaleTurn);
    assert_eq!(controls.dispatch_count("send"), sends);
    for expected in [Some(turn.as_str()), None] {
        let receipt = steer(expected).await;
        ok(&receipt);
        let item = wait_item(&store, &tid, &rid(&receipt.result)).await;
        assert_eq!((&item.turn_id, item.citations.len()), (&turn, 1));
    }
    ok(&store.stop_agent(&root_id, &turn).await.unwrap());
    wait_state(&store, &root_id, v1::AgentState::Stopped).await;
    assert_rejected(&steer(Some(&turn)).await, v1::IssueCode::StaleTurn);
    assert_rejected(&steer(None).await, v1::IssueCode::GateBlocked);
}
