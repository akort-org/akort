use super::*;

use akort_client::v1::event::Change;
use akort_daemon_harness::hibernation::Hibernator;
use akort_daemon_harness::memory::FakeSampler;
use akort_daemon_harness::runner::PoolRunner;
use akort_daemon_harness::settle::TurnLedger;
use akort_daemon_kernel::identity::Actor;
use akort_daemon_kernel::session::{RuntimeClass, SessionKey};
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
use akort_providers::pool::{FakeAdapter, LaunchSpec};
use akort_providers::registry::RuntimeTable;
use akort_rpc::v1::event_stream_service_client::EventStreamServiceClient;
use tokio_stream::StreamExt;

const FAILED: Option<i32> = Some(v1::ScheduledTaskRunStatus::Failed as i32);

struct TestLaunchSpecs;

impl LaunchSpecSource for TestLaunchSpecs {
    fn launch_spec(
        &self,
        _: &akort_daemon_kernel::state::DaemonState,
        _: &SessionKey,
    ) -> Result<LaunchSpec, WorkspaceError> {
        Ok(LaunchSpec::default())
    }
}

async fn mint_coordinator_actor(daemon: &AkortDaemon, agent_id: &str, mission_id: &str) -> Actor {
    let aid = agent_id.to_owned();
    let mid = mission_id.to_owned();
    let (owner_epoch, pin_generation) = daemon
        .host(move |tx| {
            let mut agent = tx.get::<v1::Agent>(&aid).cloned().expect("agent");
            agent.role_key = "root".to_owned();
            tx.put(agent);
            let pin_gen = tx.get::<v1::Pin>(&aid).map_or(1, |p| p.generation.max(1));
            if tx.get::<v1::Pin>(&aid).is_none() {
                tx.put(v1::Pin {
                    r#ref: Some(tx.make_ref("pins", &aid, 1)),
                    agent_id: aid.clone(),
                    generation: pin_gen,
                    account_key: ids::ACCOUNT_CLAUDE_TEAM.to_owned(),
                    route: Some(v1::RouteTarget {
                        environment_id: tx.env.to_owned(),
                        harness_key: "claude".to_owned(),
                        model_key: ids::MODEL_CLAUDE_OPUS.to_owned(),
                        pool_key: ids::POOL_CLAUDE.to_owned(),
                        effort_key: None,
                        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                    }),
                    ..Default::default()
                });
            }
            let owner_epoch = tx
                .state()
                .internal
                .missions
                .get(&mid)
                .map_or(1, |m| m.owner_epoch);
            Ok((owner_epoch, pin_gen))
        })
        .await
        .expect("host")
        .expect("prepare coordinator");
    let minted = McpTokenAuthority::new()
        .expect("authority")
        .mint_agent_token(
            daemon,
            MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: "root".into(),
                mission_id: mission_id.into(),
                owner_epoch,
                pin_generation,
            },
        )
        .await
        .expect("mint token");
    Actor::agent(
        minted.token_id,
        agent_id,
        "root",
        mission_id,
        owner_epoch,
        pin_generation,
    )
}

fn agent_meta(actor: &Actor) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: rid(),
        target: Some(local()),
        expected_revision: 0,
        device_id: actor.device.clone(),
    })
}

#[tokio::test]
async fn same_project_coordinator_denied_cross_mission_schedule_mutation_delete_and_run_now() {
    let dir = TestDir::new("sched-p1-1-cross-mission");
    let clock = Arc::new(ManualClock::new(base_time()));
    let daemon = open_seeded(&dir, clock);

    let (mission_a, root_a) = seed_live_mission(&daemon, ids::PROJECT_ATLAS).await;
    let (mission_b, root_b) = seed_live_mission(&daemon, ids::PROJECT_ATLAS).await;
    let coord_a = mint_coordinator_actor(&daemon, &root_a, &mission_a).await;
    let coord_b = mint_coordinator_actor(&daemon, &root_b, &mission_b).await;

    let mut req = upsert_req(
        "Mission B schedule",
        "orig prompt",
        interval_trigger(60_000),
    );
    req.bound_mission_id = Some(mission_b.clone());
    let task_id = create_task(&daemon, req).await;

    // Mission A coordinator cannot update prompt, unbind, delete, or run-now Mission B's schedule.
    let upsert_for = |actor: &Actor| v1::UpsertScheduledTaskRequest {
        meta: agent_meta(actor),
        scheduled_task_id: Some(task_id.clone()),
        ..Default::default()
    };
    let deny = |r: Result<v1::Receipt, tonic::Status>, msg| {
        assert_eq!(r.expect_err(msg).code(), tonic::Code::PermissionDenied);
    };
    let mut hijack = upsert_for(&coord_a);
    hijack.prompt = Some("hijack mission B".to_owned());
    deny(daemon.submit(&coord_a, hijack).await, "update prompt");

    let mut unbind = upsert_for(&coord_a);
    unbind.clear_bound_mission = true;
    deny(daemon.submit(&coord_a, unbind).await, "clear_bound_mission");

    let run_a = v1::RunScheduledTaskNowRequest {
        meta: agent_meta(&coord_a),
        scheduled_task_id: task_id.clone(),
    };
    deny(daemon.submit(&coord_a, run_a).await, "run_now");

    let del_a = v1::DeleteScheduledTaskRequest {
        meta: agent_meta(&coord_a),
        scheduled_task_id: task_id.clone(),
    };
    deny(daemon.submit(&coord_a, del_a).await, "delete");

    // Mission B's own coordinator can update and run-now its bound schedule.
    let mut legit = upsert_for(&coord_b);
    legit.prompt = Some("legit update".to_owned());
    assert_accepted(&daemon.submit(&coord_b, legit).await.expect("update"));
    assert_eq!(get_task(&daemon, &task_id).prompt, "legit update");

    let run_b = v1::RunScheduledTaskNowRequest {
        meta: agent_meta(&coord_b),
        scheduled_task_id: task_id.clone(),
    };
    assert_accepted(&daemon.submit(&coord_b, run_b).await.expect("run_now"));
    assert_eq!(get_task(&daemon, &task_id).run_count, 1);

    shutdown(daemon);
}

async fn submit_patch(
    daemon: &AkortDaemon,
    scheduled_task_id: &str,
    configure: impl FnOnce(&mut v1::UpsertScheduledTaskRequest),
) -> v1::Receipt {
    let mut req = v1::UpsertScheduledTaskRequest {
        meta: meta(local(), 0),
        scheduled_task_id: Some(scheduled_task_id.to_owned()),
        ..Default::default()
    };
    configure(&mut req);
    submit_upsert(daemon, req).await
}

async fn submit_run_now(daemon: &AkortDaemon, scheduled_task_id: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::RunScheduledTaskNowRequest {
                meta: meta(local(), 0),
                scheduled_task_id: scheduled_task_id.to_owned(),
            },
        )
        .await
        .expect("submit run_scheduled_task_now")
}

async fn submit_delete(daemon: &AkortDaemon, scheduled_task_id: &str) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::DeleteScheduledTaskRequest {
                meta: meta(local(), 0),
                scheduled_task_id: scheduled_task_id.to_owned(),
            },
        )
        .await
        .expect("submit delete_scheduled_task")
}

async fn open_sync_stream(
    daemon: &Arc<AkortDaemon>,
    channel: tonic::transport::Channel,
    interest_id: &str,
    collection: &str,
    target: v1::Target,
) -> (
    tokio::sync::mpsc::Sender<v1::ClientFrame>,
    tonic::Streaming<v1::ServerFrame>,
) {
    let mut events_rpc = EventStreamServiceClient::with_interceptor(channel, owner_auth(daemon));
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.send(v1::ClientFrame {
        frame: Some(v1::client_frame::Frame::Subscribe(v1::SubscribeRequest {
            interest_id: interest_id.to_owned(),
            generation: 1,
            target: Some(target),
            collection: collection.to_owned(),
            filter: String::new(),
            after_cursor: Some(0),
            stream_epoch: Some(daemon.stream_epoch().to_owned()),
            ..Default::default()
        })),
    })
    .await
    .expect("send subscribe");
    let stream = events_rpc
        .sync_events(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await
        .expect("open sync_events")
        .into_inner();
    (tx, stream)
}

async fn next_frame(
    stream: &mut tonic::Streaming<v1::ServerFrame>,
    deadline: tokio::time::Instant,
) -> Option<v1::server_frame::Frame> {
    tokio::time::timeout_at(deadline, stream.next())
        .await
        .expect("stream frame timeout")
        .expect("stream open")
        .expect("frame ok")
        .frame
}

#[tokio::test]
async fn exhausted_once_and_recurring_limits_rearm_and_past_disabled_once_rejected() {
    let dir = TestDir::new("sched-p1-2-limits");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    // P2 F1012: creating a new disabled Once task in the past is rejected.
    let mut past_disabled = upsert_req(
        "Past disabled once",
        "nope",
        once_trigger((t0 - chrono::Duration::seconds(10)).timestamp_millis()),
    );
    past_disabled.enabled = Some(false);
    assert_rejected(
        &submit_upsert(&daemon, past_disabled).await,
        v1::IssueCode::InvalidArgument,
    );

    // Run a future Once task early -> resume before original deadline is rejected and never re-fires.
    let orig_deadline = t0 + chrono::Duration::hours(2);
    let once_id = create_task(
        &daemon,
        upsert_req(
            "Early once",
            "ping",
            once_trigger(orig_deadline.timestamp_millis()),
        ),
    )
    .await;
    assert_accepted(&submit_run_now(&daemon, &once_id).await);
    assert_eq!(get_task(&daemon, &once_id).run_count, 1);
    assert!(!get_task(&daemon, &once_id).enabled);

    assert_rejected(
        &submit_patch(&daemon, &once_id, |r| r.enabled = Some(true)).await,
        v1::IssueCode::InvalidArgument,
    );
    assert_rejected(
        &submit_run_now(&daemon, &once_id).await,
        v1::IssueCode::InvalidArgument,
    );

    // Explicit new future Once trigger replacement rearms cleanly (run_count = 0) and fires once.
    let new_deadline = t0 + chrono::Duration::hours(3);
    let rearmed = submit_patch(&daemon, &once_id, |r| {
        r.trigger = Some(once_trigger(new_deadline.timestamp_millis()));
        r.enabled = Some(true);
    })
    .await;
    assert_accepted(&rearmed);
    let armed_task = get_task(&daemon, &once_id);
    assert_eq!(armed_task.run_count, 0);
    assert!(armed_task.enabled);
    assert_eq!(
        armed_task.next_run_at_ms,
        Some(new_deadline.timestamp_millis())
    );

    clock.set(new_deadline);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    let fired_again = get_task(&daemon, &once_id);
    assert_eq!(fired_again.run_count, 1);
    assert!(!fired_again.enabled);
    assert_eq!(run_due(&daemon, clock.now()).await, 0);

    // Lowering max_iterations to run_count auto-disables and blocks subsequent automatic runs.
    let mut rec_req = upsert_req("Capped recurring", "tick", interval_trigger(60_000));
    rec_req.max_iterations = Some(5);
    let rec_id = create_task(&daemon, rec_req).await;
    let t1 = new_deadline + chrono::Duration::minutes(1);
    clock.set(t1);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    assert_eq!(get_task(&daemon, &rec_id).run_count, 1);

    // Lowering max_iterations with explicit enabled=true is rejected.
    let reject_lower = submit_patch(&daemon, &rec_id, |r| {
        r.max_iterations = Some(1);
        r.enabled = Some(true);
    })
    .await;
    assert_rejected(&reject_lower, v1::IssueCode::InvalidArgument);

    // Lowering max_iterations without enabled=true auto-disables and blocks future runs.
    let lower_ok = submit_patch(&daemon, &rec_id, |r| r.max_iterations = Some(1)).await;
    assert_accepted(&lower_ok);
    let lowered = get_task(&daemon, &rec_id);
    assert!(!lowered.enabled);
    assert_eq!(lowered.next_run_at_ms, None);

    clock.set(t1 + chrono::Duration::minutes(5));
    assert_eq!(run_due(&daemon, clock.now()).await, 0);

    // Exhausted recurring task cannot be resumed or run-now until max_iterations is raised or cleared.
    assert_rejected(
        &submit_patch(&daemon, &rec_id, |r| r.enabled = Some(true)).await,
        v1::IssueCode::InvalidArgument,
    );
    assert_rejected(
        &submit_run_now(&daemon, &rec_id).await,
        v1::IssueCode::InvalidArgument,
    );

    let raised = submit_patch(&daemon, &rec_id, |r| {
        r.max_iterations = Some(2);
        r.enabled = Some(true);
    })
    .await;
    assert_accepted(&raised);
    assert!(get_task(&daemon, &rec_id).enabled);

    clock.advance(chrono::Duration::minutes(1));
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    assert_eq!(get_task(&daemon, &rec_id).run_count, 2);
    assert!(!get_task(&daemon, &rec_id).enabled);

    // Clearing max_iterations also allows resuming cleanly.
    let cleared = submit_patch(&daemon, &rec_id, |r| {
        r.clear_max_iterations = true;
        r.enabled = Some(true);
    })
    .await;
    assert_accepted(&cleared);
    assert!(get_task(&daemon, &rec_id).enabled);

    shutdown(daemon);
}

#[tokio::test]
async fn unroutable_project_and_bound_mission_fail_cleanly_without_orphans() {
    let dir = TestDir::new("sched-p1-3-unroutable");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_plain(&dir, ids::ENV_LOCAL, clock.clone());
    daemon
        .host(|tx| {
            tx.put(v1::Project {
                r#ref: Some(tx.make_ref("projects", ids::PROJECT_ATLAS, 1)),
                name: "Unroutable".to_owned(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed project");

    let fresh_id = create_task(
        &daemon,
        upsert_req("Unroutable fresh", "ping", interval_trigger(60_000)),
    )
    .await;

    let t1 = t0 + chrono::Duration::minutes(1);
    clock.set(t1);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);

    let fresh = get_task(&daemon, &fresh_id);
    assert_eq!(fresh.run_count, 1);
    assert_eq!(fresh.last_run_status, FAILED);
    assert_eq!(fresh.last_run_mission_id, None);
    assert_eq!(
        fresh.next_run_at_ms,
        Some((t1 + chrono::Duration::minutes(1)).timestamp_millis())
    );
    assert!(
        fresh
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("route"))
    );
    assert_eq!(daemon.read(|s| s.rows::<v1::Mission>().len()), 0);
    assert_eq!(daemon.read(|s| s.rows::<v1::Agent>().len()), 0);
    assert_eq!(count(&daemon, "SELECT COUNT(*) FROM outbox"), 0);

    // Unpinned bound mission also fails cleanly without enqueuing a wake.
    let (bound_mid, bound_root) = seed_live_mission(&daemon, ids::PROJECT_ATLAS).await;
    let mut bound_req = upsert_req("Unroutable bound", "ping", interval_trigger(60_000));
    bound_req.bound_mission_id = Some(bound_mid);
    let bound_id = create_task(&daemon, bound_req).await;

    let t2 = t1 + chrono::Duration::minutes(1);
    clock.set(t2);
    assert_eq!(run_due(&daemon, clock.now()).await, 2);
    let bound = get_task(&daemon, &bound_id);
    assert_eq!(bound.last_run_status, FAILED);
    assert_eq!(bound.last_run_mission_id, None);
    assert_eq!(outbox_send_count(&daemon, &bound_root), 0);

    shutdown(daemon);
}

#[tokio::test]
async fn routable_fresh_schedule_delivers_prompt_through_pool_runner() {
    let dir = TestDir::new("sched-p1-3-pool-runner");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let id = create_task(
        &daemon,
        upsert_req(
            "Routable fresh",
            "deliver scheduled prompt end-to-end",
            interval_trigger(60_000),
        ),
    )
    .await;

    clock.set(t0 + chrono::Duration::minutes(1));
    assert_eq!(run_due(&daemon, clock.now()).await, 1);

    let task = get_task(&daemon, &id);
    assert_eq!(task.last_run_status, SUCCEEDED);
    let mission_id = task.last_run_mission_id.expect("created mission id");
    let root_id = get_mission(&daemon, &mission_id).root_id;
    let pin = daemon
        .read(|s| s.get::<v1::Pin>(&root_id).cloned())
        .expect("fresh scheduled root must have a route pin");
    let harness_key = pin
        .route
        .as_ref()
        .map(|r| r.harness_key.clone())
        .expect("pin route");
    assert!(!harness_key.is_empty());

    let adapter_key: &'static str = match harness_key.as_str() {
        "claude" => "claude",
        "codex" => "codex",
        "antigravity" => "antigravity",
        "opencode" => "opencode",
        "local_v1" => "local_v1",
        other => panic!("unexpected pinned harness_key: {other}"),
    };
    let adapter = Arc::new(FakeAdapter::new(
        adapter_key,
        RuntimeClass::PerSessionSubprocess,
    ));
    let registry = RuntimeTable::empty().with(adapter.clone());
    let hibernator = Arc::new(
        Hibernator::new(
            daemon.clone(),
            Arc::new(FakeSampler::new(10.0)),
            clock,
            Arc::new(akort_daemon_containment::process::ProcfsHost),
        )
        .with_registry(&registry)
        .with_launch_specs(Arc::new(TestLaunchSpecs)),
    );
    let runner = PoolRunner::new(
        daemon.clone(),
        &registry,
        hibernator,
        Arc::new(TurnLedger::new(daemon.clone())),
    );
    let report = daemon
        .drain_agent_outbox(&runner)
        .await
        .expect("drain outbox");
    assert!(
        report.settled >= 1 && report.failed == 0,
        "expected settled delivery, got {report:?}"
    );

    let delivered_prompt = adapter
        .delivered_turns()
        .into_iter()
        .any(|turn| turn.text.contains("deliver scheduled prompt end-to-end"));
    assert!(
        delivered_prompt,
        "fake adapter must receive the scheduled prompt"
    );

    shutdown(daemon);
}

#[tokio::test]
async fn draining_for_update_blocks_run_due_and_leaves_due_once_untouched() {
    let dir = TestDir::new("sched-p1-4-drain");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let fire_at = t0 + chrono::Duration::minutes(1);
    let id = create_task(
        &daemon,
        upsert_req("Due once", "ping", once_trigger(fire_at.timestamp_millis())),
    )
    .await;

    daemon.set_draining_for_update(true);
    clock.set(fire_at + chrono::Duration::seconds(30));
    assert_eq!(run_due(&daemon, clock.now()).await, 0);
    let still_pending = get_task(&daemon, &id);
    assert_eq!(still_pending.run_count, 0);
    assert!(still_pending.enabled);
    assert_eq!(
        still_pending.next_run_at_ms,
        Some(fire_at.timestamp_millis())
    );

    daemon.set_draining_for_update(false);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    assert_eq!(get_task(&daemon, &id).run_count, 1);

    shutdown(daemon);
}

async fn start_grpc_server(
    daemon: &Arc<AkortDaemon>,
) -> (
    std::net::SocketAddr,
    tonic::transport::Channel,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<Result<(), akort_daemon_kernel::error::DaemonError>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(akort_daemon_runtime::server::serve_with_shutdown(
        listener,
        daemon.clone(),
        async {
            let _ = stopped.await;
        },
    ));
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
        .expect("endpoint")
        .connect()
        .await
        .expect("connect");
    (addr, channel, stop, server)
}

async fn finish_grpc_test(
    stop: tokio::sync::oneshot::Sender<()>,
    server: tokio::task::JoinHandle<Result<(), akort_daemon_kernel::error::DaemonError>>,
    daemon: Arc<AkortDaemon>,
) {
    let _ = stop.send(());
    server.await.expect("join").expect("serve");
    shutdown(daemon);
}

#[tokio::test]
async fn live_grpc_max_size_schedule_and_canonical_weekdays_round_trip() {
    let dir = TestDir::new("sched-p1-7-maxsize");
    let device = "desktop-local".to_owned();
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_clock(clock())
            .with_atlas_seed()
            .with_account_providers(akort_daemon_harness::test_support::account_port())
            .with_trusted_local_device(Some(device.clone())),
    )
    .expect("open daemon");

    let (addr, channel, stop, server) = start_grpc_server(&daemon).await;
    let mut rpc = ScheduleServiceClient::with_interceptor(channel, owner_auth(&daemon));

    let auth = GrpcAuth::new("owner", &device, daemon.owner_session_token());
    let connected = connect_with_auth(
        BackendMode::parse(&format!("grpc://{addr}")).expect("mode"),
        Some(auth),
    )
    .await
    .expect("connect client");
    let store = AkortStore::new(
        connected.client,
        DeviceScope {
            environment_id: ids::ENV_LOCAL.to_owned(),
            principal_id: "principal-owner".to_owned(),
            device_id: device,
        },
    );
    store.open_environment_interest();
    store.start();
    until_store(&store, live_env).await;

    // Max-size prompt (32 KiB) + max title (200 B) + max valid cron (128 B) + long IANA tz.
    let max_title = "T".repeat(akort_proto::MAX_SCHEDULE_TITLE_BYTES);
    let max_prompt = "P".repeat(akort_proto::MAX_SCHEDULE_PROMPT_BYTES);
    let mut max_cron = (0..40).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    max_cron.push_str(" * * * *");
    assert!(max_cron.len() <= akort_proto::MAX_SCHEDULE_CRON_BYTES);
    let long_tz = "America/Argentina/ComodRivadavia";
    let created = rpc
        .upsert_scheduled_task(upsert_req(
            &max_title,
            &max_prompt,
            cron_trigger(&max_cron, long_tz),
        ))
        .await
        .expect("upsert max-size")
        .into_inner();
    assert_accepted(&created);
    let max_id = created.result.expect("ref").id;

    let tid = max_id.clone();
    let snap = until_store(&store, move |s| s.scheduled_tasks.contains_key(&tid)).await;
    assert_eq!(
        snap.scheduled_tasks[&max_id].title.len(),
        akort_proto::MAX_SCHEDULE_TITLE_BYTES
    );
    assert_eq!(
        snap.scheduled_tasks[&max_id].prompt.len(),
        akort_proto::MAX_SCHEDULE_PROMPT_BYTES
    );
    assert_eq!(snap.rejected_malformed_events, 0);

    // Oversized weekdays (> 7) rejected; valid unsorted/duped weekdays canonicalized on storage.
    let bad_weekdays = rpc
        .upsert_scheduled_task(upsert_req(
            "Bad weekdays",
            "nope",
            fixed_time_trigger("09:00", vec![0, 1, 2, 3, 4, 5, 6, 0], "UTC"),
        ))
        .await
        .expect("oversized weekdays rpc")
        .into_inner();
    assert_rejected(&bad_weekdays, v1::IssueCode::InvalidArgument);

    let canon_resp = rpc
        .upsert_scheduled_task(upsert_req(
            "Canonical weekdays",
            "ok",
            fixed_time_trigger("09:00", vec![5, 1, 3, 1], "UTC"),
        ))
        .await
        .expect("canonical weekdays rpc")
        .into_inner();
    assert_accepted(&canon_resp);
    let canon_id = canon_resp.result.expect("ref").id;
    let cid = canon_id.clone();
    let snap2 = until_store(&store, move |s| s.scheduled_tasks.contains_key(&cid)).await;
    match snap2.scheduled_tasks[&canon_id]
        .trigger
        .as_ref()
        .and_then(|t| t.kind.as_ref())
    {
        Some(v1::scheduled_task_trigger::Kind::FixedTime(ft)) => {
            assert_eq!(ft.weekdays, vec![1, 3, 5]);
        }
        other => panic!("unexpected trigger: {other:?}"),
    }

    store.close();
    finish_grpc_test(stop, server, daemon).await;
}

#[tokio::test]
async fn project_scoped_sync_events_filters_schedule_upserts_and_deletions() {
    let dir = TestDir::new("sched-p1-8-project-sync");
    let daemon = open_seeded(&dir, clock());

    // Pre-existing tasks for replay filtering: one in Atlas, one in Beacon.
    let atlas_replay_id = create_task(
        &daemon,
        upsert_req("Atlas replay", "p1", interval_trigger(60_000)),
    )
    .await;
    let mut beacon_replay_req = upsert_req("Beacon replay", "p2", interval_trigger(60_000));
    beacon_replay_req.project_id = Some(ids::PROJECT_BEACON.to_owned());
    let beacon_replay_id = create_task(&daemon, beacon_replay_req).await;

    let (_addr, channel, stop, server) = start_grpc_server(&daemon).await;
    let (tx, mut stream) = open_sync_stream(
        &daemon,
        channel,
        "sched-atlas",
        "scheduled_tasks",
        v1::Target {
            environment_id: ids::ENV_LOCAL.to_owned(),
            project_id: Some(ids::PROJECT_ATLAS.to_owned()),
            ..Default::default()
        },
    )
    .await;

    // Drain replay until CaughtUp: must see Atlas task and NEVER Beacon task.
    let mut replayed_ids = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match next_frame(&mut stream, deadline).await {
            Some(v1::server_frame::Frame::Delta(d)) => {
                if let Some(Change::ScheduledTask(t)) = d.event.and_then(|e| e.change) {
                    assert_eq!(
                        t.project_id,
                        ids::PROJECT_ATLAS,
                        "cross-project replay leak"
                    );
                    replayed_ids.push(t.id);
                }
            }
            Some(v1::server_frame::Frame::CaughtUp(_)) => break,
            _ => {}
        }
    }
    assert_eq!(replayed_ids, vec![atlas_replay_id.clone()]);

    // Live mutations: create + delete in Beacon, then create + delete in Atlas.
    let mut beacon_live_req = upsert_req("Beacon live", "p2", interval_trigger(60_000));
    beacon_live_req.project_id = Some(ids::PROJECT_BEACON.to_owned());
    let beacon_live_id = create_task(&daemon, beacon_live_req).await;
    for bid in [beacon_replay_id, beacon_live_id] {
        assert_accepted(&submit_delete(&daemon, &bid).await);
    }

    let atlas_live_id = create_task(
        &daemon,
        upsert_req("Atlas live", "p1", interval_trigger(60_000)),
    )
    .await;
    assert_accepted(&submit_delete(&daemon, &atlas_live_id).await);

    let mut live_upserts = Vec::new();
    let mut live_deletes = Vec::new();
    let live_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while live_deletes.is_empty() {
        if let Some(v1::server_frame::Frame::Delta(d)) =
            next_frame(&mut stream, live_deadline).await
        {
            match d.event.and_then(|e| e.change) {
                Some(Change::ScheduledTask(t)) => {
                    assert_eq!(t.project_id, ids::PROJECT_ATLAS, "cross-project live leak");
                    live_upserts.push(t.id);
                }
                Some(Change::Deleted(r)) => {
                    assert_eq!(
                        r.id, atlas_live_id,
                        "received unexpected deletion for non-Atlas task {}",
                        r.id
                    );
                    live_deletes.push(r.id);
                }
                _ => {}
            }
        }
    }
    assert_eq!(live_upserts, vec![atlas_live_id.clone()]);
    assert_eq!(live_deletes, vec![atlas_live_id]);

    drop(tx);
    finish_grpc_test(stop, server, daemon).await;
}

#[tokio::test]
async fn stop_rx_blocks_due_once_tasks_before_daemon_shutdown() {
    let dir = TestDir::new("sched-r2-p1-1-stop-rx");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());

    let fire_at = t0 + chrono::Duration::minutes(1);
    let fire_ms = fire_at.timestamp_millis();
    let id_a = create_task(
        &daemon,
        upsert_req("Once A", "prompt A", once_trigger(fire_ms)),
    )
    .await;
    let id_b = create_task(
        &daemon,
        upsert_req("Once B", "prompt B", once_trigger(fire_ms)),
    )
    .await;

    clock.set(fire_at + chrono::Duration::seconds(10));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    stop_tx.send(true).expect("signal stop");

    let run = schedule_loop::run_due_with_stop;
    assert_eq!(run(&daemon, clock.now(), &stop_rx).await, 0);
    let loop_handle = tokio::spawn(schedule_loop::run_scheduled_tasks_loop(
        daemon.clone(),
        daemon.schedule_notify(),
        stop_rx.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(2), loop_handle)
        .await
        .expect("loop exit timeout")
        .expect("loop join");

    for id in [&id_a, &id_b] {
        let task = get_task(&daemon, id);
        assert!(task.enabled, "stopped run must leave one-shot enabled");
        assert_eq!(task.run_count, 0, "stopped run must not fire due one-shot");
        assert_eq!(task.next_run_at_ms, Some(fire_ms));
    }

    let (_live_tx, live_rx) = tokio::sync::watch::channel(false);
    assert_eq!(run(&daemon, clock.now(), &live_rx).await, 2);
    shutdown(daemon);
}

#[tokio::test]
async fn rearmed_bound_once_uses_unique_wake_key_and_preserves_second_prompt() {
    let dir = TestDir::new("sched-r2-p1-2-wake-key");
    let t0 = base_time();
    let clock = Arc::new(ManualClock::new(t0));
    let daemon = open_seeded(&dir, clock.clone());
    let (mission_id, root_id) = seed_live_mission(&daemon, ids::PROJECT_ATLAS).await;

    let t1 = t0 + chrono::Duration::minutes(1);
    let mut req = upsert_req(
        "Bound once",
        "first prompt",
        once_trigger(t1.timestamp_millis()),
    );
    req.bound_mission_id = Some(mission_id);
    let task_id = create_task(&daemon, req).await;

    clock.set(t1);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);
    let after_first = get_task(&daemon, &task_id);
    assert_eq!(
        (after_first.run_count, after_first.last_run_status),
        (1, SUCCEEDED)
    );

    let t2 = t1 + chrono::Duration::minutes(5);
    let rearm = submit_patch(&daemon, &task_id, |r| {
        r.prompt = Some("second prompt".to_owned());
        r.trigger = Some(once_trigger(t2.timestamp_millis()));
        r.enabled = Some(true);
    })
    .await;
    assert_accepted(&rearm);

    clock.set(t2);
    assert_eq!(run_due(&daemon, clock.now()).await, 1);

    let inbox = daemon.read(|s| {
        s.internal
            .agents
            .get(&root_id)
            .map(|m| m.system_inbox.clone())
            .unwrap_or_default()
    });
    assert_eq!(inbox.len(), 2, "both prompts must remain in system_inbox");
    assert_eq!(
        (inbox[0].text.as_str(), inbox[1].text.as_str()),
        ("first prompt", "second prompt")
    );
    assert_ne!(inbox[0].key, inbox[1].key, "wake keys must not collide");

    let texts = root_transcript_texts(&daemon, &root_id);
    assert!(
        texts.iter().any(|t| t == "first prompt") && texts.iter().any(|t| t == "second prompt")
    );
    shutdown(daemon);
}

#[tokio::test]
async fn project_and_mission_scoped_sync_events_delivers_agent_deltas() {
    let dir = TestDir::new("sched-r2-p1-3-agent-sync");
    let daemon = open_seeded(&dir, clock());
    let (mission_id, root_id) = seed_live_mission(&daemon, ids::PROJECT_ATLAS).await;

    let (_addr, channel, stop, server) = start_grpc_server(&daemon).await;
    let (tx, mut stream) = open_sync_stream(
        &daemon,
        channel,
        "tree",
        "agents",
        v1::Target {
            environment_id: ids::ENV_LOCAL.to_owned(),
            project_id: Some(ids::PROJECT_ATLAS.to_owned()),
            mission_id: Some(mission_id),
            ..Default::default()
        },
    )
    .await;

    let mut replayed_agents = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match next_frame(&mut stream, deadline).await {
            Some(v1::server_frame::Frame::Delta(d)) => {
                if let Some(Change::Agent(agent)) = d.event.and_then(|e| e.change) {
                    replayed_agents.push(agent.r#ref.expect("agent ref").id);
                }
            }
            Some(v1::server_frame::Frame::CaughtUp(_)) => break,
            _ => {}
        }
    }
    assert_eq!(replayed_agents, vec![root_id.clone()]);

    let rid_mut = root_id.clone();
    daemon
        .host(move |tx| {
            let mut agent = tx.get::<v1::Agent>(&rid_mut).cloned().expect("agent");
            agent.title = "Updated Coordinator".to_owned();
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("update agent");

    let live_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut updated_title = None;
    while updated_title.is_none() {
        if let Some(v1::server_frame::Frame::Delta(d)) =
            next_frame(&mut stream, live_deadline).await
            && let Some(Change::Agent(agent)) = d.event.and_then(|e| e.change)
            && agent.r#ref.as_ref().map(|r| r.id.as_str()) == Some(root_id.as_str())
        {
            updated_title = Some(agent.title);
        }
    }
    assert_eq!(updated_title.as_deref(), Some("Updated Coordinator"));

    drop(tx);
    finish_grpc_test(stop, server, daemon).await;
}
