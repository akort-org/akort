use std::process::Command as StdCommand;
use std::time::Duration;

use akort_proto::v1;

use crate::daemon::Actor;
use crate::fixture::ids as seeded;
use crate::mcp::{McpTokenAuthority, MintTokenSpec};
use crate::plan_engine::pipelining::command::test_support::{N, P};

#[tokio::test]
async fn a_caller_outside_the_subtree_is_denied_before_any_git() {
    let fx = crate::domain_tests::command_fixture().await;
    // Reading this repository's config blocks, so a call that returns has run no git in it.
    let blocked = fx.repo.dir().join("blocked");
    std::fs::create_dir_all(blocked.join(".git")).expect("dir");
    let made = StdCommand::new("mkfifo")
        .arg(blocked.join(".git/config"))
        .status();
    assert!(made.expect("mkfifo").success());
    std::fs::write(blocked.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write");
    for name in ["objects", "refs"] {
        std::fs::create_dir(blocked.join(".git").join(name)).expect("dir");
    }
    fx.bind(&blocked).await;
    let head = "a".repeat(40);
    let hangs = fx.submit(fx.mark(&head, None));
    let hangs = tokio::time::timeout(Duration::from_secs(1), hangs).await;
    assert!(hangs.is_err(), "the control call must reach git");

    let pin = fx.daemon.read(|state| {
        let pin = state.get::<v1::Pin>(seeded::AGENT_LOCATION_STREAM);
        pin.expect("seeded pin").generation
    });
    let spec = MintTokenSpec {
        agent_id: seeded::AGENT_LOCATION_STREAM.into(),
        role_key: "lead".into(),
        mission_id: seeded::MISSION_LIVE.into(),
        owner_epoch: 1,
        pin_generation: pin,
    };
    let authority = McpTokenAuthority::new().expect("authority");
    let minted = authority.mint_agent_token(&fx.daemon, spec).await;
    let lead = Actor::agent(
        minted.expect("mint").token_id,
        seeded::AGENT_LOCATION_STREAM,
        "lead",
        seeded::MISSION_LIVE,
        1,
        pin,
    );
    let mut mark = fx.mark(&head, None);
    mark.meta = fx.meta(&lead, P);
    let mut reconcile = fx.reconcile();
    reconcile.meta = fx.meta(&lead, N);
    let calls = async {
        [
            fx.daemon.submit(&lead, mark).await,
            fx.daemon.submit(&lead, reconcile).await,
        ]
    };
    let denied = tokio::time::timeout(Duration::from_secs(20), calls).await;
    for denied in denied.expect("denied without waiting for git") {
        let status = denied.expect_err("outside the subtree");
        assert_eq!(status.code(), tonic::Code::PermissionDenied, "{status}");
        assert!(status.message().contains("own subtree"), "{status}");
    }
}
