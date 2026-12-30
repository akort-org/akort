use std::path::PathBuf;

use akort_providers::pool::{PoolError, ReattachRefused, RuntimeAdapter};

use crate::test_support::{ACCOUNT, World, chmod, has_bwrap, key, sign_in};

async fn refusal(world: &World) -> String {
    let runtime = world.managed(world.agent(true));
    match runtime.prepare(&key("a"), &world.spec()).await {
        Err(PoolError::LaunchRefused(reason)) => {
            assert_eq!(world.agent_args(), None, "the agent was started");
            assert!(!world.state_dir().join("acp-hosts").exists());
            reason
        }
        other => panic!("not refused: {other:?}"),
    }
}

#[tokio::test]
async fn a_registered_account_launches_on_its_own_home() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    let home = world.register(ACCOUNT).await;
    let runtime = world.managed(world.agent(true));
    let (binding, _) = world.start(&runtime, &key("a")).await.unwrap();
    assert_eq!(
        world.agent_args().unwrap(),
        [
            "acp",
            "--gemini-dir",
            home.to_str().unwrap(),
            "--app-data-dir",
            "antigravity-acp"
        ]
    );
    let root = world.state_dir().join("acp-hosts/antigravity-sealed");
    let uri = binding.control_channel_uri.unwrap();
    assert!(uri.starts_with(&format!("acp-fifo://{}/", root.display())));
}

#[tokio::test]
async fn an_account_without_a_home_is_refused_with_the_way_out() {
    let world = World::new();
    // A registered account whose source has no Local home.
    let sql = "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                 priority, enabled, refresh_owner, base_url, generation, created_at_ms, updated_at_ms)
               VALUES (?1, 'antigravity', ?1, 'custom', 0, 1, 'none', 'https://own.example', 1, 0, 0)";
    world.ledger().execute(sql, [ACCOUNT]).unwrap();
    let reason = refusal(&world).await;
    assert!(
        reason.contains("add this account in Settings, Accounts"),
        "{reason}"
    );
}

#[tokio::test]
async fn an_unregistered_home_is_refused() {
    let world = World::new();
    world.ledger();
    world.unregistered_home(ACCOUNT);
    let reason = refusal(&world).await;
    assert!(reason.contains("is not registered"), "{reason}");
}

#[tokio::test]
async fn a_disabled_account_is_refused() {
    let world = World::new();
    world.register(ACCOUNT).await;
    let changed = world
        .ledger()
        .execute("UPDATE account_sources SET enabled = 0", [])
        .unwrap();
    assert_eq!(changed, 1);
    let reason = refusal(&world).await;
    assert!(reason.contains("is disabled"), "{reason}");
}

#[tokio::test]
async fn a_replaced_home_is_refused() {
    let world = World::new();
    let home = world.register(ACCOUNT).await;
    std::fs::rename(&home, world.root.join("moved")).unwrap();
    std::fs::create_dir(&home).unwrap();
    chmod(&home, 0o700);
    let reason = refusal(&world).await;
    assert!(reason.contains("was replaced"), "{reason}");
}

#[tokio::test]
async fn a_linked_home_is_refused() {
    let world = World::new();
    let home = world.register(ACCOUNT).await;
    let live = world.user_home().join(".gemini");
    std::fs::create_dir(&live).unwrap();
    std::fs::remove_dir_all(&home).unwrap();
    std::os::unix::fs::symlink(&live, &home).unwrap();
    let reason = refusal(&world).await;
    assert!(reason.contains("is a symlink"), "{reason}");
}

#[tokio::test]
async fn a_home_without_a_login_the_cli_would_read_is_refused() {
    let world = World::new();
    let home = world.register(ACCOUNT).await;
    let folder = home.join("antigravity-acp");
    for (body, problem) in [
        ("{}", "under `token`"),
        (r#"{"token":{"access_token":"sekret"}}"#, "`auth_method`"),
        (
            r#"{"access_token":"sekret","auth_method":"consumer"}"#,
            "under `token`",
        ),
    ] {
        sign_in(&home, body);
        let reason = refusal(&world).await;
        assert!(reason.contains(problem), "{reason}");
        assert!(!reason.contains("sekret"), "{reason}");
    }
    let token = folder.join("antigravity-oauth-token");
    std::fs::rename(&token, folder.join("acp_token.json")).unwrap();
    let reason = refusal(&world).await;
    assert!(
        reason.contains("antigravity-oauth-token is missing"),
        "{reason}"
    );
    std::os::unix::fs::symlink(folder.join("acp_token.json"), &token).unwrap();
    let reason = refusal(&world).await;
    assert!(reason.contains("must not be a symlink"), "{reason}");
}

#[tokio::test]
async fn a_refusal_withdraws_the_home_an_earlier_launch_left() {
    let world = World::new();
    world.register(ACCOUNT).await;
    let hosts = super::ManagedHosts::new(world.managed_launch(world.agent(true)));
    let admit = || hosts.admit("slot", &world.config(), &key("a"), &world.spec());
    let command = || hosts.command("slot", &world.config());
    let absent = |result: Result<_, PoolError>| match result {
        Err(PoolError::LaunchRefused(reason)) => reason.contains("no verified account home"),
        Err(_) | Ok(_) => false,
    };
    assert!(absent(command()));
    admit().unwrap();
    assert!(command().is_ok());
    world
        .ledger()
        .execute("UPDATE account_sources SET enabled = 0", [])
        .unwrap();
    admit().unwrap_err();
    assert!(absent(command()));
}

#[tokio::test]
async fn an_account_disabled_after_it_was_admitted_is_refused_at_the_start_itself() {
    let world = World::new();
    world.register(ACCOUNT).await;
    let hosts = super::ManagedHosts::new(world.managed_launch(world.agent(true)));
    hosts
        .admit("slot", &world.config(), &key("a"), &world.spec())
        .unwrap();
    world
        .ledger()
        .execute("UPDATE account_sources SET enabled = 0", [])
        .unwrap();
    for expected in ["is disabled", "no verified account home"] {
        match hosts.command("slot", &world.config()) {
            Err(PoolError::LaunchRefused(reason)) => assert!(reason.contains(expected), "{reason}"),
            other => panic!("not refused: {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_missing_binary_is_refused_and_leaves_no_host_folder() {
    let world = World::new();
    world.register(ACCOUNT).await;
    let runtime = world.managed(PathBuf::from("/nonexistent/fake"));
    let refused = runtime.prepare(&key("a"), &world.spec()).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("--adapter-bin")),
        "{refused:?}"
    );
    assert!(!world.state_dir().join("acp-hosts").exists());
}

#[tokio::test]
async fn an_unisolated_host_of_an_older_build_is_never_adopted() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    let home = world.register(ACCOUNT).await;
    let agent = world.agent(true);
    let (old, _) = world
        .start(&world.unisolated(agent.clone()), &key("a"))
        .await
        .unwrap();
    assert_eq!(world.agent_args().unwrap(), ["acp"]);

    let same = world.unisolated(agent.clone());
    assert!(same.reattach(&key("a"), &old).await.is_ok(), "still alive");

    let runtime = world.managed(agent);
    let isolated = world.state_dir().join("acp-hosts/antigravity-sealed");
    let mut detour = old.clone();
    detour.control_channel_uri = old.control_channel_uri.as_ref().map(|uri| {
        let (_, below) = uri.split_once("acp-hosts/antigravity/").unwrap();
        format!("acp-fifo://{}/../antigravity/{below}", isolated.display())
    });
    std::fs::create_dir_all(&isolated).unwrap();
    for binding in [&old, &detour] {
        assert!(matches!(
            runtime.reattach(&key("a"), binding).await,
            Err(ReattachRefused::Mismatch)
        ));
    }
    let (fresh, _) = world.start(&runtime, &key("a")).await.unwrap();
    assert_ne!(fresh.control_channel_uri, old.control_channel_uri);
    assert_eq!(world.agent_args().unwrap()[2], home.to_str().unwrap());
}
