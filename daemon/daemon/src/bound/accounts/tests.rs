use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::params;

use super::{LoginTarget, PreparedLogin, prepare_login};
use crate::routing::accounts::test_support::{Dir, Shown, local};
use crate::routing::accounts::{LocalLoginConfig, LocalLoginOutcome, MOVE_AGENT_ID};

#[cfg(unix)]
fn login_target(dir: &Dir, source_id: &str, provider: &str) -> LoginTarget {
    LoginTarget {
        state_dir: dir.0.join("state"),
        database: dir.0.join("state").join("accounts-test.sqlite"),
        source_id: source_id.into(),
        provider: provider.into(),
        named: None,
    }
}

#[cfg(unix)]
fn refusal(prepared: Result<PreparedLogin, LocalLoginOutcome>) -> Option<&'static str> {
    match prepared {
        Err(LocalLoginOutcome::Refused {
            reason: Cow::Borrowed(reason),
        }) => Some(reason),
        _ => None,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn p1_6_a_fresh_login_prepares_its_own_home_and_refuses_providers_without_a_cli() {
    let dir = Dir::new();
    let config = LocalLoginConfig::cli_defaults();
    assert_eq!(
        refusal(prepare_login(
            &login_target(&dir, "", "local_v1"),
            "s1",
            &config
        )),
        Some("provider has no interactive CLI login")
    );
    assert!(!dir.0.join("state/accounts/local_v1/s1").exists());
    let prepared = prepare_login(&login_target(&dir, "", "claude"), "s3", &config)
        .unwrap_or_else(|_| panic!("fresh login prepared"));
    assert_eq!(prepared.command.args, ["auth", "login"]);
    assert_eq!(prepared.home, dir.0.join("state/accounts/claude/s3"));
    assert!(prepared.home.join(".xdg/config").is_dir());
}

#[cfg(unix)]
#[tokio::test]
async fn p1_2_a_relogin_reuses_only_its_pinned_unmoving_managed_home_and_never_recreates_it() {
    let dir = Dir::new();
    let conn = dir.db();
    let config = LocalLoginConfig::cli_defaults();
    let pool = dir.pool(Arc::new(Shown::default()));
    pool.register(&conn, &local(&pool, "a1"), 1).await.unwrap();
    let home = pool.local_home("claude", "a1");
    let prepared = prepare_login(&login_target(&dir, "a1", ""), "s-ok", &config)
        .unwrap_or_else(|_| panic!("relogin prepared"));
    assert_eq!(
        (prepared.provider.as_str(), &prepared.home),
        ("claude", &home)
    );

    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, home_path, generation, created_at_ms, updated_at_ms)
             VALUES ('raw', 'claude', 'org-raw', 'local', 0, 0, 'local_harness', ?1, 1, 1, 1)",
        params![dir.0.join("home/.claude").to_string_lossy()],
    )
    .unwrap();
    assert_eq!(
        refusal(prepare_login(
            &login_target(&dir, "raw", ""),
            "s-raw",
            &config
        )),
        Some("unmanaged local home")
    );
    assert_eq!(
        refusal(prepare_login(
            &login_target(&dir, "absent", ""),
            "s-x",
            &config
        )),
        Some("not a Local account source")
    );

    conn.execute(
        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
               to_account_id, reason, outcome, started_at_ms)
             VALUES ('m1', ?1, 'claude', 'a1', 'other', 'test move', 'pending', 1)",
        params![MOVE_AGENT_ID],
    )
    .unwrap();
    assert_eq!(
        refusal(prepare_login(
            &login_target(&dir, "a1", ""),
            "s-mv",
            &config
        )),
        Some("account source has a pending move")
    );
    conn.execute(
        "UPDATE rotation_attempts SET outcome = 'failed', finished_at_ms = 2",
        [],
    )
    .unwrap();

    std::fs::remove_dir_all(&home).unwrap();
    assert_eq!(
        refusal(prepare_login(
            &login_target(&dir, "a1", ""),
            "s-del",
            &config
        )),
        Some("local home failed isolation or pin check")
    );
    assert!(!home.exists(), "a relogin never recreates a deleted home");
    dir.pool(Arc::new(Shown::default()))
        .prepare_local_home("claude", "a1")
        .unwrap();
    assert_eq!(
        refusal(prepare_login(
            &login_target(&dir, "a1", ""),
            "s-rep",
            &config
        )),
        Some("local home failed isolation or pin check")
    );
}
