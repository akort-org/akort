use std::path::PathBuf;

use akort_daemon_kernel::test_support::TempDir;

use super::*;
use crate::home::ensure_xdg_home_dirs;

/// A database as OpenCode 2.6.7 leaves it after its one import.
fn used_home(name: &str) -> (TempDir, PathBuf) {
    let dir = TempDir::new(name);
    let home = dir.0.join("home");
    crate::create_private_dir(&home).unwrap();
    ensure_xdg_home_dirs(&home).unwrap();
    let db = home.join(".xdg/data/opencode/opencode.db");
    Connection::open(&db)
        .unwrap()
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE credential (id TEXT PRIMARY KEY, integration_id TEXT, value TEXT NOT NULL);
             CREATE TABLE migration (id TEXT PRIMARY KEY, time_completed INTEGER NOT NULL);
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY);
             CREATE TRIGGER planted AFTER DELETE ON credential BEGIN DELETE FROM session_v2; END;
             INSERT INTO credential VALUES ('cred_1', 'openai', '{}'), ('cred_2', 'anthropic', '{}');
             INSERT INTO migration VALUES ('20260611035744_credential', 1), ('20260805200742_import_legacy_credentials', 1);
             INSERT INTO session_v2 VALUES ('ses_1');",
        )
        .unwrap();
    (dir, db)
}

fn count(db: &Path, table: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn the_import_runs_again_and_sessions_stay() {
    let (dir, db) = used_home("opencode-reimport");
    forget_imported_login(&dir.0.join("home")).unwrap();
    assert_eq!(count(&db, "credential"), 0);
    assert_eq!(count(&db, "migration"), 1, "only the import is undone");
    assert_eq!(
        count(&db, "session_v2"),
        1,
        "the agent's trigger did not run"
    );
    forget_imported_login(&dir.0.join("home")).expect("repeating it is harmless");
}

#[test]
fn a_new_home_needs_nothing_and_a_bad_database_refuses_the_launch() {
    let (dir, db) = used_home("opencode-reimport-bad");
    let home = dir.0.join("home");
    for side in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(db.with_file_name(format!("opencode.db{side}")));
    }
    forget_imported_login(&home).expect("no database yet");
    let refused = || {
        let done = forget_imported_login(&home);
        assert!(matches!(done, Err(PoolError::LaunchRefused(_))), "{done:?}");
    };
    std::fs::write(&db, "x".repeat(4096)).unwrap();
    refused();
    std::fs::remove_file(&db).unwrap();
    let outside = dir.0.join("outside");
    std::fs::write(&outside, "kept").unwrap();
    std::os::unix::fs::symlink(&outside, &db).unwrap();
    refused();
    std::fs::remove_file(&db).unwrap();
    std::fs::write(&db, "").unwrap();
    std::os::unix::fs::symlink(&outside, db.with_file_name("opencode.db-wal")).unwrap();
    refused();
    assert_eq!(std::fs::read(&outside).unwrap(), b"kept");
}
