mod config;

use akort_proto::v1;

use super::*;
use crate::bound::harness::committed_mcp_server;
use crate::bound::harness::test_support::{cmd_meta, temp_daemon};
use crate::daemon::Actor;
use crate::error::invalid;
use crate::harness::set_mcp_server;
use crate::outbox::McpServerDrainAction;

fn mcp_server_enabled(daemon: &AkortDaemon, server_key: &str) -> bool {
    committed_mcp_server(daemon, server_key).is_some_and(|(enabled, _)| enabled)
}

fn set_server_request(
    env: &str,
    key: &str,
    action: v1::McpServerAction,
) -> v1::SetMcpServerRequest {
    v1::SetMcpServerRequest {
        meta: cmd_meta(env, key, 0),
        config_ref: Some(v1::Ref {
            kind: "mcp_config".into(),
            id: key.into(),
            ..Default::default()
        }),
        action: Some(action as i32),
        config: None,
    }
}

async fn submit_set_server(daemon: &AkortDaemon, key: &str, action: v1::McpServerAction) {
    let receipt = daemon
        .submit(
            &Actor::owner(),
            set_server_request(daemon.environment_id(), key, action),
        )
        .await
        .expect("set mcp server submit");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Completed as i32));
}

async fn drain_outbox_states(daemon: &AkortDaemon) -> Vec<(String, String)> {
    daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT target_id, state FROM outbox WHERE kind = ?1 ORDER BY intent_key",
            )?;
            let rows = stmt
                .query_map(rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("query outbox")
}

fn active_servers(pool: &ExternalMcpPool) -> Vec<String> {
    pool.active_pool_keys()
        .into_iter()
        .map(|key| key.server_key)
        .collect()
}

async fn terminated(fake: &crate::mcp::pool::test_support::FakeHttp) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        fake.terminated.notified(),
    )
    .await
    .expect("pooled worker terminated");
}

#[tokio::test]
async fn committed_disable_and_remove_drain_pooled_workers_and_outbox_settles() {
    use crate::mcp::pool::test_support::{live_pool, start_worker};
    use std::sync::atomic::Ordering;

    let (daemon, dir) = temp_daemon();
    let (pool, fake) = live_pool();
    start_worker(&pool, "github").await;
    start_worker(&pool, "linear").await;
    let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());

    let env = daemon.environment_id().to_owned();
    let observed = daemon
        .host({
            let pool = pool.clone();
            let fake = fake.clone();
            move |tx| {
                set_mcp_server(
                    tx,
                    &set_server_request(&env, "github", v1::McpServerAction::Disable),
                )?;
                Ok((
                    active_servers(&pool),
                    fake.terminations.load(Ordering::Acquire),
                ))
            }
        })
        .await
        .expect("host")
        .expect("decision");
    assert_eq!(
        observed,
        (vec!["github".to_owned(), "linear".to_owned()], 0)
    );
    terminated(&fake).await;
    assert_eq!(active_servers(&pool), ["linear"]);

    submit_set_server(&daemon, "linear", v1::McpServerAction::Remove).await;
    terminated(&fake).await;
    assert!(active_servers(&pool).is_empty());
    assert_eq!(fake.terminations.load(Ordering::Acquire), 2);

    let mut settled = consumer.settled_intents();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        settled.wait_for(|count| *count >= 2),
    )
    .await
    .expect("running consumer settles both drain intents")
    .expect("consumer alive");
    assert_eq!(
        drain_outbox_states(&daemon).await,
        [
            ("github".to_owned(), "done".to_owned()),
            ("linear".to_owned(), "done".to_owned())
        ]
    );

    daemon.shutdown();
    consumer.stop().await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_text_typed_drain_row_is_skipped_alone_and_never_stalls_another_servers_drain() {
    use crate::mcp::pool::test_support::{live_pool, start_worker};

    let (daemon, dir) = temp_daemon();
    daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                         VALUES ('mcp-text', ?1, 'mcp_servers', 'legacy', 'unreadable', 'pending', 0)",
                    rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN],
                )
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("insert");
    let (pool, fake) = live_pool();
    start_worker(&pool, "github").await;
    let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());
    submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;
    terminated(&fake).await;
    let mut settled = consumer.settled_intents();
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        settled.wait_for(|count| *count >= 1),
    )
    .await
    .expect("the healthy intent settles beside the TEXT row")
    .expect("consumer alive");
    assert_eq!(
        drain_outbox_states(&daemon).await,
        [
            ("legacy".to_owned(), "pending".to_owned()),
            ("github".to_owned(), "done".to_owned())
        ],
        "the TEXT row is kept for an explicit close"
    );

    daemon.shutdown();
    consumer.stop().await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn disable_supersedes_and_closes_an_unreadable_mcp_drain_row_for_same_server() {
    let (daemon, dir) = temp_daemon();
    daemon
        .host(|tx| {
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, created_cursor)
                         VALUES ('mcp-text-github', ?1, 'mcp_servers', 'github', 'unreadable', 'pending', 0)",
                    rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN],
                )
                .map_err(|_| issue(IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("insert");
    submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;
    let rows = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT intent_key, state FROM outbox WHERE kind = ?1 AND target_id = 'github' ORDER BY intent_key",
            )?;
            let rows = stmt
                .query_map(rusqlite::params![OUTBOX_KIND_MCP_SERVER_DRAIN], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
        .expect("query outbox");
    assert!(
        rows.iter()
            .any(|(key, state)| key == "mcp-text-github" && state == "done"),
        "fresh Disable supersedes the unreadable drain row for github: {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|(key, state)| key != "mcp-text-github" && state == "pending"),
        "the fresh valid drain row stays pending for the drain consumer: {rows:?}"
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn disable_then_reenable_drains_only_the_disabled_generation() {
    use crate::mcp::pool::test_support::{live_pool, start_worker};
    use crate::mcp::pool::{ExternalMcpServerSpec, ExternalMcpTransport};
    use std::sync::atomic::Ordering;

    let (daemon, dir) = temp_daemon();
    let (pool, fake) = live_pool();
    start_worker(&pool, "github").await;
    let github = |generation| {
        ExternalMcpServerSpec::new(
            "github",
            ExternalMcpTransport::StreamableHttp {
                url: "http://127.0.0.1:1/github".into(),
                headers: Default::default(),
            },
            "cred",
            "ws",
        )
        .with_generation(generation)
    };
    submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;
    submit_set_server(&daemon, "github", v1::McpServerAction::Enable).await;
    let (enabled, reenabled_rev) = committed_mcp_server(&daemon, "github").expect("row");
    assert!(enabled);

    let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());
    let mut settled = consumer.settled_intents();
    let wait = std::time::Duration::from_secs(10);
    tokio::time::timeout(wait, settled.wait_for(|count| *count >= 1))
        .await
        .expect("consumer settles the disable intent")
        .expect("consumer alive");
    assert!(active_servers(&pool).is_empty());
    assert_eq!(fake.terminations.load(Ordering::Acquire), 1);
    assert_eq!(
        drain_outbox_states(&daemon).await,
        [("github".to_owned(), "done".to_owned())]
    );

    let stale = pool
        .call_tool_with_spec(
            &daemon,
            &Actor::owner(),
            &github(0),
            "ext__github__list",
            serde_json::json!({}),
        )
        .await
        .expect_err("a request holding the drained spec cannot reinsert a worker");
    assert_eq!(stale.code(), "GATE_BLOCKED");
    assert!(active_servers(&pool).is_empty());

    pool.register_server(github(reenabled_rev))
        .expect("register re-enabled generation");
    pool.list_tools_for_scope(&Actor::owner(), "cred", "ws")
        .await
        .expect("re-enabled generation starts a worker");
    assert_eq!(active_servers(&pool), ["github"]);

    submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;
    tokio::time::timeout(wait, settled.wait_for(|count| *count >= 2))
        .await
        .expect("consumer settles the second disable intent")
        .expect("consumer alive");
    assert!(active_servers(&pool).is_empty());
    assert_eq!(fake.terminations.load(Ordering::Acquire), 2);
    assert_eq!(
        drain_outbox_states(&daemon).await,
        [
            ("github".to_owned(), "done".to_owned()),
            ("github".to_owned(), "done".to_owned())
        ]
    );

    consumer.stop().await;
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn rolled_back_set_mcp_server_drains_nothing() {
    use crate::mcp::pool::test_support::{live_pool, start_worker};
    use std::sync::atomic::Ordering;

    let (daemon, dir) = temp_daemon();
    let (pool, fake) = live_pool();
    start_worker(&pool, "github").await;
    start_worker(&pool, "linear").await;
    let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());

    let env = daemon.environment_id().to_owned();
    let rejected = daemon
        .host({
            let env = env.clone();
            move |tx| {
                set_mcp_server(
                    tx,
                    &set_server_request(&env, "github", v1::McpServerAction::Disable),
                )?;
                Err::<(), _>(invalid())
            }
        })
        .await
        .expect("host");
    assert!(rejected.is_err());
    assert!(mcp_server_enabled(&daemon, "github"));
    assert!(drain_outbox_states(&daemon).await.is_empty());

    submit_set_server(&daemon, "linear", v1::McpServerAction::Disable).await;
    terminated(&fake).await;
    assert_eq!(active_servers(&pool), ["github"]);
    assert_eq!(fake.terminations.load(Ordering::Acquire), 1);

    daemon.shutdown();
    consumer.stop().await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn daemons_in_one_process_do_not_cross_fire() {
    use crate::mcp::pool::test_support::{live_pool, start_worker};
    use std::sync::atomic::Ordering;

    let (daemon_a, dir_a) = temp_daemon();
    let (daemon_b, dir_b) = temp_daemon();
    let (pool_a, fake_a) = live_pool();
    let (pool_b, fake_b) = live_pool();
    for pool in [&pool_a, &pool_b] {
        start_worker(pool, "github").await;
    }
    let consumer_a = spawn_mcp_drain_consumer(daemon_a.clone(), pool_a.clone());
    let consumer_b = spawn_mcp_drain_consumer(daemon_b.clone(), pool_b.clone());

    submit_set_server(&daemon_a, "github", v1::McpServerAction::Disable).await;
    terminated(&fake_a).await;

    assert!(active_servers(&pool_a).is_empty());
    assert_eq!(active_servers(&pool_b), ["github"]);
    assert_eq!(fake_b.terminations.load(Ordering::Acquire), 0);
    assert!(mcp_server_enabled(&daemon_b, "github"));

    for (daemon, consumer, dir) in [(daemon_a, consumer_a, dir_a), (daemon_b, consumer_b, dir_b)] {
        daemon.shutdown();
        consumer.stop().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn resync_drains_workers_whose_server_is_not_enabled() {
    use crate::mcp::pool::test_support::{live_pool, start_worker};

    let (daemon, dir) = temp_daemon();
    let (pool, fake) = live_pool();
    start_worker(&pool, "github").await;
    start_worker(&pool, "ghost").await;
    start_worker(&pool, "linear").await;
    submit_set_server(&daemon, "github", v1::McpServerAction::Disable).await;

    resync_mcp_drain(&daemon, &pool, &tokio::sync::watch::channel(0).0).await;

    assert_eq!(active_servers(&pool), ["linear"]);
    assert_eq!(
        fake.terminations.load(std::sync::atomic::Ordering::Acquire),
        2
    );
    assert_eq!(
        drain_outbox_states(&daemon).await,
        [("github".to_owned(), "done".to_owned())]
    );

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
