use std::collections::BTreeSet;
use std::sync::Arc;

use akort_proto::v1;

use crate::bound::harness::test_support::*;
use crate::daemon::{Actor, AkortDaemon};
use crate::harness::{set_mcp_server, update_role};
use crate::mcp::ExternalMcpPool;
use crate::mcp::drain::spawn_mcp_drain_consumer;
use crate::role_config::RoleConfigOverride;
use crate::staging::{STAGED_BATCH_KIND, digest as staged_digest};
use crate::storage::Decision;

fn http_config(url: &str, roles: &[&str], approval: bool) -> v1::McpServerConfig {
    v1::McpServerConfig {
        transport: Some(v1::mcp_server_config::Transport::Http(
            v1::McpHttpTransport {
                url: url.into(),
                headers: Default::default(),
            },
        )),
        allowed_roles: roles.iter().map(|r| (*r).to_owned()).collect(),
        require_tool_approval: approval,
    }
}

async fn set_server(
    daemon: &AkortDaemon,
    key: &str,
    action: v1::McpServerAction,
    config: Option<v1::McpServerConfig>,
) -> Decision {
    let request = set_request(daemon.environment_id(), key, action, config);
    daemon
        .host(move |tx| {
            tx.actor = "owner";
            set_mcp_server(tx, &request)
        })
        .await
        .expect("host")
}

fn server_revision(daemon: &AkortDaemon, key: &str) -> u64 {
    daemon
        .read(|s| {
            s.get::<v1::McpServer>(key)
                .and_then(|m| m.r#ref.as_ref())
                .map(|r| r.revision)
        })
        .expect("server row")
}

#[tokio::test]
async fn reconcile_from_store_registers_committed_configs_and_agent_scopes() {
    use crate::fixture::ids;
    use v1::McpServerAction as A;

    let (daemon, dir) = temp_daemon();
    let config = http_config("http://127.0.0.1:1/docs", &["lead"], true);
    set_server(&daemon, "docs", A::Add, Some(config.clone()))
        .await
        .expect("add docs");

    let mut broken = stdio_config(vec![], &[]);
    if let Some(v1::mcp_server_config::Transport::Stdio(stdio)) = broken.transport.as_mut() {
        stdio.command.clear();
    }
    let rejected = daemon
        .submit(
            &Actor::owner(),
            set_request(daemon.environment_id(), "broken", A::Add, Some(broken)),
        )
        .await
        .expect_err("a malformed MCP config is rejected at the boundary");
    assert!(
        rejected.message().starts_with("config.stdio.command:"),
        "{rejected:?}"
    );
    assert!(daemon.read(|s| s.get::<v1::McpServer>("broken").is_none()));

    let pool = ExternalMcpPool::new();
    assert_eq!(
        pool.reconcile_from_store(&daemon).await.expect("reconcile"),
        1
    );
    let keys = pool.registered_pool_keys();
    assert!(!keys.is_empty());
    assert!(keys.iter().all(|key| key.server_key == "docs"));
    let scope = pool
        .agent_scope(ids::AGENT_CLIENT)
        .expect("seeded agent bound");
    assert_eq!(scope.credential_scope_digest, None);
    let key = keys
        .iter()
        .find(|key| key.workspace_scope == scope.workspace_scope)
        .expect("agent workspace registered");
    let spec = pool.registered_spec(key).expect("spec");
    assert!(spec.require_tool_approval);
    assert_eq!(
        spec.allowed_roles,
        Some(BTreeSet::from(["lead".to_owned()]))
    );
    assert_eq!(spec.generation, server_revision(&daemon, "docs"));

    assert_eq!(pool.reconcile_from_store(&daemon).await.expect("again"), 1);
    assert_eq!(pool.registered_pool_keys(), keys);
    assert_eq!(pool.registered_spec(key), Some(spec.clone()));

    set_server(&daemon, "docs", A::Disable, None)
        .await
        .expect("disable");
    assert_eq!(
        pool.reconcile_from_store(&daemon).await.expect("disabled"),
        0
    );
    assert!(pool.registered_pool_keys().is_empty());

    set_server(&daemon, "docs", A::Remove, None)
        .await
        .expect("remove");
    set_server(&daemon, "docs", A::Add, Some(config))
        .await
        .expect("re-add docs");
    assert_eq!(
        pool.reconcile_from_store(&daemon).await.expect("re-added"),
        1
    );
    let readded = pool.registered_spec(key).expect("re-added spec");
    assert!(readded.generation > spec.generation);

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

async fn await_reconcile(reconciled: &mut tokio::sync::watch::Receiver<u64>, after: u64) {
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        reconciled.wait_for(|count| *count > after),
    )
    .await
    .expect("consumer reconciled after the commit")
    .expect("pool alive");
}

#[tokio::test]
async fn drain_consumer_reconciles_adds_new_agents_and_role_grants_after_boot() {
    use crate::fixture::ids;
    use v1::McpServerAction as A;

    let (daemon, dir) = temp_daemon();
    let pool = Arc::new(ExternalMcpPool::new());
    pool.reconcile_from_store(&daemon)
        .await
        .expect("boot reconcile");
    let consumer = spawn_mcp_drain_consumer(daemon.clone(), pool.clone());
    let mut reconciled = pool.reconciled();

    let mark = *reconciled.borrow_and_update();
    let config = http_config("http://127.0.0.1:1/docs", &["lead", "implementer"], false);
    set_server(&daemon, "docs", A::Add, Some(config))
        .await
        .expect("add after boot");
    await_reconcile(&mut reconciled, mark).await;
    let keys = pool.registered_pool_keys();
    assert!(!keys.is_empty() && keys.iter().all(|key| key.server_key == "docs"));

    let mark = *reconciled.borrow_and_update();
    daemon
        .host(|tx| {
            tx.internal().agents.insert(
                "agent-mcp-new".to_owned(),
                crate::state::AgentMeta {
                    mission_id: ids::MISSION_LIVE.to_owned(),
                    ..Default::default()
                },
            );
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", "agent-mcp-new", 1)),
                role_key: "implementer".to_owned(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("spawn agent");
    await_reconcile(&mut reconciled, mark).await;
    let new_scope = pool.agent_scope("agent-mcp-new").expect("new agent bound");
    assert_eq!(
        Some(new_scope),
        pool.agent_scope(ids::AGENT_CLIENT),
        "same mission, same workspace scope"
    );

    let mark = *reconciled.borrow_and_update();
    let grant = RoleConfigOverride {
        allowed_external_mcp_servers: Some(vec!["other".into()]),
        ..Default::default()
    };
    let grant_bytes = serde_json::to_vec(&grant).expect("json");
    let env = daemon.environment_id().to_owned();
    let grant_ref = daemon
        .submit(
            &Actor::owner(),
            v1::StageBatchRequest {
                meta: cmd_meta(&env, "implementer", 0),
                batch_id: "role-mcp-grant".into(),
                purpose: Some(v1::StagePurpose::Config as i32),
                ordinal: 0,
                chunk: grant_bytes.clone(),
                final_chunk: true,
                digest: staged_digest(&grant_bytes),
            },
        )
        .await
        .expect("stage grant")
        .result
        .expect("grant ref");
    daemon
        .host(move |tx| {
            tx.actor = "owner";
            update_role(
                tx,
                &v1::UpdateRoleRequest {
                    meta: cmd_meta(&env, "implementer", 0),
                    config_ref: Some(grant_ref),
                },
            )
        })
        .await
        .expect("host")
        .expect("update role");
    await_reconcile(&mut reconciled, mark).await;
    let spec = pool.registered_spec(&keys[0]).expect("docs spec");
    let roles = spec
        .allowed_roles
        .expect("grants narrow the server's roles");
    assert!(!roles.contains("implementer"));
    assert!(roles.contains("lead"));

    consumer.stop().await;
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn set_mcp_server_validates_typed_config_at_the_boundary_without_echo() {
    use v1::McpServerAction as A;

    let (daemon, dir) = temp_daemon();
    let env = daemon.environment_id().to_owned();
    const SECRET: &str = "ghp_supersecret";
    let http = |url: &str, headers: &[(&str, v1::ConfigValue)]| v1::McpServerConfig {
        transport: Some(v1::mcp_server_config::Transport::Http(
            v1::McpHttpTransport {
                url: url.into(),
                headers: headers
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.clone()))
                    .collect(),
            },
        )),
        ..Default::default()
    };
    let staged_ref = v1::SetMcpServerRequest {
        config_ref: Some(v1::Ref {
            kind: STAGED_BATCH_KIND.into(),
            id: "mcp-gh-staged".into(),
            ..Default::default()
        }),
        ..set_request(&env, "gh", A::Add, None)
    };
    let cases = [
        (
            set_request(
                &env,
                "gh",
                A::Add,
                Some(stdio_config(vec![], &[("GITHUB_TOKEN", plain(SECRET))])),
            ),
            "config.stdio.env[GITHUB_TOKEN]",
        ),
        (
            set_request(
                &env,
                "gh",
                A::Add,
                Some(http(
                    "http://127.0.0.1:1/gh",
                    &[("authorization", plain(SECRET))],
                )),
            ),
            "config.http.headers[authorization]",
        ),
        (
            set_request(
                &env,
                "gh",
                A::Add,
                Some(http(&format!("http://u:{SECRET}@127.0.0.1:1/gh"), &[])),
            ),
            "config.http.url",
        ),
        (
            set_request(
                &env,
                "gh",
                A::Add,
                Some(http(&format!("http://127.0.0.1:1/gh?token={SECRET}"), &[])),
            ),
            "config.http.url",
        ),
        (
            set_request(
                &env,
                "gh",
                A::Add,
                Some(stdio_config(vec![plain(&format!("--token={SECRET}"))], &[])),
            ),
            "config.stdio.args[0]",
        ),
        (staged_ref, "config_ref"),
        (set_request(&env, "gh", A::Add, None), "config"),
    ];
    for (request, field) in cases {
        let status = daemon
            .submit(&Actor::owner(), request)
            .await
            .expect_err(field);
        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{field}");
        assert!(
            status.message().starts_with(&format!("{field}:")),
            "{status:?}"
        );
        assert!(!status.message().contains(SECRET), "{status:?}");
    }
    let leaked: i64 = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT (SELECT COUNT(*) FROM receipts WHERE method = 'SetMcpServerRequest') + (SELECT COUNT(*) FROM meta WHERE key LIKE 'mcp_server_config:%' OR value LIKE '%ghp_supersecret%')",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("query ledger");
    assert_eq!(leaked, 0, "rejected configs never reach receipts or meta");

    let valid = set_request(
        &env,
        "gh",
        A::Add,
        Some(stdio_config(
            vec![plain("-y"), secret_ref("gh-arg-ref")],
            &[
                ("PATH", plain("/opt/mcp-bin")),
                ("GITHUB_TOKEN", secret_ref("gh-token-ref")),
            ],
        )),
    );
    let added = daemon
        .submit(&Actor::owner(), valid.clone())
        .await
        .expect("valid config");
    assert_eq!(
        added.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{added:?}"
    );
    let replayed = daemon
        .submit(&Actor::owner(), valid)
        .await
        .expect("identical retry");
    assert_eq!(replayed, added);
    let (in_receipts, in_meta): (i64, i64) = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT
                        (SELECT COUNT(*) FROM receipts WHERE instr(request, CAST('gh-token-ref' AS BLOB)) > 0 OR instr(request, CAST('gh-arg-ref' AS BLOB)) > 0 OR instr(request, CAST('/opt/mcp-bin' AS BLOB)) > 0),
                        (SELECT COUNT(*) FROM meta WHERE key = 'mcp_server_config:gh' AND value LIKE '%gh-token-ref%')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .expect("query ledger");
    assert_eq!(in_receipts, 0, "receipts.request stores only value digests");
    assert_eq!(
        in_meta, 1,
        "the validated config is committed with its refs"
    );

    let disable_with_config = daemon
        .submit(
            &Actor::owner(),
            set_request(
                &env,
                "gh",
                A::Disable,
                Some(http_config("http://127.0.0.1:1/gh", &[], false)),
            ),
        )
        .await
        .expect_err("config is only for ADD and UPDATE");
    assert!(disable_with_config.message().starts_with("config:"));

    let pool = ExternalMcpPool::new();
    assert_eq!(
        pool.reconcile_from_store(&daemon).await.expect("reconcile"),
        0
    );
    assert!(pool.registered_pool_keys().is_empty());

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
