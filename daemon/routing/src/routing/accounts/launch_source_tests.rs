use super::super::test_support::{Dir, PROXY, Shown, insert, local};
use super::*;

const PROXIED: &str = "proxied";

fn state(dir: &Dir) -> PathBuf {
    dir.0.join("state")
}

fn database(dir: &Dir) -> Connection {
    let mut sql = Connection::open(state(dir).join(crate::storage::DATABASE_FILE)).unwrap();
    crate::storage::migrate_schema(&mut sql).unwrap();
    sql
}

fn add_proxied(sql: &Connection, enabled: bool) {
    let account = NewAccount {
        account_id: PROXIED.into(),
        provider: "claude".into(),
        provider_account_id: "org-proxied".into(),
        priority: 0,
        binding: Binding::Cliproxy {
            base_url: PROXY.into(),
            secret_ref: account_secret_ref(SecretScheme::Vault, "claude", PROXIED),
        },
    };
    insert(sql, &account, &account.binding, None, enabled, 1).unwrap();
}

#[tokio::test]
async fn a_row_is_reported_with_its_kind_state_and_current_generation() {
    let dir = Dir::new();
    let sql = database(&dir);
    let pool = dir.pool(Arc::new(Shown::default()));
    pool.register(&sql, &local(&pool, "own"), 1).await.unwrap();
    add_proxied(&sql, false);
    let read = |id: &str| launch_source_kind(&state(&dir), id).unwrap().unwrap();

    let own = read("own");
    assert_eq!(own.kind, v1::AccountSourceKind::Local);
    assert!(own.enabled && own.verified);
    let renamed = set_label(&sql, "own", "New name", 2).unwrap();
    assert!(renamed.generation > own.generation);
    assert_eq!(read("own").generation, renamed.generation);

    let proxied = read(PROXIED);
    assert_eq!(proxied.kind, v1::AccountSourceKind::Cliproxy);
    assert!(!proxied.enabled && proxied.verified);
}

#[tokio::test]
async fn a_row_in_a_pending_move_is_not_verified() {
    let dir = Dir::new();
    let sql = database(&dir);
    let pool = dir.pool(Arc::new(Shown::default()));
    pool.register(&sql, &local(&pool, "own"), 1).await.unwrap();
    add_proxied(&sql, false);
    sql.execute(
        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
           to_account_id, reason, outcome, started_at_ms)
         VALUES ('m1', ?1, 'claude', 'own', ?2, ?3, 'pending', 1)",
        params![MOVE_AGENT_ID, PROXIED, MOVE_REASON],
    )
    .unwrap();
    for id in ["own", PROXIED] {
        let row = launch_source_kind(&state(&dir), id).unwrap().unwrap();
        assert!(!row.verified, "{id}");
    }
}

#[test]
fn only_a_missing_database_is_no_answer() {
    let dir = Dir::new();
    assert_eq!(launch_source_kind(&state(&dir), "own"), Ok(None));
    drop(database(&dir));
    let missing = launch_source_kind(&state(&dir), "own").unwrap_err();
    assert!(missing.contains("not registered"), "{missing}");

    let broken = Dir::new();
    let file = state(&broken).join(crate::storage::DATABASE_FILE);
    std::fs::write(file, "not a database, but long enough to be read as one").unwrap();
    let refused = launch_source_kind(&state(&broken), "own").unwrap_err();
    assert!(refused.contains("unreadable"), "{refused}");
}
