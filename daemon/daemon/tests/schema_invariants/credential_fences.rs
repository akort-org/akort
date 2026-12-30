use rusqlite::Connection;

use super::support::fresh_db;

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
        .expect("account row");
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
async fn credential_accounts_and_issuances_are_fenced() {
    let (_dir, conn) = fresh_db("credential-fences");
    conn.execute(
        "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
         VALUES ('acct', 'env', 1, 'active', 1)",
        [],
    )
    .expect("account defaults to oauth_lease");
    assert_credential_fences(&conn);
}
