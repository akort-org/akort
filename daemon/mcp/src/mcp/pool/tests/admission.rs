use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use akort_daemon_authz::authz::CanonicalRole;
use akort_daemon_mission::harness::workspace::WorkspaceResolver;
use http::Method;

use crate::containment::ContainmentPolicy;
use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::pool::config::ExternalPoolConfig;
use crate::mcp::pool::grants::resolve_role_class;
use crate::mcp::pool::naming::{format_external_tool_name, parse_external_tool_name};
use crate::mcp::pool::registry::ExternalMcpPool;
use crate::mcp::pool::test_support::{live_pool, start_worker};
use crate::mcp::pool::transport::{
    ExternalHttpClient, ExternalHttpRequest, HyperStreamableHttpClient,
};
use crate::mcp_config::{
    ConfigFieldError, ConfigValue, ExternalMcpServerConfig, ExternalMcpServerSpec,
    ExternalMcpTransport, MAX_EXTERNAL_SCHEMA_TOKENS, role_admits, validate_external_segment,
    validate_transport,
};

#[tokio::test]
async fn resolve_role_class_follows_custom_role_bases_and_denies_the_rest() {
    let dir = std::env::temp_dir().join(format!("akort-role-class-{}", uuid::Uuid::now_v7()));
    let daemon = AkortDaemon::open(crate::daemon::DaemonConfig::new(&dir)).expect("open");
    daemon
        .host(|tx| {
            let sql = tx.sql;
            let prefix = akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX;
            for key in ["based", "plain", "rooted"] {
                sql.execute(
                    "INSERT INTO meta (key, value) VALUES (?1, '{}')",
                    [format!("{prefix}{key}")],
                )
                .expect("config row");
            }
            for (key, base) in [("based", "lead"), ("rooted", "root")] {
                sql.execute(
                    "INSERT INTO custom_role_bases (role_key, base_role, updated_at) VALUES (?1, ?2, '2026-01-01T00:00:00Z')",
                    [key, base],
                )
                .expect("base row");
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
    assert_eq!(
        resolve_role_class(&daemon, "lead").await,
        Some(CanonicalRole::Lead)
    );
    assert_eq!(
        resolve_role_class(&daemon, "based").await,
        Some(CanonicalRole::Lead)
    );
    assert_eq!(
        resolve_role_class(&daemon, "plain").await,
        Some(CanonicalRole::Researcher)
    );
    assert_eq!(resolve_role_class(&daemon, "rooted").await, None);
    assert_eq!(resolve_role_class(&daemon, "unconfigured").await, None);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn drain_and_terminate_removes_and_terminates_only_that_servers_workers() {
    let (pool, fake) = live_pool();
    start_worker(&pool, "alpha").await;
    start_worker(&pool, "beta").await;
    assert_eq!(pool.active_pool_keys().len(), 2);

    assert_eq!(pool.drain_and_terminate("alpha", 0).await, 1);

    let remaining: Vec<_> = pool
        .active_pool_keys()
        .into_iter()
        .map(|key| key.server_key)
        .collect();
    assert_eq!(remaining, ["beta"]);
    let registered: Vec<_> = pool
        .registered_pool_keys()
        .into_iter()
        .map(|key| key.server_key)
        .collect();
    assert_eq!(registered, ["beta"]);
    assert_eq!(fake.terminations.load(Ordering::Acquire), 1);
}

#[test]
fn namespace_validation_blocks_double_underscore_and_akort_prefix_collision() {
    assert_eq!(
        format_external_tool_name("github", "list_issues").expect("valid"),
        "ext__github__list_issues"
    );
    assert_eq!(
        parse_external_tool_name("ext__github__list_issues").expect("parse"),
        ("github", "list_issues")
    );

    for bad_server in [
        "",
        "bad__key",
        "_leading",
        "trailing_",
        "akort",
        "akort.plan",
        "ext__x",
        "a/b",
    ] {
        assert!(
            validate_external_segment("server_key", bad_server).is_err(),
            "expected server_key {bad_server:?} to be rejected"
        );
    }
    for bad_tool in [
        "",
        "foo__bar",
        "_lead",
        "trail_",
        "akort.plan_read",
        "ext__a",
        "bad space",
    ] {
        assert!(
            validate_external_segment("tool_name", bad_tool).is_err(),
            "expected tool_name {bad_tool:?} to be rejected"
        );
    }
    for bad_full in [
        "akort.plan_read",
        "ext__onlyone",
        "ext__a__b__c",
        "ext__a___b",
        "ext__akort.x__y",
        "notext__a__b",
    ] {
        assert!(
            parse_external_tool_name(bad_full).is_err(),
            "expected full name {bad_full:?} to be rejected"
        );
    }
}

#[test]
fn spec_validation_enforces_token_cap_and_nonempty_isolation_scopes() {
    let ok = ExternalMcpServerSpec::new(
        "docs",
        ExternalMcpTransport::Stdio {
            command: "/bin/true".into(),
            args: vec![],
            env: BTreeMap::new(),
        },
        "sha256:cred-a",
        "ws-alpha",
    );
    ok.validate().expect("valid spec");

    assert!(
        ok.clone()
            .with_tool_budget_tokens(MAX_EXTERNAL_SCHEMA_TOKENS + 1)
            .validate()
            .is_err()
    );
    assert!(ok.clone().with_tool_budget_tokens(0).validate().is_err());

    let mut empty_cred = ok.clone();
    empty_cred.credential_scope_digest = "".into();
    assert!(empty_cred.validate().is_err());

    let mut empty_ws = ok;
    empty_ws.workspace_scope = "   ".into();
    assert!(empty_ws.validate().is_err());
}

#[test]
fn role_admission_is_default_deny_and_an_empty_override_denies() {
    let lead = CanonicalRole::Lead;
    let roles = BTreeSet::from(["lead".to_owned()]);
    let only_docs = BTreeSet::from(["docs".to_owned()]);
    let empty = BTreeSet::new();

    assert!(
        !role_admits(None, lead, None, "docs"),
        "omitted allowed_roles grants nobody"
    );
    assert!(
        role_admits(Some(&roles), lead, None, "docs"),
        "absent override defers to the server"
    );
    assert!(role_admits(Some(&roles), lead, Some(&only_docs), "docs"));
    assert!(!role_admits(Some(&roles), lead, Some(&only_docs), "other"));
    assert!(
        !role_admits(Some(&roles), lead, Some(&empty), "docs"),
        "explicit empty override denies"
    );
    assert!(!role_admits(
        Some(&roles),
        CanonicalRole::Implementer,
        None,
        "docs"
    ));

    let spec = ExternalMcpServerSpec::new(
        "docs",
        ExternalMcpTransport::StreamableHttp {
            url: "http://127.0.0.1:1/docs".into(),
            headers: BTreeMap::new(),
        },
        "cred",
        "ws",
    );
    let agent = Actor::agent("tok", "agent-1", "lead", "mission", 1, 1);
    let lead = Some(CanonicalRole::Lead);
    assert!(!spec.allows_actor(&agent, lead));
    assert!(spec.allows_actor(&Actor::owner(), None));
    assert!(
        !spec
            .clone()
            .with_allowed_roles(["lead"])
            .allows_actor(&agent, None)
    );
    assert!(spec.with_allowed_roles(["lead"]).allows_actor(&agent, lead));

    let absent: akort_daemon_mission::harness::RoleConfigOverride =
        serde_json::from_str("{}").expect("absent field");
    assert_eq!(absent.allowed_external_mcp_servers, None);
    let denied: akort_daemon_mission::harness::RoleConfigOverride =
        serde_json::from_str(r#"{"allowed_external_mcp_servers":[]}"#).expect("empty list");
    assert_eq!(denied.allowed_external_mcp_servers, Some(Vec::new()));
}

#[tokio::test]
async fn https_transport_is_allowed_in_config_storage_and_client_attempts_tls() {
    let https = br#"{"transport":{"kind":"streamable_http","url":"https://mcp.example.com/mcp"},"allowed_roles":["lead"]}"#;
    let parsed =
        ExternalMcpServerConfig::parse("remote", https).expect("https config storage is allowed");
    assert_eq!(parsed.transport_key(), "streamable_http");
    let http = br#"{"transport":{"kind":"streamable_http","url":"http://127.0.0.1:1/mcp"}}"#;
    ExternalMcpServerConfig::parse("local", http).expect("plain http is servable");

    for bad in [
        http_transport("https://user:hunter2@mcp.example.com/mcp", &[]),
        http_transport("https://mcp.example.com/mcp?token=hunter2", &[]),
        http_transport("https://mcp.example.com/mcp#hunter2", &[]),
        http_transport("https:///mcp", &[]),
        http_transport("ftp://mcp.example.com/mcp", &[]),
    ] {
        let err = validate_transport(&bad).expect_err("unsafe https url rejected");
        assert_eq!(err.field, "config.http.url");
        assert!(!err.to_string().contains("hunter2"));
    }
    rejects(
        http_transport(
            "https://mcp.example.com/mcp",
            &[("authorization", "Bearer secret123".into())],
        ),
        "config.http.headers[authorization]",
        "secret123",
    );

    let closed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);
    let err = HyperStreamableHttpClient::new()
        .send(ExternalHttpRequest {
            method: Method::POST,
            url: format!("https://{closed_addr}/mcp"),
            headers: BTreeMap::new(),
            body: None,
        })
        .await
        .expect_err("closed loopback port fails at connect, not UNSUPPORTED");
    assert_eq!(err.code(), "INTERNAL");
}

fn secret(id: &str) -> ConfigValue {
    ConfigValue::SecretRef(id.into())
}

fn stdio_transport(args: Vec<ConfigValue>, env: &[(&str, ConfigValue)]) -> ExternalMcpTransport {
    ExternalMcpTransport::Stdio {
        command: "npx".into(),
        args,
        env: env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    }
}

fn http_transport(url: &str, headers: &[(&str, ConfigValue)]) -> ExternalMcpTransport {
    ExternalMcpTransport::StreamableHttp {
        url: url.into(),
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    }
}

/// Asserts the rejection names `field` and never carries `value` in its Display, its Debug or the transport's Debug.
fn rejects(transport: ExternalMcpTransport, field: &str, value: &str) -> ConfigFieldError {
    let err = validate_transport(&transport).expect_err(field);
    assert_eq!(err.field, field);
    for rendered in [
        err.to_string(),
        format!("{err:?}"),
        format!("{transport:?}"),
    ] {
        assert!(!rendered.contains(value), "{rendered} echoes the value");
    }
    err
}

#[test]
fn transport_policy_names_the_field_and_never_echoes_values() {
    rejects(
        stdio_transport(vec![], &[("GITHUB_TOKEN", "ghp_supersecret".into())]),
        "config.stdio.env[GITHUB_TOKEN]",
        "ghp_supersecret",
    );
    rejects(
        http_transport(
            "http://127.0.0.1:1/docs",
            &[("authorization", "Bearer abc123".into())],
        ),
        "config.http.headers[authorization]",
        "abc123",
    );
    let userinfo = rejects(
        http_transport("http://user:hunter2@127.0.0.1:1/docs", &[]),
        "config.http.url",
        "hunter2",
    );
    assert!(userinfo.reason.contains("userinfo"));
    let query = rejects(
        http_transport("http://127.0.0.1:1/docs?api_key=k3y", &[]),
        "config.http.url",
        "k3y",
    );
    assert!(query.reason.contains("query"));
    let fragment = rejects(
        http_transport("http://127.0.0.1:1/docs#t0k", &[]),
        "config.http.url",
        "t0k",
    );
    assert!(fragment.reason.contains("fragment"));
    let inline: [(Vec<ConfigValue>, &str); 11] = [
        (vec!["--token".into(), "t0k".into()], "config.stdio.args[1]"),
        (
            vec!["--API-KEY".into(), "t0k".into()],
            "config.stdio.args[1]",
        ),
        (
            vec!["--password".into(), "t0k".into()],
            "config.stdio.args[1]",
        ),
        (
            vec!["x".into(), "--secret".into(), "t0k".into()],
            "config.stdio.args[2]",
        ),
        (
            vec!["--header".into(), "Authorization: Bearer t0k".into()],
            "config.stdio.args[1]",
        ),
        (vec!["--token=t0k".into()], "config.stdio.args[0]"),
        (
            vec!["serve".into(), "--API-KEY=t0k".into()],
            "config.stdio.args[1]",
        ),
        (vec!["--password=t0k".into()], "config.stdio.args[0]"),
        (vec!["--secret=t0k".into()], "config.stdio.args[0]"),
        (
            vec!["-H".into(), "Authorization: Bearer t0k".into()],
            "config.stdio.args[1]",
        ),
        (
            vec!["-HAuthorization: Bearer t0k".into()],
            "config.stdio.args[0]",
        ),
    ];
    for (args, field) in inline {
        let err = rejects(stdio_transport(args, &[]), field, "t0k");
        assert!(err.reason.contains("secret_ref"), "{err}");
    }
    rejects(
        stdio_transport(vec![], &[("GITHUB_TOKEN", secret(" "))]),
        "config.stdio.env[GITHUB_TOKEN]",
        "GITHUB_TOKEN=",
    );

    validate_transport(&stdio_transport(
        vec![
            "-y".into(),
            "@mcp/server".into(),
            "--token".into(),
            secret("gh"),
        ],
        &[
            ("PATH", "/usr/bin".into()),
            ("LC_ALL", "C".into()),
            ("NO_COLOR", "1".into()),
            ("GITHUB_TOKEN", secret("gh")),
        ],
    ))
    .expect("allowlisted plain env, plain args and refs pass");
    validate_transport(&http_transport(
        "https://127.0.0.1:1/docs",
        &[("authorization", secret("docs"))],
    ))
    .expect("ref headers pass on https");
    let http_secret = rejects(
        http_transport(
            "http://127.0.0.1:1/docs",
            &[("authorization", secret("docs"))],
        ),
        "config.http.headers[authorization]",
        "docs",
    );
    assert!(
        http_secret
            .reason
            .contains("use https, or remove the secret header"),
        "{http_secret}"
    );
}

#[test]
fn unrecognized_secret_ref_forms_fail_closed_at_registration() {
    let spec = |transport| ExternalMcpServerSpec::new("docs", transport, "cred", "ws");
    let pool = ExternalMcpPool::new();
    pool.register_server(spec(stdio_transport(
        vec![],
        &[("PATH", "/usr/bin".into())],
    )))
    .expect("plain allowlisted env registers");
    for transport in [
        stdio_transport(vec![], &[("GITHUB_TOKEN", secret("github"))]),
        stdio_transport(vec![secret("token")], &[]),
        http_transport(
            "https://127.0.0.1:1/docs",
            &[("authorization", secret("docs"))],
        ),
    ] {
        let unresolved = pool
            .register_server(spec(transport))
            .expect_err("unrecognized secret_ref forms fail closed");
        assert_eq!(unresolved.code(), "INVALID_ARGUMENT");
        let rendered = unresolved.to_string();
        assert!(rendered.contains("env:NAME"), "{rendered}");
        assert!(rendered.contains("file:/absolute/path"), "{rendered}");
    }
}

#[tokio::test]
async fn stdio_worker_runs_in_its_resolved_workspace_dir() {
    let dir =
        akort_daemon_mission::harness::session_store::test_support::TempDir::new("mcp-ws-cwd");
    let ws = dir.0.join("ws");
    std::fs::create_dir(&ws).unwrap();
    let cwd_file = dir.0.join("cwd");
    let script = r#"pwd -P > "$1"; read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'; read l; read l; printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}\n'; exec cat >/dev/null"#;
    let spec = ExternalMcpServerSpec::new(
        "cwdprobe",
        ExternalMcpTransport::Stdio {
            command: "sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                "sh".into(),
                cwd_file.display().to_string().into(),
            ],
            env: BTreeMap::new(),
        },
        "cred",
        "ws-a",
    );
    let resolver = WorkspaceResolver::new([("ws-a".to_owned(), ws.clone())]).unwrap();
    let pool =
        ExternalMcpPool::with_config(ExternalPoolConfig::new().with_workspaces(Arc::new(resolver)));
    pool.register_server(spec).expect("register");
    pool.list_tools_for_scope(&Actor::owner(), "cred", "ws-a")
        .await
        .expect("worker starts");
    let cwd = std::fs::read_to_string(&cwd_file).expect("worker wrote cwd");
    assert_eq!(
        cwd.trim(),
        std::fs::canonicalize(&ws).unwrap().display().to_string()
    );
    pool.shutdown(tokio::time::Instant::now() + Duration::from_secs(2))
        .await;
}

#[tokio::test]
async fn stdio_worker_never_uses_workspace_scope_as_cwd_and_containment_refuses() {
    let dir =
        akort_daemon_mission::harness::session_store::test_support::TempDir::new("mcp-no-cwd");
    let cwd_file = dir.0.join("cwd");
    let workspace = dir.0.display().to_string();
    let script = r#"pwd > "$1"; read l; printf '{"jsonrpc":"2.0","id":1,"result":{}}\n'; read l; read l; printf '{"jsonrpc":"2.0","id":2,"result":{"tools":[]}}\n'; exec cat >/dev/null"#;
    let spec = ExternalMcpServerSpec::new(
        "cwdprobe",
        ExternalMcpTransport::Stdio {
            command: "sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                "sh".into(),
                cwd_file.display().to_string().into(),
            ],
            env: BTreeMap::new(),
        },
        "cred",
        workspace.clone(),
    );

    let pool = ExternalMcpPool::new();
    pool.register_server(spec.clone()).expect("register");
    pool.list_tools_for_scope(&Actor::owner(), "cred", &workspace)
        .await
        .expect("uncontained worker starts");
    let cwd = std::fs::read_to_string(&cwd_file).expect("worker wrote cwd");
    assert_ne!(
        cwd.trim(),
        workspace,
        "a logical workspace id is never a cwd"
    );
    pool.shutdown(tokio::time::Instant::now() + Duration::from_secs(2))
        .await;

    let contained = ExternalMcpPool::with_config(
        ExternalPoolConfig::new().with_containment(ContainmentPolicy::new(), dir.0.join("state")),
    );
    contained.register_server(spec).expect("register contained");
    let (_, refused) = contained
        .list_tools_for_scope_reporting(&Actor::owner(), "cred", &workspace)
        .await
        .skipped
        .pop()
        .expect("contained spawn needs a resolvable workspace path");
    assert_eq!(refused.code(), "UNSUPPORTED");
    assert!(
        refused
            .to_string()
            .contains("workspace path not resolvable")
    );
}
