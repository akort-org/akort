use rusqlite::Connection;

use crate::common::*;
use crate::support::ENV;

fn credential_fence_outcomes(conn: &Connection) -> Vec<(&'static str, bool)> {
    let run = |sql: &str| conn.execute(sql, []).is_ok();
    vec![
        (
            "kind is fixed at enrollment",
            run("UPDATE credential_accounts SET kind = 'static' WHERE account_key = 'acct'"),
        ),
        (
            "unknown kind",
            run(
                "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, kind, updated_at_ms) VALUES ('bad', 'env', 1, 'active', 'cli', 1)",
            ),
        ),
        (
            "first issuance",
            run(
                "INSERT INTO credential_issuances (account_key, peer_env_id, owner_epoch, grant_generation, token_generation, token_revision, expires_at_ms) VALUES ('acct', 'env-b', 1, 1, 1, 1, 10)",
            ),
        ),
        (
            "duplicate issuance tuple",
            run(
                "INSERT INTO credential_issuances (account_key, peer_env_id, owner_epoch, grant_generation, token_generation, token_revision, expires_at_ms) VALUES ('acct', 'env-b', 1, 1, 1, 2, 20)",
            ),
        ),
    ]
}

fn assert_credential_fences(conn: &Connection) {
    let (kind, revision): (String, i64) = conn
        .query_row(
            "SELECT kind, token_revision FROM credential_accounts WHERE account_key = 'acct'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("0009-shaped row survives 0010");
    assert_eq!((kind.as_str(), revision), ("oauth_lease", 0));
    assert_eq!(
        credential_fence_outcomes(conn),
        vec![
            ("kind is fixed at enrollment", false),
            ("unknown kind", false),
            ("first issuance", true),
            ("duplicate issuance tuple", false),
        ]
    );
    let index: String = conn
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'credential_issuances'
               AND name = 'credential_issuances_peer_expiry_idx'",
            [],
            |row| row.get(0),
        )
        .expect("peer/expiry index");
    assert_eq!(index, "credential_issuances_peer_expiry_idx");
}

#[tokio::test]
async fn credential_fences_0010_on_a_fresh_db() {
    let dir = TestDir::new("migration-0010-fresh");
    let daemon = open_plain(&dir, ENV, clock());
    shutdown(daemon);
    let conn = Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
    conn.execute(
        "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
         VALUES ('acct', 'env', 1, 'active', 1)",
        [],
    )
    .expect("account defaults to oauth_lease");
    assert_credential_fences(&conn);
}

#[tokio::test]
async fn credential_fences_0010_upgrade_from_0009() {
    let dir = TestDir::new("migration-0010-upgrade");
    shutdown(open_plain(&dir, ENV, clock()));
    {
        // Roll the database back to its 0009 shape, with a pre-0010 credential row.
        let conn =
            Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
        conn.execute_batch(
            "DROP TRIGGER credential_accounts_kind_immutable;
             DROP TABLE credential_issuances;
             ALTER TABLE credential_accounts DROP COLUMN kind;
             ALTER TABLE credential_accounts DROP COLUMN token_revision;
             ALTER TABLE credential_accounts DROP COLUMN activation_acked_at_ms;
             ALTER TABLE credential_accounts DROP COLUMN activated_transfer_id;
             DELETE FROM schema_migrations WHERE version = 10;
             INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
             VALUES ('acct', 'env', 1, 'active', 1);",
        )
        .expect("0009 shape");
    }
    shutdown(open_plain(&dir, ENV, clock()));
    let conn = Connection::open(dir.path().join(akort_daemon::storage::DATABASE_FILE)).expect("db");
    let applied: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM schema_migrations WHERE version = 10",
            [],
            |row| row.get(0),
        )
        .expect("migration row");
    assert_eq!(applied, 1);
    assert_credential_fences(&conn);
}
