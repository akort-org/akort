use crate::common;
use akort_daemon_mission::scheduler::{ErrorOutcome, Reaction};
use akort_daemon_runtime::fixture::{at, ids};
use akort_daemon_runtime::server::AkortService;
use akort_proto::v1::{self, RecoveryOutcomeStatus as S};
use akort_rpc::v1::tree_service_server::TreeService;
use common::*;

fn statuses(response: &v1::ResumeAllResponse) -> Vec<(String, S)> {
    response
        .outcomes
        .iter()
        .map(|o| {
            (
                o.lead_id.clone(),
                S::try_from(o.status.expect("status")).expect("known"),
            )
        })
        .collect()
}

fn batch(daemon: &akort_daemon_runtime::daemon::AkortDaemon, id: &str) -> v1::RecoveryBatch {
    daemon
        .read(|s| s.get::<v1::RecoveryBatch>(id).cloned())
        .expect("batch")
}

fn resume(id: &str, key: &str, leads: &[&str]) -> v1::ResumeAllRequest {
    v1::ResumeAllRequest {
        recovery_id: id.into(),
        lead_ids: leads.iter().map(|l| (*l).to_owned()).collect(),
        idempotency_key: key.into(),
    }
}

#[tokio::test]
async fn partial_resume_is_durable_idempotent_and_monotonic() {
    let dir = TestDir::new("recovery");
    let clock = clock();
    let daemon = open_seeded(&dir, clock.clone());

    // Confirmed weekly exhaustion on codex-team cools it; Quality rolls over once (Tier 1).
    let quota = v1::ProviderError {
        class: Some(v1::ErrorClass::MacroQuotaExhausted as i32),
        retry_after_ms: None,
        resets_at: Some(akort_daemon_kernel::clock::ts(at(13, 0))),
        route_ref: None,
        diagnostic_ref: None,
        reason_code: "weekly_cap".into(),
    };
    let outcome = daemon
        .report_provider_error(ids::AGENT_QUALITY, 1, quota.clone())
        .await
        .expect("macro");
    match outcome {
        ErrorOutcome::Applied { reaction, pin } => {
            assert_eq!(reaction, Reaction::CooldownAndRollover);
            let pin = pin.expect("rolled over");
            assert_eq!(
                (pin.account_key.as_str(), pin.generation),
                (ids::ACCOUNT_NORTH, 2)
            );
        }
        ErrorOutcome::Stale => panic!("first report applies"),
    }
    assert_eq!(
        daemon
            .report_provider_error(ids::AGENT_QUALITY, 1, quota)
            .await
            .expect("duplicate"),
        ErrorOutcome::Stale,
        "a duplicate failure report cannot advance the pin twice"
    );

    let paused = daemon
        .recovery_pause(
            "rec-1",
            vec![
                ids::AGENT_MAP_VIEW.into(),
                ids::AGENT_ANDROID_TESTS.into(),
                "agent-sr-1".into(),
            ],
        )
        .await
        .expect("pause");
    assert_eq!((paused.total_leads, paused.unresolved_count), (3, 3));
    let search_rev = daemon.read(|s| {
        s.get::<v1::Mission>(ids::MISSION_SEARCH)
            .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
            .expect("mission")
    });
    let pause = daemon
        .submit(
            &owner(),
            v1::PauseTreeRequest {
                meta: meta(mission(ids::MISSION_SEARCH), search_rev),
            },
        )
        .await
        .expect("pause tree");
    assert_accepted(&pause);

    let key1 = rid();
    let leads = [
        ids::AGENT_ANDROID_TESTS,
        ids::AGENT_MAP_VIEW,
        ids::AGENT_EVENTS,
        "agent-sr-1",
    ];
    let first = daemon
        .resume_all(&owner(), resume("rec-1", &key1, &leads))
        .await
        .expect("resume");
    assert_eq!(
        statuses(&first),
        [
            (
                ids::AGENT_ANDROID_TESTS.into(),
                S::RecoveryOutcomeFailedRetryable
            ),
            (ids::AGENT_MAP_VIEW.into(), S::RecoveryOutcomeResumed),
            (ids::AGENT_EVENTS.into(), S::RecoveryOutcomeSkipped),
            ("agent-sr-1".into(), S::RecoveryOutcomeStillPaused),
        ]
    );
    assert_eq!(
        first.outcomes[0].error_class,
        Some(v1::ErrorClass::MacroQuotaExhausted as i32)
    );
    assert_eq!(first.remaining_unresolved, 2);
    let after_first = batch(&daemon, "rec-1");
    assert_eq!(after_first.unresolved_count, 2);
    assert!(after_first.revision > paused.revision);
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::Agent>(ids::AGENT_MAP_VIEW)
            .and_then(|a| a.state)),
        Some(v1::AgentState::Running as i32)
    );

    // The reply is lost; the same key and selection read the saved attempt without dispatch.
    let replay = daemon
        .resume_all(&owner(), resume("rec-1", &key1, &leads))
        .await
        .expect("replay");
    assert_eq!(replay, first);
    assert_eq!(batch(&daemon, "rec-1").revision, after_first.revision);
    assert_eq!(
        count(&daemon, "SELECT COUNT(*) FROM outbox WHERE kind = 'resume'"),
        1
    );
    let changed = daemon
        .resume_all(
            &owner(),
            resume("rec-1", &key1, &[ids::AGENT_ANDROID_TESTS]),
        )
        .await;
    assert_eq!(
        changed.expect_err("changed selection").code(),
        tonic::Code::AlreadyExists
    );
    assert!(
        daemon
            .resume_all(&owner(), resume("rec-1", &rid(), &[]))
            .await
            .is_err(),
        "empty selection"
    );
    assert!(
        daemon
            .resume_all(
                &owner(),
                resume("rec-1", &rid(), &[ids::AGENT_MAP_VIEW, ids::AGENT_MAP_VIEW])
            )
            .await
            .is_err(),
        "duplicate selection"
    );

    // Continuation pages never mutate.
    let mut token = String::new();
    let mut paged = Vec::new();
    loop {
        let page = daemon
            .list_recovery_outcomes(
                &owner(),
                v1::ListRecoveryOutcomesRequest {
                    recovery_id: "rec-1".into(),
                    idempotency_key: key1.clone(),
                    page: Some(v1::PageRequest {
                        page_size: 1,
                        page_token: token.clone(),
                    }),
                },
            )
            .await
            .expect("page");
        paged.extend(page.outcomes.iter().map(|o| o.lead_id.clone()));
        let info = page.page_info.expect("page info");
        if !info.has_more {
            assert!(info.next_page_token.is_empty());
            break;
        }
        token = info.next_page_token;
    }
    assert_eq!(paged, leads);

    // Restart: the attempt, batch revision and membership are durable.
    shutdown(daemon);
    let daemon = open_seeded(&dir, clock.clone());
    let after_restart = daemon
        .resume_all(&owner(), resume("rec-1", &key1, &leads))
        .await
        .expect("replay after restart");
    assert_eq!(after_restart, first);
    assert_eq!(batch(&daemon, "rec-1"), after_first);

    let service = AkortService::new(daemon.clone());
    let membership = service
        .list_recovery_leads(owner_request(
            &daemon,
            v1::ListRecoveryLeadsRequest {
                recovery_id: "rec-1".into(),
                page: Some(v1::PageRequest {
                    page_size: 2,
                    page_token: String::new(),
                }),
            },
        ))
        .await
        .expect("leads")
        .into_inner();
    assert_eq!(membership.leads.len(), 2);
    assert!(membership.page_info.as_ref().is_some_and(|p| p.has_more));

    // Recovery: quota reset plus green probe, explicit Resume Tree, then retry only unresolved leads.
    clock.set(at(13, 1));
    daemon
        .report_green(ids::ACCOUNT_CODEX_TEAM)
        .await
        .expect("green");
    let search_rev = daemon.read(|s| {
        s.get::<v1::Mission>(ids::MISSION_SEARCH)
            .and_then(|m| m.r#ref.as_ref().map(|r| r.revision))
            .expect("mission")
    });
    let resumed_tree = daemon
        .submit(
            &owner(),
            v1::ResumeTreeRequest {
                meta: meta(mission(ids::MISSION_SEARCH), search_rev),
            },
        )
        .await
        .expect("resume tree");
    assert_accepted(&resumed_tree);
    let key2 = rid();
    let retry = daemon
        .resume_all(
            &owner(),
            resume("rec-1", &key2, &[ids::AGENT_ANDROID_TESTS, "agent-sr-1"]),
        )
        .await
        .expect("retry");
    assert!(
        statuses(&retry)
            .iter()
            .all(|(_, status)| *status == S::RecoveryOutcomeResumed)
    );
    let cleared = batch(&daemon, "rec-1");
    assert_eq!(cleared.unresolved_count, 0);
    assert!(cleared.revision > after_first.revision);

    // The earlier attempt page is an immutable snapshot and never reopens the cleared batch.
    let stale_page = daemon
        .list_recovery_outcomes(
            &owner(),
            v1::ListRecoveryOutcomesRequest {
                recovery_id: "rec-1".into(),
                idempotency_key: key1,
                page: None,
            },
        )
        .await
        .expect("stale page");
    assert_eq!(stale_page.remaining_unresolved, 2);
    assert_eq!(batch(&daemon, "rec-1").unresolved_count, 0);
}

#[tokio::test]
async fn concurrent_devices_never_launch_a_lead_twice() {
    let dir = TestDir::new("recovery-race");
    let daemon = open_seeded(&dir, clock());
    daemon
        .recovery_pause("rec-race", vec![ids::AGENT_EVENTS.into()])
        .await
        .expect("pause");
    let phone = akort_daemon_kernel::identity::Actor::new("owner", "phone");
    let desktop = akort_daemon_kernel::identity::Actor::new("owner", "desktop");
    let (a, b) = tokio::join!(
        daemon.resume_all(&phone, resume("rec-race", &rid(), &[ids::AGENT_EVENTS])),
        daemon.resume_all(&desktop, resume("rec-race", &rid(), &[ids::AGENT_EVENTS])),
    );
    let mut all: Vec<S> = statuses(&a.expect("a"))
        .into_iter()
        .chain(statuses(&b.expect("b")))
        .map(|(_, status)| status)
        .collect();
    all.sort_by_key(|s| *s as i32);
    assert_eq!(all, [S::RecoveryOutcomeResumed, S::RecoveryOutcomeSkipped]);
    assert_eq!(
        count(
            &daemon,
            "SELECT COUNT(*) FROM outbox WHERE intent_key = 'resume:rec-race:agent-events'"
        ),
        1
    );
}
