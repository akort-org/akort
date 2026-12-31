use super::*;

#[test]
fn drain_admission_lets_agents_finish_turns_but_launches_nothing() {
    let owner = Actor::owner();
    let agent = Actor::agent("tok", "agent-1", "worker", "m-1", 1, 1);
    assert!(admitted_while_draining("CancelUpdateRequest", &owner));
    assert!(!admitted_while_draining("CreateMissionRequest", &owner));
    assert!(!admitted_while_draining("ApplyUpdateRequest", &owner));
    assert!(admitted_while_draining("MarkDoneRequest", &agent));
    assert_eq!(<v1::SpawnRequest as Command>::METHOD, "SpawnRequest");
    assert!(DRAIN_REFUSED_LAUNCHES.contains(&<v1::RunScheduledTaskNowRequest as Command>::METHOD));
    for launch in DRAIN_REFUSED_LAUNCHES {
        assert!(!admitted_while_draining(launch, &agent), "{launch}");
    }
}

#[tokio::test]
async fn schedule_commands_wake_schedule_notify_and_shutdown_wakes_waiters() {
    let dir = TempDir::new("sched-notify");
    let daemon = open_seeded(&dir);
    let notify = daemon.schedule_notify();
    let env = daemon.environment_id().to_owned();
    let meta = || {
        Some(v1::CommandMeta {
            client_request_id: uuid::Uuid::now_v7().to_string(),
            device_id: "desktop-local".to_owned(),
            target: Some(v1::Target {
                environment_id: env.clone(),
                ..Default::default()
            }),
            expected_revision: 0,
        })
    };

    let wake = notify.notified();
    tokio::pin!(wake);
    wake.as_mut().enable();
    let created = daemon
        .submit(
            &Actor::owner(),
            v1::UpsertScheduledTaskRequest {
                meta: meta(),
                project_id: Some(fixture::ids::PROJECT_ATLAS.to_owned()),
                title: Some("Hourly check".to_owned()),
                prompt: Some("Check status".to_owned()),
                trigger: Some(v1::ScheduledTaskTrigger {
                    kind: Some(v1::scheduled_task_trigger::Kind::Interval(
                        v1::IntervalTrigger { every_ms: 60_000 },
                    )),
                }),
                enabled: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("upsert");
    assert!(receipt_accepted(&created));
    tokio::time::timeout(std::time::Duration::from_secs(2), wake)
        .await
        .expect("upsert wakes schedule_notify");
    let task_id = created.result.expect("ref").id;

    let wake = notify.notified();
    tokio::pin!(wake);
    wake.as_mut().enable();
    let ran = daemon
        .submit(
            &Actor::owner(),
            v1::RunScheduledTaskNowRequest {
                meta: meta(),
                scheduled_task_id: task_id.clone(),
            },
        )
        .await
        .expect("run now");
    assert!(receipt_accepted(&ran));
    tokio::time::timeout(std::time::Duration::from_secs(2), wake)
        .await
        .expect("run_now wakes schedule_notify");

    let wake = notify.notified();
    tokio::pin!(wake);
    wake.as_mut().enable();
    let deleted = daemon
        .submit(
            &Actor::owner(),
            v1::DeleteScheduledTaskRequest {
                meta: meta(),
                scheduled_task_id: task_id,
            },
        )
        .await
        .expect("delete");
    assert!(receipt_accepted(&deleted));
    tokio::time::timeout(std::time::Duration::from_secs(2), wake)
        .await
        .expect("delete wakes schedule_notify");

    let wake = notify.notified();
    tokio::pin!(wake);
    wake.as_mut().enable();
    daemon.shutdown();
    tokio::time::timeout(std::time::Duration::from_secs(2), wake)
        .await
        .expect("shutdown wakes schedule_notify");
}

#[tokio::test]
async fn a_draining_daemon_refuses_new_work_but_still_takes_cancel_update() {
    let dir = TempDir::new("draining");
    let daemon = open_seeded(&dir);
    daemon.set_draining_for_update(true);
    let refused = daemon
        .submit(&Actor::owner(), v1::UpsertProjectRequest::default())
        .await
        .expect_err("draining refuses new work");
    assert_eq!(refused.code(), tonic::Code::Unavailable);
    assert_eq!(refused.message(), DRAINING_FOR_UPDATE);
    let cancel = daemon
        .submit(&Actor::owner(), v1::CancelUpdateRequest::default())
        .await
        .expect_err("an empty cancel is invalid");
    assert_ne!(
        cancel.message(),
        DRAINING_FOR_UPDATE,
        "cancel reaches validation"
    );
    daemon.set_draining_for_update(false);
    let reopened = daemon
        .submit(&Actor::owner(), v1::UpsertProjectRequest::default())
        .await
        .expect_err("an empty request is still invalid");
    assert_ne!(reopened.message(), DRAINING_FOR_UPDATE);
    daemon.shutdown();
}

#[tokio::test]
async fn only_an_accepted_apply_wakes_the_activation_dispatcher() {
    let dir = TempDir::new("apply-notify");
    let daemon = open_seeded(&dir);
    let receipt = |phase: v1::ReceiptPhase| v1::Receipt {
        phase: Some(phase as i32),
        ..Default::default()
    };
    let actor = Actor::owner();
    let woke = || async {
        tokio::time::timeout(
            std::time::Duration::ZERO,
            daemon.activation_notify().notified(),
        )
        .await
        .is_ok()
    };
    for apply_target in [None, Some(v1::UpdateApplyTarget::Daemon as i32)] {
        let apply = v1::ApplyUpdateRequest {
            apply_target,
            ..Default::default()
        };
        let settle = |phase| {
            let hook = apply.settled_hook(&daemon, &actor).expect("a hook");
            hook(&receipt(phase));
        };
        settle(v1::ReceiptPhase::Rejected);
        assert!(!woke().await, "a rejected apply never dispatches");
        settle(v1::ReceiptPhase::Accepted);
        assert!(woke().await, "an accepted intent wakes the dispatcher");
    }

    let target = v1::Target {
        environment_id: daemon.environment_id().to_owned(),
        ..Default::default()
    };
    let desktop_only = v1::ApplyUpdateRequest {
        meta: cmd_meta(&actor, target, 0),
        version: "9.0.0".into(),
        apply_target: Some(v1::UpdateApplyTarget::DesktopOnly as i32),
        ..Default::default()
    };
    let refused = daemon.submit(&actor, desktop_only).await.expect("receipt");
    assert_eq!(refused.phase, Some(v1::ReceiptPhase::Rejected as i32));
    assert!(
        !woke().await,
        "a refused desktop-only apply never dispatches"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn the_desktop_attach_probe_and_resume_all_fail_closed_during_an_update() {
    let dir = TempDir::new("attach-fence");
    let daemon = open_seeded(&dir);
    let owner = Actor::owner();
    let listed = daemon
        .list_environments(&owner, v1::ListEnvironmentsRequest::default())
        .await
        .expect("an idle daemon lists environments");
    assert!(!listed.rows.is_empty());

    daemon.set_draining_for_update(true);
    for refused in [
        daemon
            .list_environments(&owner, v1::ListEnvironmentsRequest::default())
            .await
            .map(drop),
        daemon
            .resume_all(&owner, v1::ResumeAllRequest::default())
            .await
            .map(drop),
    ] {
        let refused = refused.expect_err("draining refuses");
        assert_eq!(refused.code(), tonic::Code::Unavailable);
        assert_eq!(refused.message(), DRAINING_FOR_UPDATE);
    }
    daemon
        .read_update_status(&owner, v1::GetUpdateStatusRequest::default())
        .await
        .expect("update status stays readable while draining");
    daemon.set_draining_for_update(false);

    let guard = akort_daemon_updater::updater::activate::acquire_update_lock(
        &dir.0,
        update_lock_state(&dir.0),
    )
    .expect("activation holds the update lock");
    let locked = daemon
        .list_environments(&owner, v1::ListEnvironmentsRequest::default())
        .await
        .expect_err("a held update lock refuses the attach");
    assert_eq!(locked.code(), tonic::Code::Unavailable);
    guard.clear().expect("clear");
    daemon
        .list_environments(&owner, v1::ListEnvironmentsRequest::default())
        .await
        .expect("attach works again once the activation is gone");
    daemon.shutdown();
}

#[tokio::test]
async fn a_command_admitted_before_the_drain_cannot_commit_after_it() {
    let dir = TempDir::new("drain-in-writer");
    let daemon = open_seeded(&dir);
    let (release, parked) = park_writer(&daemon).await;
    let queued = arm_enqueue_probe(&daemon);
    let submitted = tokio::spawn({
        let (daemon, owner) = (daemon.clone(), Actor::owner());
        async move {
            let request = mint_request(&owner, "default");
            daemon.submit(&owner, request).await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(30), queued)
        .await
        .expect("bounded")
        .expect("the command passed the early drain check and queued");
    daemon.set_draining_for_update(true);
    release.send(()).expect("release writer");
    parked.await.expect("parked job");
    let refused = submitted
        .await
        .expect("join")
        .expect_err("the writer re-checks the drain");
    assert_eq!(refused.code(), tonic::Code::Unavailable);
    assert_eq!(refused.message(), DRAINING_FOR_UPDATE);
    daemon.shutdown();
}

#[tokio::test]
async fn an_update_resumes_only_sessions_it_found_live_and_drained() {
    use crate::daemon::test_support::{handle, key, seed};
    use akort_daemon_mission::harness::session_store::HandleState;
    let dir = TempDir::new("resume-candidates");
    let daemon = open_seeded(&dir);
    let warm = key("agent-warm", "claude", "a");
    let parked_before = key("agent-parked", "claude", "b");
    let hosted = key("agent-hosted", "codex", "c");
    let lost = key("agent-lost", "claude", "d");
    seed(&daemon, handle(&warm, HandleState::Warm)).await;
    seed(&daemon, handle(&parked_before, HandleState::Hibernated)).await;
    seed(&daemon, handle(&lost, HandleState::Warm)).await;
    let mut host = handle(&hosted, HandleState::Warm);
    host.control_channel_uri = Some("unix:///host.sock".into());
    host.session_bind_token = Some("bind-1".into());
    seed(&daemon, host).await;

    let before: Vec<String> = daemon
        .collect_active_resume_entries()
        .await
        .unwrap()
        .into_iter()
        .map(|entry| entry.agent_id)
        .collect();
    assert_eq!(before, ["agent-hosted", "agent-lost", "agent-warm"]);

    let candidates = daemon.collect_update_resume_candidates().await.unwrap();
    assert_eq!(candidates.per_session, [lost.clone(), warm.clone()]);
    assert_eq!(candidates.hosted, std::slice::from_ref(&hosted));
    let mut drained = handle(&warm, HandleState::Hibernated);
    drained.session_gen = 2;
    seed(&daemon, drained).await;
    seed(&daemon, handle(&lost, HandleState::RecoveryHold)).await;

    let entries = daemon
        .resume_entries_after_drain(&candidates)
        .await
        .unwrap();
    let summary: Vec<_> = entries
        .iter()
        .map(|entry| {
            (
                entry.agent_id.as_str(),
                entry.hibernated,
                entry.session_bind_token.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            ("agent-hosted", false, Some("bind-1")),
            ("agent-warm", true, None),
        ],
        "a session hibernated before the update and one the drain lost are never resumed"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn the_drain_waits_for_running_turns_until_its_deadline() {
    use crate::daemon::test_support::seed_agent;
    let dir = TempDir::new("drain-turns");
    let daemon = open_seeded(&dir);
    seed_agent(&daemon, "agent-busy", v1::AgentState::Running).await;
    let agents: std::collections::BTreeSet<String> = ["agent-busy".to_owned()].into();
    assert!(
        !daemon
            .wait_turns_settled(
                &agents,
                tokio::time::Instant::now() + std::time::Duration::from_millis(50)
            )
            .await,
        "a running turn outlives a short grace"
    );
    let settled = tokio::spawn({
        let (daemon, agents) = (daemon.clone(), agents.clone());
        async move {
            daemon
                .wait_turns_settled(
                    &agents,
                    tokio::time::Instant::now() + std::time::Duration::from_secs(30),
                )
                .await
        }
    });
    seed_agent(&daemon, "agent-busy", v1::AgentState::Waiting).await;
    assert!(
        settled.await.expect("join"),
        "the settled turn's commit wakes the drain"
    );
    daemon.shutdown();
}
