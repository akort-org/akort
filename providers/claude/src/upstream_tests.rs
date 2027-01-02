use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_kernel::storage::DATABASE_FILE;
use akort_daemon_kernel::test_support::{self as ts, TempDir};
use akort_daemon_routing::routing::accounts::{SecretScheme, account_secret_ref};
use akort_providers::pool::{LaunchSpec, Prepared, RuntimeAdapter, SessionBinding};
use rusqlite::{Connection, params};

use super::*;
use crate::launch::launch_args;
use crate::{ClaudeCli, ClaudeConfig, McpBridge};

#[cfg(target_os = "linux")]
#[path = "upstream_launch_tests.rs"]
mod whole_launch;

const CLIENT_KEY: &str = "client-key-never-shown";
const PROXIED: &str = "proxied";

fn grant(generation: u64) -> UpstreamGrant {
    UpstreamGrant {
        account_key: PROXIED.into(),
        generation,
        base_url: "http://127.0.0.1:8317/v1/".into(),
        client_key: CLIENT_KEY.to_owned().into(),
        loopback: Some(([127, 0, 0, 1], 8317).into()),
    }
}

/// A state folder whose database has one enabled CLIProxy account of generation 1.
fn proxied_state() -> (TempDir, PathBuf, Connection) {
    let dir = TempDir::new("cu");
    let state = dir.0.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let mut sql = Connection::open(state.join(DATABASE_FILE)).unwrap();
    akort_daemon_kernel::storage::migrate_schema(&mut sql).unwrap();
    sql.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
         VALUES (?1, 'claude', ?1, 'cliproxy', 0, 1, 'cliproxy', 'https://proxy.example', ?2, 1, 1)",
        params![
            PROXIED,
            account_secret_ref(SecretScheme::Vault, "claude", PROXIED)
        ],
    )
    .unwrap();
    (dir, state, sql)
}

fn refusal(result: Result<(), PoolError>) -> String {
    match result {
        Err(PoolError::LaunchRefused(reason)) => reason,
        other => panic!("not refused: {other:?}"),
    }
}

#[test]
fn a_cliproxy_account_launches_only_with_a_grant_of_its_current_generation() {
    let (_dir, state, sql) = proxied_state();
    let key = ts::key("a1", "claude", PROXIED);
    let check = |grant: Option<&UpstreamGrant>| check_account(&state, &key, grant);

    check(Some(&grant(1))).unwrap();
    let missing = refusal(check(None));
    assert!(missing.contains("no client key"), "{missing}");
    let other = UpstreamGrant {
        account_key: "someone-else".into(),
        ..grant(1)
    };
    assert!(refusal(check(Some(&other))).contains("cannot serve"));

    sql.execute(
        "UPDATE account_sources SET generation = 2 WHERE account_id = ?1",
        [PROXIED],
    )
    .unwrap();
    let stale = refusal(check(Some(&grant(1))));
    assert!(stale.contains("changed while"), "{stale}");
    assert!(!stale.contains(CLIENT_KEY));
    check(Some(&grant(2))).unwrap();

    sql.execute(
        "UPDATE account_sources SET enabled = 0 WHERE account_id = ?1",
        [PROXIED],
    )
    .unwrap();
    assert!(refusal(check(Some(&grant(2)))).contains("is disabled"));
}

#[test]
fn an_unreadable_database_refuses_and_a_grant_needs_a_database() {
    let dir = TempDir::new("claude-upstream-db");
    std::fs::create_dir_all(&dir.0).unwrap();
    let key = ts::key("a1", "claude", PROXIED);
    check_account(&dir.0, &key, None).unwrap();
    let unchecked = refusal(check_account(&dir.0, &key, Some(&grant(1))));
    assert!(unchecked.contains("no account database"), "{unchecked}");

    let garbage = "not a database, but long enough to be read as one";
    std::fs::write(dir.0.join(DATABASE_FILE), garbage).unwrap();
    for grant in [None, Some(&grant(1))] {
        let refused = refusal(check_account(&dir.0, &key, grant));
        assert!(refused.contains("unreadable"), "{refused}");
    }
}

#[test]
fn the_settings_file_is_private_follows_no_link_and_the_key_stays_out_of_argv_and_debug() {
    let home = TempDir::new("claude-upstream-home");
    let place = home.0.join("launch_context/own.json");
    std::fs::create_dir_all(place.parent().unwrap()).unwrap();
    let outside = home.0.join("outside");
    std::fs::write(&outside, "untouched").unwrap();
    std::os::unix::fs::symlink(&outside, &place).unwrap();

    let grant = grant(1);
    let link = refusal(write_settings(&place, &grant).map(drop));
    assert!(!link.contains(CLIENT_KEY), "{link}");
    std::fs::remove_file(&place).unwrap();
    let file = write_settings(&place, &grant).unwrap();
    assert_eq!(file, place.canonicalize().unwrap());
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "untouched");
    let found = std::fs::symlink_metadata(&file).unwrap();
    assert!(found.is_file());
    assert_eq!(found.permissions().mode() & 0o777, 0o600);
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        settings,
        serde_json::json!({"env": {
            "ANTHROPIC_BASE_URL": "http://127.0.0.1:8317",
            "ANTHROPIC_AUTH_TOKEN": CLIENT_KEY,
        }})
    );

    let bridge = McpBridge {
        command: "/bin/true".into(),
        args: Vec::new(),
    };
    let spec = LaunchSpec {
        upstream: Some(Arc::new(grant)),
        ..LaunchSpec::default()
    };
    let args = |settings: Option<&Path>| {
        let config = ClaudeConfig::default();
        launch_args(
            &config,
            &bridge,
            Path::new("/socks"),
            &spec,
            settings,
            None,
            "s",
        )
    };
    let with = args(Some(&file));
    let at = with.iter().position(|arg| arg == "--settings").unwrap();
    assert_eq!(Path::new(&with[at + 1]), file);
    assert!(!with.iter().any(|arg| arg.contains(CLIENT_KEY)), "{with:?}");
    assert!(!format!("{spec:?}").contains(CLIENT_KEY));
    // The old file is still there, and a launch without a grant does not name it.
    assert!(!args(None).iter().any(|arg| arg == "--settings"));
}

#[test]
fn the_base_loses_one_v1_and_an_unsafe_address_is_refused() {
    for (base, expected) in [
        ("https://proxy.example", "https://proxy.example"),
        ("https://proxy.example/v1", "https://proxy.example"),
        (
            "https://proxy.example/claude/v1/",
            "https://proxy.example/claude",
        ),
    ] {
        assert_eq!(base_url(base).unwrap(), expected, "{base}");
    }
    for unsafe_base in ["http://proxy.example", "https://user:pw@proxy.example"] {
        assert!(
            matches!(base_url(unsafe_base), Err(PoolError::LaunchRefused(_))),
            "{unsafe_base}"
        );
    }
}

#[tokio::test]
async fn a_refused_proxy_launch_starts_nothing_and_makes_no_home() {
    let (dir, state, _sql) = proxied_state();
    let cli = ClaudeCli::new(
        Arc::new(ProcfsHost),
        ClaudeConfig {
            binary: "/bin/true".into(),
            state_dir: Some(state.clone()),
            mcp_bridge: Some(McpBridge {
                command: "/bin/true".into(),
                args: Vec::new(),
            }),
            ..ClaudeConfig::default()
        },
    );
    let spec = LaunchSpec {
        cwd: dir.0.clone(),
        ..LaunchSpec::default()
    };
    let key = ts::key("a1", "claude", PROXIED);
    let binding = SessionBinding::fresh(Prepared::default());
    let refused = refusal(cli.spawn(&key, &spec, &binding).await.map(drop));
    assert!(refused.contains("no client key"), "{refused}");
    assert!(!state.join("agent-home").exists());
    assert!(!state.join("accounts").exists());
}
