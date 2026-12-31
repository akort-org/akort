use super::*;

fn requesting(world: &World, model: &str) -> LaunchSpec {
    LaunchSpec {
        model: Some(model.into()),
        ..world.spec()
    }
}

#[tokio::test]
async fn the_agent_reported_model_is_usage_before_the_settle_never_the_requested_one() {
    for flag in ["--model-config=gemini-3-pro", "--model-legacy=gemini-3-pro"] {
        let world = World::new("model");
        let adapter = world.adapter(&[flag]);
        let key = key("agent-a");
        let spec = requesting(&world, "requested-model");
        let prepared = adapter.prepare(&key, &spec).await.unwrap();
        let binding = SessionBinding::fresh(prepared);
        let session = adapter.spawn(&key, &spec, &binding).await.unwrap();
        adapter
            .deliver_turn(&session, &turn("run", "hello"))
            .await
            .unwrap();
        assert_eq!(
            world.recorder.settled("agent-a", "run").await,
            TurnOutcome::Completed
        );
        let usage = world.recorder.usage_of("run");
        assert_eq!(usage.len(), 1, "{flag}: {usage:?}");
        let call = usage[0].call.clone().unwrap();
        assert_eq!(
            (call.call_key.as_str(), call.model_key.as_str()),
            ("run", "gemini-3-pro"),
            "{flag}"
        );
        assert_eq!(
            usage[0].session,
            Some(key.sample_session(binding.session_gen))
        );
    }
}

#[tokio::test]
async fn an_agent_that_names_no_model_reports_no_usage() {
    let world = World::new("nomodel");
    let adapter = world.adapter(&[]);
    let key = key("agent-a");
    let spec = requesting(&world, "requested-model");
    let prepared = adapter.prepare(&key, &spec).await.unwrap();
    let session = adapter
        .spawn(&key, &spec, &SessionBinding::fresh(prepared))
        .await
        .unwrap();
    adapter
        .deliver_turn(&session, &turn("run", "hello"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "run").await,
        TurnOutcome::Completed
    );
    assert!(world.recorder.usage.lock().is_empty());
}

#[tokio::test]
async fn a_mid_session_model_change_is_the_model_the_next_answers_report() {
    let world = World::new("setmodel");
    let adapter = world.adapter(&["--model-config=gemini-3-pro"]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    for (intent, text) in [
        ("before", "hello"),
        ("switch", "SETMODEL:gemini-4-neon"),
        ("after", "hello again"),
    ] {
        adapter
            .deliver_turn(&session, &turn(intent, text))
            .await
            .unwrap();
        assert_eq!(
            world.recorder.settled("agent-a", intent).await,
            TurnOutcome::Completed
        );
    }
    assert_eq!(world.recorder.models_of("before"), ["gemini-3-pro"]);
    assert_eq!(world.recorder.models_of("switch"), ["gemini-4-neon"]);
    assert_eq!(world.recorder.models_of("after"), ["gemini-4-neon"]);
}

#[tokio::test]
async fn a_loaded_session_reports_the_model_its_load_named() {
    let world = World::new("loadmodel");
    let adapter = world.adapter(&["--load-session", "--model-legacy=gemini-3-pro"]);
    let (_, first) = launch(&adapter, &world, "agent-a").await;
    adapter.terminate(&first).await.unwrap();
    let binding = rebind(&adapter, &world, "agent-a").await;
    let resumed = adapter
        .resume(
            &key("agent-a"),
            &world.spec(),
            &first.external_session_id,
            &binding,
        )
        .await
        .unwrap();
    adapter
        .deliver_turn(&resumed, &turn("after-load", "again"))
        .await
        .unwrap();
    assert_eq!(
        world.recorder.settled("agent-a", "after-load").await,
        TurnOutcome::Completed
    );
    let usage = world.recorder.usage_of("after-load");
    assert_eq!(world.recorder.models_of("after-load"), ["gemini-3-pro"]);
    assert_eq!(
        usage[0].session,
        Some(key("agent-a").sample_session(binding.session_gen))
    );
}

async fn run_turns(
    adapter: &AntigravityAcp,
    world: &World,
    session: &SessionLaunch,
    turns: &[(&str, &str)],
) {
    for (intent, text) in turns {
        adapter
            .deliver_turn(session, &turn(intent, text))
            .await
            .unwrap();
        assert_eq!(
            world.recorder.settled("agent-a", intent).await,
            TurnOutcome::Completed
        );
    }
}

#[tokio::test]
async fn a_config_snapshot_without_a_model_withdraws_it_and_stops_usage() {
    let world = World::new("clearmodel");
    let adapter = world.adapter(&["--model-config=gemini-3-pro"]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    run_turns(
        &adapter,
        &world,
        &session,
        &[
            ("before", "hello"),
            ("clear", "CLEARMODEL"),
            ("after", "hello again"),
        ],
    )
    .await;
    assert_eq!(world.recorder.models_of("before"), ["gemini-3-pro"]);
    assert!(world.recorder.usage_of("clear").is_empty());
    assert!(world.recorder.usage_of("after").is_empty());
}

#[tokio::test]
async fn a_model_switch_written_right_behind_session_new_is_the_first_prompts_model() {
    let world = World::new("postnew");
    let adapter = world.adapter(&[
        "--model-config=gemini-3-pro",
        "--post-new-model=gemini-4-neon",
    ]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    run_turns(&adapter, &world, &session, &[("first", "hello")]).await;
    assert_eq!(world.recorder.models_of("first"), ["gemini-4-neon"]);
}

#[tokio::test]
async fn a_model_switch_written_right_behind_a_prompt_answer_applies_only_to_the_next() {
    let world = World::new("postreply");
    let adapter = world.adapter(&["--model-config=gemini-3-pro"]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    run_turns(
        &adapter,
        &world,
        &session,
        &[
            ("switch", "POST_REPLY_SETMODEL:gemini-4-neon"),
            ("next", "hello"),
        ],
    )
    .await;
    assert_eq!(world.recorder.models_of("switch"), ["gemini-3-pro"]);
    assert_eq!(world.recorder.models_of("next"), ["gemini-4-neon"]);
}

#[tokio::test]
async fn a_model_switch_after_output_mid_turn_reports_both_models_before_the_settle() {
    let world = World::new("midturn");
    let adapter = world.adapter(&["--model-config=gemini-3-pro"]);
    let (_, session) = launch(&adapter, &world, "agent-a").await;
    run_turns(
        &adapter,
        &world,
        &session,
        &[
            ("switch", "MIDTURN_SETMODEL:gemini-4-neon"),
            ("next", "hello"),
        ],
    )
    .await;
    let calls: Vec<_> = world
        .recorder
        .usage_of("switch")
        .into_iter()
        .map(|sample| {
            let call = sample.call.unwrap();
            (call.call_key, call.model_key)
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("switch".to_owned(), "gemini-3-pro".to_owned()),
            ("switch#1".to_owned(), "gemini-4-neon".to_owned()),
        ]
    );
    assert_eq!(world.recorder.models_of("next"), ["gemini-4-neon"]);
}
