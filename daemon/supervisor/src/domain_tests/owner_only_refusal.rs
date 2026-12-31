use akort_daemon_authz::authz::ReadScope;
use akort_proto::{REFUSAL_METADATA_KEY, REFUSAL_OWNER_ONLY, v1};
use tonic::{Code, Status};

use crate::daemon::test_support::TempDir;
use crate::daemon::test_support::revoked_reads::{phone, set_revoked};
use crate::daemon::{Actor, AkortDaemon};
use crate::fixture::ids;
use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};

async fn refusal_of(daemon: &AkortDaemon, actor: &Actor) -> Status {
    daemon
        .read_update_status(actor, v1::GetUpdateStatusRequest::default())
        .await
        .expect_err("only the owner may read update status")
}

async fn refusal(daemon: &AkortDaemon) -> Status {
    refusal_of(daemon, &phone()).await
}

fn assert_unmarked(refused: &Status, who: &str) {
    assert_eq!(refused.code(), Code::PermissionDenied, "{who}: {refused}");
    let marker = refused.metadata().get(REFUSAL_METADATA_KEY);
    assert!(marker.is_none(), "{who}: {marker:?}");
}

/// The seeded coordinator, with a live token.
async fn active_agent(daemon: &AkortDaemon) -> Actor {
    let pin = daemon.read(|s| s.get::<v1::Pin>(ids::AGENT_COORDINATOR).cloned());
    let pin_generation = pin.expect("seeded pin").generation;
    let spec = MintTokenSpec {
        agent_id: ids::AGENT_COORDINATOR.into(),
        role_key: "coordinator".into(),
        mission_id: ids::MISSION_LIVE.into(),
        owner_epoch: 1,
        pin_generation,
    };
    let authority = McpTokenAuthority::new().expect("authority");
    let minted = authority.mint_agent_token(daemon, spec).await;
    Actor::agent(
        minted.expect("mint").token_id,
        ids::AGENT_COORDINATOR,
        "coordinator",
        ids::MISSION_LIVE,
        1,
        pin_generation,
    )
}

async fn active_bridge(daemon: &AkortDaemon) -> Actor {
    let owner = Actor::owner();
    let request = v1::MintBridgeTokenRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().into(),
                ..Default::default()
            }),
            expected_revision: 0,
            device_id: owner.device.clone(),
        }),
        profile_id: "default".into(),
        ttl_secs: Some(3_600),
    };
    let minted = daemon.mint_bridge_token(&owner, request).await;
    Actor::bridge(minted.expect("mint").token_id, "default")
}

#[tokio::test]
async fn other_callers_and_other_scopes_are_refused_without_the_marker() {
    let dir = TempDir::new("owner-only-unmarked");
    let daemon = crate::domain_tests::open_seeded(&dir);
    let browser = ReadScope::Browser {
        mission_id: None,
        node_id: None,
    };
    for (who, actor, allowed) in [
        (
            "agent",
            active_agent(&daemon).await,
            ReadScope::Thread { thread_id: None },
        ),
        ("bridge", active_bridge(&daemon).await, browser),
    ] {
        let read = daemon.read_authorized(&actor, allowed, |_| ()).await;
        read.unwrap_or_else(|refused| panic!("{who} is not active: {refused}"));
        assert_unmarked(&refusal_of(&daemon, &actor).await, who);
    }

    let hidden = ReadScope::Thread {
        thread_id: Some("import-of-another".into()),
    };
    let read = daemon.read_authorized(&phone(), hidden, |_| ()).await;
    assert_unmarked(&read.expect_err("not its import"), "device, thread scope");
    daemon.shutdown();
}

#[tokio::test]
async fn only_the_owner_only_refusal_of_a_paired_device_is_marked() {
    let dir = TempDir::new("owner-only-refusal");
    let daemon = crate::domain_tests::open_seeded(&dir);

    let paired = refusal(&daemon).await;
    assert_eq!(paired.code(), Code::PermissionDenied);
    let marker = paired.metadata().get(REFUSAL_METADATA_KEY);
    assert_eq!(marker.expect("marked"), REFUSAL_OWNER_ONLY);

    daemon
        .host(|tx| {
            set_revoked(tx, true);
            Ok(())
        })
        .await
        .expect("host")
        .expect("revoked");
    let revoked = refusal(&daemon).await;
    assert_eq!(revoked.code(), Code::PermissionDenied);
    assert_eq!(revoked.message(), "device revoked");
    assert!(revoked.metadata().get(REFUSAL_METADATA_KEY).is_none());
    daemon.shutdown();
}
