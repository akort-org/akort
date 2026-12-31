use super::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_detached_terminate_is_not_running_only_on_the_hosts_proof() {
    let scratch = Scratch::new("cx-detached");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let (a, b) = (key("agent-a"), key("agent-b"));
    let (binding_a, la) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (_, lb) = spawn_session(&adapter, &scratch, &b, |b| b).await;

    let detached = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        detached.terminate(&la).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert_eq!(
        scratch
            .adapter(&Arc::new(Recorder::default()))
            .reattach(&a, &binding_a)
            .await,
        Err(ReattachRefused::Absent)
    );
    let uri = lb.control_channel_uri.clone().unwrap();
    std::fs::remove_dir_all(scratch.meta_dir(&uri).join("bindings")).unwrap();
    assert!(
        matches!(
            detached.terminate(&lb).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "a loaded thread whose record is gone is never NotRunning"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attached_terminate_never_turns_an_unlisted_thread_into_absence() {
    let scratch = Scratch::new("cx-unlisted");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let path = record_path(&scratch, &uri, &binding.session_bind_token);
    let original = std::fs::read(&path).unwrap();
    let mut unlisted: serde_json::Value = serde_json::from_slice(&original).unwrap();
    unlisted["thread_id"] = "thread-the-host-no-longer-lists".into();
    std::fs::write(&path, serde_json::to_vec(&unlisted).unwrap()).unwrap();

    assert!(
        matches!(
            adapter.terminate(&launch).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "a held binding whose session the host does not list is never NotRunning"
    );
    std::fs::write(&path, &original).unwrap();
    let fresh = scratch.adapter(&Arc::new(Recorder::default()));
    assert!(
        fresh.reattach(&a, &binding).await.is_ok(),
        "no unbound record was written"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_rpc_error_after_creation_never_proves_absence() {
    let scratch = Scratch::new("cx-starterr");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter_with(&recorder, |config| {
        config
            .env
            .insert("MOCK_START_ERROR_AFTER_CREATE".into(), "1".into());
    });
    let agent = key("agent-a");
    let spec = scratch.spec();
    let binding = SessionBinding::fresh(adapter.prepare(&agent, &spec).await.unwrap());
    let uri = binding.control_channel_uri.clone().unwrap();
    assert!(matches!(
        adapter.spawn(&agent, &spec, &binding).await,
        Err(PoolError::Launch(detail)) if detail.contains("internal error after registration")
    ));
    let marker = socket_dir(&uri).join("omit-thread-list");
    let created = std::fs::read_to_string(&marker).unwrap();

    assert_eq!(
        scratch.adapter(&recorder).reattach(&agent, &binding).await,
        Err(ReattachRefused::Mismatch),
        "an unlisted thread after an ambiguous RPC error is held, never absent"
    );
    std::fs::remove_file(&marker).unwrap();
    let live = scratch
        .adapter(&recorder)
        .reattach(&agent, &binding)
        .await
        .unwrap();
    assert_eq!(live.launch.external_session_id, created);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_whose_embedded_token_mismatches_is_never_absence() {
    let scratch = Scratch::new("cx-foreign");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding_a, la) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (_, lb) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    assert_eq!(
        adapter.terminate(&lb).await,
        Ok(TerminateOutcome::NotRunning)
    );
    let uri = la.control_channel_uri.clone().unwrap();
    let foreign = std::fs::read(record_path(&scratch, &uri, &lb.session_bind_token)).unwrap();
    std::fs::write(record_path(&scratch, &uri, &la.session_bind_token), foreign).unwrap();

    let detached = scratch.adapter(&Arc::new(Recorder::default()));
    assert!(
        matches!(
            detached.terminate(&la).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "another token's unbound record never proves this one gone"
    );
    assert_eq!(
        scratch
            .adapter(&Arc::new(Recorder::default()))
            .reattach(&a, &binding_a)
            .await,
        Err(ReattachRefused::Mismatch)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loaded_thread_without_its_binding_record_is_never_absent() {
    let scratch = Scratch::new("cx-norecord");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    std::fs::remove_dir_all(scratch.meta_dir(&uri).join("bindings")).unwrap();

    assert!(
        matches!(
            adapter.terminate(&launch).await,
            Err(PoolError::BindingMismatch(_))
        ),
        "an unbind the host cannot confirm never reports NotRunning"
    );
    let fresh = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        fresh.reattach(&a, &binding).await,
        Err(ReattachRefused::Mismatch),
        "the host still runs a thread tagged with the token"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminate_unbinds_one_session_and_resume_reloads_its_thread() {
    let scratch = Scratch::new("cx-term");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (binding_a, la) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (binding_b, lb) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = la.control_channel_uri.clone().unwrap();
    assert_eq!(lb.control_channel_uri.as_deref(), Some(uri.as_str()));
    let pid = host_pid_in(&scratch.meta_dir(&uri)).unwrap();

    assert_eq!(
        adapter.terminate(&la).await,
        Ok(TerminateOutcome::NotRunning)
    );
    assert!(
        mock_alive(pid),
        "terminate must never stop the agent's host"
    );
    assert!(
        adapter
            .deliver_turn(&la, &turn(&attempt("gone"), "gone"))
            .await
            .is_err()
    );
    assert!(matches!(
        adapter.reconcile_turn(&la, "intent-gone").await,
        TurnReconcile::Unknown(_)
    ));
    adapter
        .deliver_turn(&lb, &turn(&attempt("b"), "b lives"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-b").await, TurnOutcome::Completed);

    let fresh = scratch.adapter(&Arc::new(Recorder::default()));
    assert_eq!(
        fresh.reattach(&a, &binding_a).await,
        Err(ReattachRefused::Absent),
        "a verified unbind leaves the live host without the token"
    );
    assert!(fresh.reattach(&a, &binding_b).await.is_ok());
    drop(fresh);

    let prepared = adapter.prepare(&a, &scratch.spec()).await.unwrap();
    let resumed_binding = SessionBinding {
        session_gen: 2,
        ..SessionBinding::fresh(prepared)
    };
    let resumed = adapter
        .resume(
            &a,
            &scratch.spec(),
            &la.external_session_id,
            &resumed_binding,
        )
        .await
        .unwrap();
    resumed_binding
        .check(RuntimeClass::Multiplexed, &resumed)
        .unwrap();
    assert_eq!(resumed.external_session_id, la.external_session_id);
    let back = attempt("back");
    let accepted: TurnAccepted = adapter
        .deliver_turn(&resumed, &turn(&back, "back again"))
        .await
        .unwrap();
    assert_eq!(recorder.settled("turn-back").await, TurnOutcome::Completed);
    assert_eq!(
        adapter.reconcile_turn(&resumed, "intent-back").await,
        TurnReconcile::Accepted(accepted)
    );
    assert!(matches!(
        adapter.reconcile_turn(&resumed, "intent-other").await,
        TurnReconcile::Unknown(_)
    ));
    let prepared = adapter.prepare(&a, &scratch.spec()).await.unwrap();
    let lost = SessionBinding {
        session_gen: 3,
        ..SessionBinding::fresh(prepared)
    };
    let missing = adapter
        .resume(&a, &scratch.spec(), "no-such-thread", &lost)
        .await;
    assert!(
        matches!(missing, Err(PoolError::ResumeUnsupported(_))),
        "{missing:?}"
    );
    assert!(
        adapter.spawn(&a, &scratch.spec(), &lost).await.is_ok(),
        "handoff fallback spawns on the same binding"
    );
    assert_eq!(scratch.host_dirs().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminate_with_a_running_turn_reports_no_terminal() {
    let scratch = Scratch::new("cx-term-open");
    let recorder = Arc::new(Recorder::default());
    let adapter = scratch.adapter(&recorder);
    let a = key("agent-a");
    let (_, launch) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let (_, _keep_alive) = spawn_session(&adapter, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let pid = host_pid_in(&scratch.meta_dir(&uri)).unwrap();
    let open = attempt("open");
    adapter
        .deliver_turn(&launch, &turn(&open, "slow stream"))
        .await
        .unwrap();
    recorder.first_text("turn-open").await;
    // Terminate only unsubscribes and joins the pump; the shared host keeps running the turn.
    adapter.terminate(&launch).await.unwrap();
    assert!(mock_alive(pid));
    assert_eq!(recorder.settles_of("turn-open"), 0);
    assert!(requests(&uri, "turn/interrupt").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_turn_status_is_never_terminal() {
    let scratch = Scratch::new("cx-status");
    let a = key("agent-a");
    let first_recorder = Arc::new(Recorder::default());
    let first = scratch.adapter(&first_recorder);
    let (binding, launch) = spawn_session(&first, &scratch, &a, |b| b).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let (weird, after) = (attempt("weird"), attempt("after"));
    first
        .deliver_turn(&launch, &turn(&weird, "status:mystery"))
        .await
        .unwrap();
    first
        .deliver_turn(&launch, &turn(&after, "plain"))
        .await
        .unwrap();
    assert_eq!(
        first_recorder.settled("turn-after").await,
        TurnOutcome::Completed
    );
    assert_eq!(
        first_recorder.settles_of("turn-weird"),
        0,
        "the unknown status ended nothing"
    );
    let weird_id = first.turn_identity(&launch, &weird).await.unwrap();
    assert_eq!(
        first.cancel_provider_turn(&launch, &weird, &weird_id).await,
        CancelOutcome::Unknown
    );
    drop(first);

    let recorder = Arc::new(Recorder::default());
    let reopened = scratch.adapter(&recorder);
    reopened.reattach(&a, &binding).await.unwrap();
    assert!(matches!(
        reopened
            .resume_tracking(&launch, &weird, Some(&weird_id))
            .await,
        Err(PoolError::Launch(_))
    ));
    assert_eq!(reopened.turn_identity(&launch, &weird).await, None);
    assert_eq!(
        reopened
            .cancel_provider_turn(&launch, &weird, &weird_id)
            .await,
        CancelOutcome::Unknown
    );
    assert!(requests(&uri, "turn/interrupt").is_empty());
    assert_eq!(recorder.settles_of("turn-weird"), 0);
}
