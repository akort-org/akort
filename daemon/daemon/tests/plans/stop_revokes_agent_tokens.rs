use crate::common;
use akort_daemon_authz::agent_tokens::next_pin_generation;
use akort_daemon_mcp::mcp::{McpTokenAuthority, MintTokenSpec};
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_proto::v1;
use common::{TestDir, assert_accepted, assert_rejected, entity, meta, open_seeded, owner};

const AGENT: &str = "agent-w001";

fn spec(pin_generation: u64) -> MintTokenSpec {
    MintTokenSpec {
        agent_id: AGENT.into(),
        role_key: "implementer".into(),
        mission_id: ids::MISSION_LIVE.into(),
        owner_epoch: 1,
        pin_generation,
    }
}

async fn assert_denied(authority: &McpTokenAuthority, daemon: &AkortDaemon, bearer: &str) {
    assert_eq!(
        authority
            .verify_agent_token(daemon, bearer)
            .await
            .expect_err("bearer must be denied")
            .code(),
        "PERMISSION_DENIED"
    );
}

#[tokio::test]
async fn stop_agent_revokes_bearers_and_a_repin_never_revives_them() {
    let dir = TestDir::new("stop-revokes-tokens");
    let daemon = open_seeded(&dir, common::clock());
    let authority = McpTokenAuthority::new().expect("authority");
    let live_pin = daemon
        .read(|s| s.get::<v1::Pin>(AGENT).cloned())
        .expect("fixture pin");
    let generation = live_pin.generation;
    let old = authority
        .mint_agent_token(&daemon, spec(generation))
        .await
        .expect("mint");
    authority
        .verify_agent_token(&daemon, old.bearer())
        .await
        .expect("fresh bearer verifies");

    let stale = daemon
        .submit(
            &owner(),
            v1::StopAgentRequest {
                meta: meta(entity(AGENT), 0),
                turn_id: "stale-turn".into(),
            },
        )
        .await
        .expect("stale stop receipt");
    assert_rejected(&stale, v1::IssueCode::StaleTurn);
    authority
        .verify_agent_token(&daemon, old.bearer())
        .await
        .expect("rejected stop leaves bearer live");

    let stopped = daemon
        .submit(
            &owner(),
            v1::StopAgentRequest {
                meta: meta(entity(AGENT), 0),
                turn_id: String::new(),
            },
        )
        .await
        .expect("stop");
    assert_accepted(&stopped);
    assert_denied(&authority, &daemon, old.bearer()).await;

    let repinned = daemon
        .host(move |tx| {
            assert!(tx.get::<v1::Pin>(AGENT).is_none(), "stop released the pin");
            let mut pin = live_pin;
            pin.generation = next_pin_generation(tx, AGENT, 1)?;
            tx.put(pin.clone());
            Ok(pin.generation)
        })
        .await
        .expect("host")
        .expect("repin");
    assert!(repinned > generation);
    assert_denied(&authority, &daemon, old.bearer()).await;
    let fresh = authority
        .mint_agent_token(&daemon, spec(repinned))
        .await
        .expect("mint at new generation");
    authority
        .verify_agent_token(&daemon, fresh.bearer())
        .await
        .expect("new-generation bearer verifies");
    assert_denied(&authority, &daemon, old.bearer()).await;

    daemon.shutdown();
}
