use super::grants::wave4_db;
use super::*;

#[test]
fn account_homes_must_be_absolute_for_this_platform() {
    assert!(validate_account_home("").is_err());
    assert!(validate_account_home("accounts/claude/a1").is_err());
    assert!(validate_account_home("/s/accounts/claude/a\0x").is_err());
    #[cfg(unix)]
    {
        assert!(validate_account_home("/s/accounts/claude/a1").is_ok());
        assert!(validate_account_home(r"C:\accounts\a1").is_err());
    }
    #[cfg(windows)]
    {
        assert!(validate_account_home(r"C:\Users\me\akort\accounts\a1").is_ok());
        assert!(validate_account_home(r"\\server\share\akort\a1").is_ok());
        assert!(validate_account_home(r"\accounts\a1").is_err());
    }
}

#[test]
fn sql_accepts_windows_account_homes() {
    let conn = wave4_db();
    for (id, home) in [
        ("w1", r"C:\Users\me\akort\a1"),
        ("w2", r"\\server\share\a2"),
    ] {
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES (?1, 'codex', ?1, 'local', 0, 'local_harness', ?2, 1, 1)",
            params![id, home],
        )
        .expect("platform-neutral home bounds");
    }
    assert!(
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
             VALUES ('w3', 'codex', 'w3', 'local', 0, 'local_harness', ?1, 1, 1)",
            params!["/a\0b"],
        )
        .is_err(),
        "a NUL byte in the home path is refused"
    );
}

/// A file database opened with the daemon's own pragmas, where `recursive_triggers` stays off.
pub(super) fn daemon_configured_db(name: &str) -> (PathBuf, Connection) {
    let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let mut conn = Connection::open(dir.join(DATABASE_FILE)).expect("open");
    configure(&conn).expect("configure");
    migrate_schema(&mut conn).expect("migrate");
    let recursive: i64 = conn
        .query_row("PRAGMA recursive_triggers", [], |row| row.get(0))
        .expect("pragma");
    assert_eq!(
        recursive, 0,
        "the hazard under test needs recursive_triggers off"
    );
    (dir, conn)
}
