use std::sync::Arc;

use akort_daemon::routing::accounts::{AccountPool, Binding, SecretScheme, account_secret_ref};
use akort_daemon::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader};
use akort_daemon::storage::migrate_through;
use akort_daemon::{Io, v1};

use crate::common::*;
use crate::peer_lane_support::db;
use crate::support::ENV;
use crate::wave4_support::assert_wave4_upgrade;

#[tokio::test]
async fn wave4_0012_upgrade_from_a_real_0008_db() {
    assert_wave4_upgrade("migration-0012-from-0008", 8);
}

#[tokio::test]
async fn wave4_0012_upgrade_from_a_real_0011_db() {
    assert_wave4_upgrade("migration-0012-from-0011", 11);
}

#[tokio::test]
async fn wave4_0013_upgrade_from_a_real_0012_db() {
    assert_wave4_upgrade("migration-0013-from-0012", 12);
}

fn proxy_auth_file(auth_index: &str) -> AuthFile {
    AuthFile {
        auth_index: auth_index.into(),
        provider: "claude".into(),
        email: None,
        label: None,
        status: None,
        disabled: false,
        quota: None,
        cooldowns: Vec::new(),
    }
}

struct EnabledProxyReader;

impl ProxyReader for EnabledProxyReader {
    fn auth_files<'a>(
        &'a self,
        _base_url: &'a str,
        _secret_ref: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        let files = vec![proxy_auth_file("p1"), proxy_auth_file("p2")];
        Box::pin(async move { Ok(files) })
    }
}

#[tokio::test]
async fn wave4_0013_normalizes_legacy_leading_zero_ports_and_allows_reenable() {
    let dir = TestDir::new("migration-0013-leading-zero-ports");
    let p1_ref = account_secret_ref(SecretScheme::Keychain, "claude", "p1");
    let p2_ref = account_secret_ref(SecretScheme::Keychain, "claude", "p2");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 12).expect("migrate through 12");
        conn.execute_batch(&format!(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES ('p1', 'claude', 'org-p1', 'cliproxy', 0, 0, 'cliproxy',
                     'https://proxy.test:0443/v1', '{p1_ref}', 1, 1),
                    ('p2', 'claude', 'org-p2', 'cliproxy', 0, 0, 'cliproxy',
                     'https://proxy.test.:0443/v1', '{p2_ref}', 1, 1),
                    ('v6', 'claude', 'v6', 'custom', 0, 0, 'none',
                     'https://[::1]:08443', 'vault:g', 1, 1),
                    ('ok', 'claude', 'ok', 'custom', 0, 0, 'none',
                     'https://ok.test:443/v1', 'vault:g', 1, 1);"
        ))
        .expect("legacy leading-zero ports");
    }

    let daemon = open_plain(&dir, ENV, clock());
    let rows: Vec<(String, String, i64)> = daemon
        .query_ledger(|conn| {
            let mut stmt = conn.prepare(
                "SELECT account_id, base_url, generation FROM account_sources ORDER BY account_id",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .expect("account sources after 0013");
    shutdown(daemon);
    assert_eq!(
        rows,
        vec![
            ("ok".to_owned(), "https://ok.test:443/v1".to_owned(), 1),
            ("p1".to_owned(), "https://proxy.test:443/v1".to_owned(), 2),
            ("p2".to_owned(), "https://proxy.test.:443/v1".to_owned(), 2),
            ("v6".to_owned(), "https://[::1]:8443".to_owned(), 2),
        ],
        "leading-zero ports are normalized as a binding change"
    );
    for (id, upstream, base_url) in [
        ("p1", "org-p1", "https://proxy.test:443/v1"),
        ("p2", "org-p2", "https://proxy.test.:443/v1"),
    ] {
        akort_proto::validate_account_source(&v1::AccountSource {
            kind: Some(v1::AccountSourceKind::Cliproxy as i32),
            harness_key: "claude".into(),
            upstream_identity: upstream.into(),
            base_url: Some(base_url.into()),
            secret_ref: Some(account_secret_ref(SecretScheme::Keychain, "claude", id)),
            refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
            generation: 2,
            ..Default::default()
        })
        .expect("the normalized source validates");
    }
    let conn = db(&dir);
    let pool = AccountPool::new(dir.path(), None, Arc::new(EnabledProxyReader)).expect("pool");
    let p1 = pool
        .enable(&conn, "p1", 10)
        .await
        .expect("re-enable migrated p1");
    let p2 = pool
        .enable(&conn, "p2", 11)
        .await
        .expect("re-enable migrated p2");
    assert!(p1.enabled && p1.generation == 2);
    assert!(matches!(
        p1.binding,
        Binding::Cliproxy { ref base_url, .. } if base_url == "https://proxy.test:443/v1"
    ));
    assert!(p2.enabled && p2.generation == 2);
    assert!(matches!(
        p2.binding,
        Binding::Cliproxy { ref base_url, .. } if base_url == "https://proxy.test.:443/v1"
    ));
}

#[tokio::test]
async fn wave4_0013_guardrail_legacy_id_avoids_existing_collision() {
    let dir = TestDir::new("migration-0013-guardrail-legacy-id");
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, 12).expect("migrate through 12");
        conn.execute_batch(
            "INSERT INTO guardrail_events (rowid, event_id, mission_id, kind, occurred_at)
             VALUES (1, NULL, 'm', 'stale_sha_blocked', 't1'),
                    (2, 'legacy-1', 'm', 'stale_sha_blocked', 't2'),
                    (-1, NULL, 'm', 'stale_sha_blocked', 't3'),
                    (4, 'legacy--1', 'm', 'stale_sha_blocked', 't4');",
        )
        .expect("legacy guardrail rows");
    }
    shutdown(open_plain(&dir, ENV, clock()));
    let conn = db(&dir);
    let rows: Vec<(String, String, String)> = conn
        .prepare("SELECT event_id, typeof(event_id), occurred_at FROM guardrail_events ORDER BY occurred_at")
        .expect("prepare")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows");
    assert_eq!(rows.len(), 4, "all legacy guardrail rows survive: {rows:?}");
    assert_eq!(rows[1], ("legacy-1".into(), "text".into(), "t2".into()));
    assert_eq!(rows[3], ("legacy--1".into(), "text".into(), "t4".into()));
    for (index, legacy) in [(0, "legacy-1"), (2, "legacy--1")] {
        assert_eq!(rows[index].1, "text", "fallback {index} is text: {rows:?}");
        assert!(!rows[index].0.is_empty());
        assert_ne!(
            rows[index].0, legacy,
            "the fallback id avoids the existing {legacy}"
        );
    }
    let mut ids: Vec<&str> = rows.iter().map(|(id, _, _)| id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 4, "signed fallback ids are distinct: {rows:?}");
}
