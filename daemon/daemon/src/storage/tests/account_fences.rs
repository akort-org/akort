use super::grants::wave4_db;
use super::guardrail_rows::refused_any;
use super::wave4_rows::refused_with;
use super::*;

pub(super) fn local_account(conn: &Connection, id: &str) {
    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, refresh_owner, home_path, created_at_ms, updated_at_ms)
         VALUES (?1, 'codex', ?1, 'local', 0, 'local_harness', '/s/a', 1, 1)",
        params![id],
    )
    .expect("local account");
}

#[test]
fn local_account_homes_pin_once_and_repin_only_with_a_generation_bump() {
    let conn = wave4_db();
    local_account(&conn, "l1");
    conn.execute_batch(
        "UPDATE account_sources SET home_dev = 10, home_ino = 20, home_chain_pins = '[[1,2],[10,20]]'
         WHERE account_id = 'l1'",
    )
    .expect("initial pin needs no bump");
    refused_with(
        &conn,
        "UPDATE account_sources SET home_ino = 21 WHERE account_id = 'l1'",
        "an account binding change must bump its generation",
    );
    refused_with(
        &conn,
        "UPDATE account_sources SET home_chain_pins = '[[3,4],[10,20]]' WHERE account_id = 'l1'",
        "an account binding change must bump its generation",
    );
    refused_with(
        &conn,
        "UPDATE account_sources SET home_ino = 21, generation = 2 WHERE account_id = 'l1'",
        "a home pin is a complete",
    );
    conn.execute_batch(
        "UPDATE account_sources SET home_ino = 21, home_chain_pins = '[[1,2],[10,21]]',
           generation = 2 WHERE account_id = 'l1'",
    )
    .expect("a re-pin with a bump");
    refused_any(
        &conn,
        "UPDATE account_sources SET home_dev = NULL, home_ino = NULL, generation = 3 WHERE account_id = 'l1'",
    );
    refused_any(
        &conn,
        "UPDATE account_sources SET home_chain_pins = NULL, generation = 3 WHERE account_id = 'l1'",
    );
    refused_any(
        &conn,
        "UPDATE account_sources SET home_dev = 11, home_ino = NULL, generation = 3 WHERE account_id = 'l1'",
    );
    refused_any(
        &conn,
        "UPDATE account_sources SET home_dev = 'x', generation = 3 WHERE account_id = 'l1'",
    );
    refused_any(
        &conn,
        "UPDATE account_sources SET home_chain_pins = '{}', generation = 3 WHERE account_id = 'l1'",
    );
    refused_any(
        &conn,
        "UPDATE account_sources SET home_chain_pins = CAST('[]' AS BLOB), generation = 3 WHERE account_id = 'l1'",
    );

    local_account(&conn, "l2");
    refused_any(
        &conn,
        "UPDATE account_sources SET home_dev = 1 WHERE account_id = 'l2'",
    );
    refused_any(
        &conn,
        "UPDATE account_sources SET home_ino = 1 WHERE account_id = 'l2'",
    );
    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, refresh_owner, home_path, home_dev, home_ino, home_chain_pins,
           created_at_ms, updated_at_ms)
         VALUES ('l3', 'codex', 'l3', 'local', 0, 'local_harness', '/s/b', 1, 2, '[[1,2]]', 1, 1)",
        [],
    )
    .expect("a local account inserted pinned");
    for (i, (dev, ino, pins, reason)) in [
        ("10", "20", "NULL"),
        ("NULL", "NULL", "'[[1,2],[10,20]]'"),
        ("10", "NULL", "'[[10,20]]'"),
        ("10", "20", "'[]'"),
        ("10", "20", "'[[1,\"2\"],[10,20]]'"),
        ("10", "20", "'[[1,2,3],[10,20]]'"),
        ("10", "20", "'[1,[10,20]]'"),
        ("10", "20", "'[[1],[10,20]]'"),
        ("10", "20", "'[[1.5,2],[10,20]]'"),
        ("10", "20", "'[[1,2],[99,99]]'"),
        ("10", "20", "'[[10,20],[1,2]]'"),
        ("'x'", "20", "'[[10,20]]'"),
    ]
    .into_iter()
    .map(|(dev, ino, pins)| (dev, ino, pins, "a home pin is a complete"))
    .chain(
        ["CAST('[[10,20]]' AS BLOB)", "'nope'", "'{\"a\":[10,20]}'"]
            .map(|pins| ("10", "20", pins, "account_sources_home_chain_pins")),
    )
    .enumerate()
    {
        let insert = format!(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, refresh_owner, home_path, home_dev, home_ino, home_chain_pins,
               created_at_ms, updated_at_ms)
             VALUES ('bad-pin-{i}', 'codex', 'bad-pin-{i}', 'local', 0, 'local_harness', '/s/x',
                     {dev}, {ino}, {pins}, 1, 1)"
        );
        refused_with(&conn, &insert, reason);
        local_account(&conn, &format!("unpinned-{i}"));
        refused_with(
            &conn,
            &format!(
                "UPDATE account_sources SET home_dev = {dev}, home_ino = {ino}, home_chain_pins = {pins}
                 WHERE account_id = 'unpinned-{i}'"
            ),
            reason,
        );
    }
    refused_any(
        &conn,
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
           priority, refresh_owner, home_path, home_dev, created_at_ms, updated_at_ms)
         VALUES ('l4', 'codex', 'l4', 'local', 0, 'local_harness', '/s/c', 1, 1, 1)",
    );
    for pins in [
        "home_dev, home_ino) VALUES ('c1', 'claude', 'c1', 'cliproxy', 0, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1, 1, 2)",
        "home_chain_pins) VALUES ('c1', 'claude', 'c1', 'cliproxy', 0, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1, '[]')",
        "home_dev, home_ino, home_chain_pins) VALUES ('c1', 'claude', 'c1', 'cliproxy', 0, 'cliproxy', 'https://p.test', 'keychain:p', 1, 1, 1, 2, '[[1,2]]')",
    ] {
        refused_any(
            &conn,
            &format!(
                "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                   priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms, {pins}"
            ),
        );
    }
}

#[test]
fn account_base_urls_carry_a_plain_authority() {
    let conn = wave4_db();
    let insert = |id: &str, url: &str| {
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, enabled, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES (?1, 'claude', ?1, 'custom', 0, 0, 'none', ?2, 'vault:g', 1, 1)",
            params![id, url],
        )
    };
    for (i, url) in [
        "https://proxy.test",
        "http://127.0.0.1:8000/v1",
        "https://[::1]:8443/v1",
        "https://[::1]",
        "https://h/some/path",
        "https://gw.test:65535/v1",
        "https://gw-1.test:1",
        "https://[2001:db8::1]",
        "https://[::]:80",
        "https://[1::]",
        "https://[::1:2:3:4:5:6:7]",
        "https://[1:2:3:4:5:6:7::]",
        "https://[1:2:3:4:5:6::7]",
        "https://[1:2:3:4:5:6:7:8]",
        "https://[fe80::abcd]",
        &format!("https://{}.test", "a".repeat(63)),
        "https://example.test./v1",
        "https://proxy.test.:443/v1",
    ]
    .iter()
    .enumerate()
    {
        insert(&format!("ok{i}"), url).unwrap_or_else(|e| panic!("{url}: {e}"));
    }
    for (i, url) in [
        "https://host:sk-ant-api03-secret",
        "https://host:",
        "https://host:0",
        "https://host:080",
        "https://host:65536",
        "https://host:123456",
        "https:///v1",
        "https://:443",
        "https://[::1",
        "https://[::1]x",
        "https://[::1]:",
        "https://[]:80",
        "https://[zz::1]",
        "https://a b.test",
        "https://a.test/\tx",
        "https://a.test/\u{85}x",
        "https://h_x.test",
        "https://h\u{e9}.test",
        "https://[:::]",
        "https://[:]",
        "https://[1::2::3]",
        "https://[1:2]",
        "https://[1:2:3:4:5:6:7::8]",
        "https://[::1:2:3:4:5:6:7:8]",
        "https://[1:2:3:4:5:6:7:8:9]",
        "https://[:1:2:3:4:5:6:7]",
        "https://[1:2:3:4:5:6:7:]",
        "https://[12345::1]",
        "https://example..test",
        "https://.example.test",
        "https://./v1",
        "https://.:443/v1",
        "https://example.test../v1",
        "https://.example.test./v1",
        "https://-bad.test",
        "https://bad-.test",
        "https://a.-b.test",
        &format!("https://{}.test", "a".repeat(64)),
        &format!("https://{}ab", "a.".repeat(126)),
    ]
    .iter()
    .enumerate()
    {
        match insert(&format!("bad{i}"), url) {
            Err(rusqlite::Error::SqliteFailure(_, Some(message)))
                if message.contains("account_sources_base_url") => {}
            other => panic!("{url:?} must be refused, got {other:?}"),
        }
    }
    refused_any(
        &conn,
        "UPDATE account_sources SET base_url = 'https://host:sk-raw', generation = 2 WHERE account_id = 'ok0'",
    );
    conn.execute_batch(
        "UPDATE account_sources SET base_url = 'https://other.test:8443', generation = 2 WHERE account_id = 'ok0'",
    )
    .expect("a plain authority change with a bump");
}
