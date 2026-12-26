use super::*;
use crate::mission::mission_of_agent;
use crate::scheduler::test_support::{apply_manual_route_switch, pin_initial_route, release_pin};

#[tokio::test]
async fn rollover_walks_past_a_gated_first_candidate_to_an_eligible_cold_one() {
    use crate::harness::session_store::{self as store, HandleState, test_support};
    let (daemon, dir) = seeded_daemon("rollover-gated-first");
    let receipt = submit_spawn(
        &daemon,
        fresh_spawn("implementer", 1, v1::SpawnAction::Implement),
    )
    .await;
    let child = receipt.result.expect("child ref").id;
    let agent = child.clone();
    let rolled = daemon
        .host(move |tx| {
            let route = v1::RouteTarget {
                environment_id: ids::ENV_LOCAL.into(),
                harness_key: ids::HARNESS_CLAUDE.into(),
                model_key: ids::MODEL_CLAUDE_OPUS.into(),
                pool_key: ids::POOL_CLAUDE.into(),
                effort_key: None,
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            };
            let mut pin = tx.get::<v1::Pin>(&agent).cloned().expect("pin");
            pin.route = Some(route.clone());
            pin.account_key = ids::ACCOUNT_CLAUDE_TEAM.into();
            tx.put(pin);
            let mut spare = tx
                .get::<v1::Account>(ids::ACCOUNT_CLAUDE_MAX)
                .cloned()
                .expect("claude-max");
            spare.r#ref = Some(tx.make_ref("accounts", "claude-zeta", 1));
            tx.put(spare);
            let meta = tx
                .internal_ref()
                .accounts
                .get(ids::ACCOUNT_CLAUDE_MAX)
                .cloned()
                .expect("claude-max meta");
            tx.internal().accounts.insert("claude-zeta".into(), meta);
            let alternatives: Vec<String> = ranked_accounts(
                tx.state(),
                &Default::default(),
                ids::POOL_CLAUDE,
                now_ms(tx),
            )
            .into_iter()
            .filter(|key| key != ids::ACCOUNT_CLAUDE_TEAM)
            .collect();
            assert_eq!(alternatives.len(), 2, "{alternatives:?}");
            let key = crate::handoff::Route::new(&route, &alternatives[0]).session_key(&agent);
            store::put_handle(tx, &test_support::handle(&key, HandleState::Warm))
                .expect("warm session on the first candidate");
            let mission_id = mission_of_agent(tx.state(), &agent).expect("mission");
            let mut mission = tx
                .get::<v1::Mission>(&mission_id)
                .cloned()
                .expect("mission");
            mission.pause_phase = Some(v1::PausePhase::Paused as i32);
            tx.put(mission);
            Ok((alternatives, rollover(tx, &agent, None, "test")?))
        })
        .await
        .expect("host")
        .expect("rollover");
    let (alternatives, rolled) = rolled;
    let rolled = rolled.expect("an eligible candidate exists");
    assert_eq!(rolled.account_key, alternatives[1]);
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn automatic_rollover_stop_and_repin_never_reuse_a_generation_without_a_bearer() {
    for legacy_unmarked in [false, true] {
        let (daemon, dir) = seeded_daemon("rollover-stop-repin");
        let receipt = submit_spawn(
            &daemon,
            fresh_spawn("implementer", 1, v1::SpawnAction::Implement),
        )
        .await;
        let child = receipt.result.expect("child ref").id;
        let pin_of =
            |child: String| daemon.read(move |s| s.tables.pins.get(&child).cloned().expect("pin"));
        let first = pin_of(child.clone());
        let agent = child.clone();
        let rolled = daemon
            .host(move |tx| rollover(tx, &agent, None, "test"))
            .await
            .expect("host")
            .expect("rollover")
            .expect("tier one account");
        assert!(rolled.generation > first.generation, "{rolled:?}");
        let agent = child.clone();
        let repinned = daemon
            .host(move |tx| {
                if legacy_unmarked {
                    tx.internal()
                        .agents
                        .get_mut(&agent)
                        .expect("meta")
                        .pin_high_water = 0;
                }
                release_pin(tx, &agent, RouteEventKind::Stopped, "explicit_stop")?;
                let route = first.route.clone().expect("route");
                pin_initial_route(tx, &agent, &route)
            })
            .await
            .expect("host")
            .expect("repin");
        assert!(
            repinned.generation > rolled.generation,
            "unmarked={legacy_unmarked}: {} reissued after {}",
            repinned.generation,
            rolled.generation
        );
        let agent = child.clone();
        let minted: i64 = daemon
            .query_ledger(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM agent_tokens WHERE agent_id = ?1",
                    [agent],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .expect("count");
        assert_eq!(minted, 0, "the guarantee must not come from a bearer");
        drop(daemon);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[tokio::test]
async fn pin_generations_never_repeat_after_the_pin_is_recreated() {
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
    let (daemon, dir) = seeded_daemon("pin-generation");
    let receipt = submit_spawn(
        &daemon,
        fresh_spawn("implementer", 1, v1::SpawnAction::Implement),
    )
    .await;
    let child = receipt.result.expect("child ref").id;
    let authority = McpTokenAuthority::from_key([0x5a; 32]);
    let pin_of =
        |child: String| daemon.read(move |s| s.tables.pins.get(&child).cloned().expect("pin"));
    let mut generations = vec![pin_of(child.clone()).generation];
    for step in 0..2 {
        authority
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: child.clone(),
                    role_key: "implementer".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: *generations.last().expect("generation"),
                },
            )
            .await
            .expect("mint token");
        let prior = pin_of(child.clone());
        let agent = child.clone();
        let pin = daemon
            .host(move |tx| {
                tx.remove::<v1::Pin>(&agent);
                let route = prior.route.clone().expect("route");
                if step == 0 {
                    pin_initial_route(tx, &agent, &route)
                } else {
                    apply_manual_route_switch(
                        tx,
                        &agent,
                        route,
                        &prior.account_key,
                        ContextPolicy::default(),
                        RouteExecutionMode::LocalExecution,
                        None,
                        "test",
                    )
                }
            })
            .await
            .expect("host")
            .expect("recreate pin");
        generations.push(pin.generation);
    }
    let mut unique = generations.clone();
    unique.dedup();
    assert_eq!(
        unique, generations,
        "pin generation repeated: {generations:?}"
    );
    assert!(
        generations.windows(2).all(|w| w[0] < w[1]),
        "{generations:?}"
    );
    drop(daemon);
    let _ = std::fs::remove_dir_all(&dir);
}
