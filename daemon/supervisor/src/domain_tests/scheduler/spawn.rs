use akort_daemon_kernel::staging::target_key;
use akort_daemon_mission::scheduler::test_support::mission_active_agent_count;

use super::*;

#[tokio::test]
async fn implement_slice_cap_boundaries() {
    let dir = std::env::temp_dir().join(format!("akort-slice-cap-{}", uuid::Uuid::now_v7()));
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    for (owned, action, fits) in [
        (0, v1::SpawnAction::Implement, false),
        (1, v1::SpawnAction::Implement, true),
        (4, v1::SpawnAction::Implement, true),
        (5, v1::SpawnAction::Implement, false),
        (5, v1::SpawnAction::Fanout, true),
    ] {
        assert_eq!(implement_slice_fits(owned), (1..=4).contains(&owned));
        let request = spawn_request("implementer", owned, action);
        let expected = request.owned_files.clone();
        let decision = daemon
            .host(move |tx| spawn(tx, &request))
            .await
            .expect("host");
        match decision {
            Ok(_) => {
                assert!(fits, "{owned} files via {action:?} must be rejected");
                assert!(
                    daemon.read(|s| s
                        .internal
                        .agents
                        .values()
                        .any(|meta| meta.owned_files == expected)),
                    "the spawn record keeps the structured owned_files"
                );
            }
            Err(rejection) => {
                assert!(!fits, "{owned} files via {action:?}: {rejection:?}");
                assert_eq!(rejection.code(), Some(IssueCode::SliceTooLarge));
                assert_eq!(rejection.issue().blocker_count, Some(owned as u64));
            }
        }
    }
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn delegate_custom_requires_a_configured_non_canonical_role() {
    let dir = std::env::temp_dir().join(format!("akort-custom-role-{}", uuid::Uuid::now_v7()));
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    let attempt = |role_key: &'static str| {
        let request = spawn_request(role_key, 0, v1::SpawnAction::DelegateCustom);
        let daemon = daemon.clone();
        async move {
            daemon
                .host(move |tx| spawn(tx, &request).map(|_| ()))
                .await
                .expect("host")
                .map_err(|rejection| rejection.code())
        }
    };
    assert_eq!(attempt("custom_role").await, Err(Some(IssueCode::NotFound)));
    assert_eq!(attempt("lead").await, Err(Some(IssueCode::InvalidArgument)));
    daemon
        .host(|tx| {
            crate::storage::set_meta(tx.sql, "role.config.custom_role", "{}")
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("configure custom role");
    assert_eq!(attempt("custom_role").await, Ok(()));
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

async fn staged_batch_count(daemon: &AkortDaemon) -> i64 {
    daemon
        .host(|tx| {
            tx.sql
                .query_row("SELECT COUNT(*) FROM staged_batches", [], |row| row.get(0))
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("count staged batches")
}

async fn put_wave(daemon: &AkortDaemon, id: &'static str, parent: &'static str, sealed: bool) {
    daemon
        .host(move |tx| {
            let r#ref = Some(tx.make_ref("waves", id, 1));
            tx.put(v1::Wave {
                r#ref,
                parent_id: parent.into(),
                generation: 7,
                sealed,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("put wave");
}

#[tokio::test]
async fn denied_spawn_writes_nothing_and_wave_placement_is_guarded() {
    let (daemon, dir) = seeded_daemon("spawn-denied");
    put_wave(&daemon, "wave-open", ids::AGENT_COORDINATOR, false).await;
    put_wave(&daemon, "wave-foreign", ids::AGENT_CLIENT, false).await;
    let snapshot = || {
        daemon.read(|s| {
            (
                s.tables.agents.len(),
                s.tables.queue_items.len(),
                s.internal.staged_bindings.len(),
            )
        })
    };
    let with = |wave: Option<&str>, generation: Option<u64>, text: String| {
        let mut request = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
        request.wave_id = wave.map(str::to_owned);
        request.expected_wave_generation = generation;
        request.task_text = Some(text);
        request
    };
    let mut both = with(None, None, "task".into());
    both.task_ref = Some(v1::Ref {
        kind: STAGED_BATCH_KIND.into(),
        id: "task-x".into(),
        ..Default::default()
    });
    let denied = [
        (
            with(Some("wave-missing"), None, "t".into()),
            IssueCode::NotFound,
        ),
        (
            with(Some("wave-foreign"), None, "t".into()),
            IssueCode::PermissionDenied,
        ),
        (
            with(Some("wave-open"), Some(6), "t".into()),
            IssueCode::RevisionConflict,
        ),
        (
            with(Some(ids::WAVE_03), None, "t".into()),
            IssueCode::GateBlocked,
        ),
        (
            with(None, None, "x".repeat(MAX_SPAWN_TASK_TEXT + 1)),
            IssueCode::InvalidArgument,
        ),
        (both, IssueCode::InvalidArgument),
    ];
    let before = (snapshot(), staged_batch_count(&daemon).await);
    for (request, code) in denied {
        let receipt = submit_spawn(&daemon, request).await;
        assert_eq!(rejected_with(&receipt), Some(code), "{receipt:?}");
        assert_eq!((snapshot(), staged_batch_count(&daemon).await), before);
    }
    let placed = submit_spawn(&daemon, with(Some("wave-open"), Some(7), "t".into())).await;
    assert_eq!(rejected_with(&placed), None, "{placed:?}");
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn inline_task_text_is_staged_and_queued_to_the_child() {
    let (daemon, dir) = seeded_daemon("spawn-inline");
    let before = staged_batch_count(&daemon).await;
    let mut request = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
    request.task_text = Some("inline task body".into());
    let receipt = submit_spawn(&daemon, request).await;
    assert_eq!(rejected_with(&receipt), None, "{receipt:?}");
    let child = receipt.result.expect("child ref").id;
    assert_eq!(staged_batch_count(&daemon).await, before + 1);
    let queued = daemon.read(|s| thread_queue(s, &child));
    assert_eq!(queued, vec!["inline task body".to_owned()]);
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn spawn_task_ref_queues_one_initial_message_and_never_orphans() {
    use crate::daemon::Actor;
    let dir = std::env::temp_dir().join(format!("akort-task-ref-{}", uuid::Uuid::now_v7()));
    let daemon = crate::domain_tests::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    let owner = Actor::owner();
    let spawn_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        mission_id: Some(ids::MISSION_LIVE.into()),
        ..Default::default()
    };
    let stage = |actor: Actor, target: v1::Target| {
        let daemon = daemon.clone();
        async move {
            let request = stage_task(target, "do the thing");
            let task = v1::Ref {
                kind: STAGED_BATCH_KIND.into(),
                id: request.batch_id.clone(),
                ..Default::default()
            };
            let receipt = daemon.submit(&actor, request).await.expect("stage");
            assert_ne!(
                phase(&receipt),
                Some(v1::ReceiptPhase::Rejected),
                "{receipt:?}"
            );
            task
        }
    };
    let spawn_with = |task: v1::Ref, owned: usize, action: v1::SpawnAction| {
        let mut request = spawn_request("implementer", owned, action);
        request.meta.as_mut().expect("meta").client_request_id = uuid::Uuid::now_v7().to_string();
        request.meta.as_mut().expect("meta").device_id = "desktop-local".into();
        request.task_ref = Some(task);
        request
    };
    let snapshot = |task_id: String| {
        daemon.read(move |s| {
            (
                s.tables.agents.len(),
                s.tables.queue_items.len(),
                s.internal
                    .staged_bindings
                    .get(&task_id)
                    .map(|b| b.target_key.clone()),
            )
        })
    };

    let other_target = v1::Target {
        mission_id: Some(ids::MISSION_SEARCH.into()),
        ..spawn_target.clone()
    };
    let denied = [
        (
            stage(owner.clone(), spawn_target.clone()).await,
            5,
            v1::SpawnAction::Implement,
            v1::IssueCode::SliceTooLarge,
        ),
        (
            stage(owner.clone(), other_target).await,
            1,
            v1::SpawnAction::Implement,
            v1::IssueCode::PermissionDenied,
        ),
        (
            stage(
                Actor::owner_with("someone-else", "desktop-local"),
                spawn_target.clone(),
            )
            .await,
            1,
            v1::SpawnAction::Implement,
            v1::IssueCode::PermissionDenied,
        ),
    ];
    for (task, owned, action, code) in denied {
        let before = snapshot(task.id.clone());
        let receipt = daemon
            .submit(&owner, spawn_with(task.clone(), owned, action))
            .await
            .expect("submit");
        assert_eq!(
            phase(&receipt),
            Some(v1::ReceiptPhase::Rejected),
            "{receipt:?}"
        );
        assert_eq!(
            receipt.issue.as_ref().and_then(|i| i.code),
            Some(code as i32),
            "{receipt:?}"
        );
        assert_eq!(snapshot(task.id), before, "denied spawn left an orphan");
    }

    let task = stage(owner.clone(), spawn_target.clone()).await;
    let receipt = daemon
        .submit(
            &owner,
            spawn_with(task.clone(), 1, v1::SpawnAction::Implement),
        )
        .await
        .expect("spawn");
    assert_ne!(
        phase(&receipt),
        Some(v1::ReceiptPhase::Rejected),
        "{receipt:?}"
    );
    let child = receipt.result.expect("child ref").id;
    let (thread, queued) = daemon.read({
        let child = child.clone();
        move |s| {
            let thread = s.tables.agents[&child].thread_id.clone();
            let queued: Vec<v1::QueueItem> = s
                .tables
                .queue_items
                .values()
                .filter(|item| item.thread_id == thread)
                .cloned()
                .collect();
            (thread, queued)
        }
    });
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert_eq!(
        queued[0].message_ref.as_ref().map(|r| r.id.as_str()),
        Some(task.id.as_str())
    );
    assert_eq!(queued[0].text_preview, "do the thing");
    let child_target = v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        thread_id: Some(thread),
        entity_id: Some(child.clone()),
        ..Default::default()
    };
    assert_eq!(snapshot(task.id.clone()).2, Some(target_key(&child_target)));

    let promoted = daemon
        .submit(
            &owner,
            v1::SteerRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: uuid::Uuid::now_v7().to_string(),
                    target: Some(child_target),
                    device_id: "desktop-local".into(),
                    ..Default::default()
                }),
                turn_id: format!("turn-{child}-1"),
                method: Some(v1::SteerMethod::SendNow as i32),
                message_ref: None,
                promote_item_id: Some(ref_id(&queued[0].r#ref)),
            },
        )
        .await
        .expect("steer");
    assert_ne!(
        phase(&promoted),
        Some(v1::ReceiptPhase::Rejected),
        "{promoted:?}"
    );
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn spawn_enforces_mission_active_agent_cap_and_recovers_after_stop() {
    let (daemon, dir) = seeded_daemon("mission-active-cap");
    // Spawn one warm reviewer first so we can prove warm slot reuse still succeeds at the cap.
    let mut review_req = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
    let mission_id = review_req
        .meta
        .as_ref()
        .and_then(|m| m.target.as_ref())
        .and_then(|t| t.mission_id.clone())
        .expect("spawn target mission_id");
    let initial_active = daemon.read(|state| mission_active_agent_count(state, &mission_id));
    assert!(
        initial_active < MAX_ACTIVE_AGENTS_PER_MISSION,
        "seeded mission already at cap ({initial_active})"
    );
    review_req.lane_id = ids::NODE_MAP_VIEW.into();
    review_req.head_sha = "sha-cap-1".into();
    review_req.review_slot_id = "slot-cap-reuse".into();
    review_req.task_text = Some("Round 1 review".into());
    let review_receipt = submit_spawn(&daemon, review_req).await;
    assert_eq!(rejected_with(&review_receipt), None, "{review_receipt:?}");
    let reviewer_id = review_receipt.result.expect("reviewer ref").id;

    // Fill the remaining active slots up to MAX_ACTIVE_AGENTS_PER_MISSION.
    let mut spawned = Vec::new();
    let active_after_review = daemon.read(|state| mission_active_agent_count(state, &mission_id));
    for idx in active_after_review..MAX_ACTIVE_AGENTS_PER_MISSION {
        let mut req = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
        req.task_text = Some(format!("cap filler {idx}"));
        let receipt = submit_spawn(&daemon, req).await;
        assert_eq!(
            rejected_with(&receipt),
            None,
            "slot {idx} should succeed: {receipt:?}"
        );
        spawned.push(receipt.result.expect("child ref").id);
    }
    assert_eq!(
        daemon.read(|state| mission_active_agent_count(state, &mission_id)),
        MAX_ACTIVE_AGENTS_PER_MISSION
    );

    // Next brand-new spawn must be rejected fail-closed with GateBlocked + blocker_count.
    let mut overflow = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
    overflow.task_text = Some("should be blocked by cap".into());
    let blocked = submit_spawn(&daemon, overflow).await;
    assert_eq!(
        rejected_with(&blocked),
        Some(IssueCode::GateBlocked),
        "{blocked:?}"
    );
    assert_eq!(
        blocked.issue.as_ref().and_then(|i| i.blocker_count),
        Some(MAX_ACTIVE_AGENTS_PER_MISSION)
    );

    // Reusing the warm reviewer slot does not allocate a new agent, so it stays allowed at cap.
    let mut reuse_req = fresh_spawn("reviewer", 0, v1::SpawnAction::RequestReview);
    reuse_req.lane_id = ids::NODE_MAP_VIEW.into();
    reuse_req.head_sha = "sha-cap-2".into();
    reuse_req.review_slot_id = "slot-cap-reuse".into();
    reuse_req.task_text = Some("Round 2 review".into());
    let reused = submit_spawn(&daemon, reuse_req).await;
    assert_eq!(rejected_with(&reused), None, "{reused:?}");
    assert_eq!(reused.result.expect("reused reviewer").id, reviewer_id);

    // Stopping one active agent frees a slot and unblocks a subsequent spawn.
    let victim = spawned.pop().expect("at least one spawned implementer");
    let stop_receipt = daemon
        .submit(
            &crate::daemon::Actor::owner(),
            v1::StopAgentRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: uuid::Uuid::now_v7().to_string(),
                    device_id: "desktop-local".into(),
                    target: Some(v1::Target {
                        environment_id: ids::ENV_LOCAL.into(),
                        entity_id: Some(victim),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .await
        .expect("stop agent");
    assert_eq!(
        phase(&stop_receipt),
        Some(v1::ReceiptPhase::Completed),
        "{stop_receipt:?}"
    );
    assert_eq!(
        daemon.read(|state| mission_active_agent_count(state, &mission_id)),
        MAX_ACTIVE_AGENTS_PER_MISSION - 1
    );

    let mut recovered = fresh_spawn("implementer", 1, v1::SpawnAction::Implement);
    recovered.task_text = Some("spawn after slot released".into());
    let ok = submit_spawn(&daemon, recovered).await;
    assert_eq!(rejected_with(&ok), None, "{ok:?}");
    assert_eq!(
        daemon.read(|state| mission_active_agent_count(state, &mission_id)),
        MAX_ACTIVE_AGENTS_PER_MISSION
    );

    let _ = std::fs::remove_dir_all(dir);
}
