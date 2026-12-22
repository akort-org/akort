use crate::common::*;
use crate::support::ENV;

#[tokio::test]
async fn mesh_runtime_0009_enforces_reserved_ids_transfer_pairing_and_proc_states() {
    let dir = TestDir::new("migration-0009");
    let daemon = open_plain(&dir, ENV, clock());
    let outcomes = daemon
        .host(|tx| {
            let run = |sql: &str| tx.sql.execute(sql, []).is_ok();
            Ok(vec![
                (
                    "paired device",
                    run("INSERT INTO device_keys VALUES ('phone', 'owner', zeroblob(32), zeroblob(32), x'00', '[\"read\"]', 1, 0)"),
                    true,
                ),
                (
                    "peer: device ids are reserved",
                    run("INSERT INTO device_keys VALUES ('peer:env-b', 'owner', zeroblob(32), randomblob(32), x'00', '[]', 1, 0)"),
                    false,
                ),
                (
                    "short public key",
                    run("INSERT INTO mesh_peer_pins (env_id, ed25519_pub, noise_x25519_pub, sealing_x25519_pub, linked_at) VALUES ('env-b', zeroblob(31), zeroblob(32), zeroblob(32), 1)"),
                    false,
                ),
                (
                    "transfer without successor",
                    run("INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, transfer_id, updated_at_ms) VALUES ('acct', 'env', 1, 'draining', 't1', 1)"),
                    false,
                ),
                (
                    "recorded transfer",
                    run("INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, transfer_id, successor_env_id, updated_at_ms) VALUES ('acct', 'env', 1, 'draining', 't1', 'env-b', 1)"),
                    true,
                ),
                (
                    "unknown quarantine state",
                    run("INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state) VALUES ('d', 'a', 'peer_receive', 'done')"),
                    false,
                ),
                (
                    "unknown dispatch credential kind",
                    run("INSERT INTO dispatch_credentials (dispatch_id, credential_id, kind, expires_at_ms) VALUES ('d', 'c', 'bearer', 1)"),
                    false,
                ),
                (
                    "reserved promotion with proc identity",
                    run("INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id, owner_epoch, dispatch_fence, base_sha, dispatched_sha, lease_expires_at, state, promotion_state, updated_cursor, promotion_proc_state, promotion_cgroup_path) VALUES ('d', 'm', 'l', 'a', 'p', 1, 1, 'b', 'd', 0, 'running', 'reserved', 0, 'gated', '/sys/fs/cgroup/x')"),
                    true,
                ),
                (
                    "unknown proc state",
                    run("UPDATE remote_dispatches SET promotion_proc_state = 'zombie' WHERE dispatch_id = 'd'"),
                    false,
                ),
            ])
        })
        .await
        .expect("host")
        .expect("decide");
    for (name, accepted, expected) in outcomes {
        assert_eq!(accepted, expected, "{name}");
    }
    let applied: i64 = daemon
        .query_ledger(|conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 9",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .expect("schema_migrations");
    assert_eq!(applied, 1);
    shutdown(daemon);
    let reopened = open_plain(&dir, ENV, clock());
    let grant = reopened
        .mesh()
        .device_grant("phone")
        .expect("boot reconcile loads device_keys");
    assert!(grant.scopes.contains(akort_daemon::mesh::Scope::Read));
    assert!(!grant.scopes.contains(akort_daemon::mesh::Scope::Write));
    shutdown(reopened);
}

#[tokio::test]
async fn activation_cas_activates_once_and_rejects_replay_under_0009_checks() {
    use akort_daemon::mesh::{Activation, activate_credential_owner};
    let dir = TestDir::new("migration-0009-activation");
    let daemon = open_plain(&dir, ENV, clock());
    let outcome = daemon
        .host(|tx| {
            let sql = tx.sql();
            sql.execute(
                "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, updated_at_ms)
                 VALUES ('acct', 'env-old', 3, 'active', 1)",
                [],
            )
            .expect("successor's view of the account");
            let outbound_draining = sql
                .execute(
                    "INSERT INTO credential_accounts (account_key, owner_env_id, owner_epoch, state, transfer_id, successor_env_id, updated_at_ms)
                     VALUES ('other', 'env', 1, 'draining', 't9', 'env-b', 1)",
                    [],
                )
                .is_ok();
            let activation = Activation {
                account_key: "acct",
                self_env_id: ENV,
                old_owner_env_id: "env-old",
                transfer_id: "t1",
                old_epoch: 3,
                updated_at_ms: 2,
            };
            let first = activate_credential_owner(sql, &activation).expect("cas");
            let replay = activate_credential_owner(sql, &activation).expect("cas");
            let stale = activate_credential_owner(
                sql,
                &Activation {
                    transfer_id: "t2",
                    ..activation
                },
            )
            .expect("cas");
            let row: (String, i64, String, Option<String>, Option<String>) = sql
                .query_row(
                    "SELECT owner_env_id, owner_epoch, state, transfer_id, successor_env_id
                     FROM credential_accounts WHERE account_key = 'acct'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                )
                .expect("row");
            Ok((outbound_draining, first, replay, stale, row))
        })
        .await
        .expect("host")
        .expect("decide");
    let (outbound_draining, first, replay, stale, row) = outcome;
    assert!(
        outbound_draining,
        "an outbound transfer records both transfer_id and successor"
    );
    assert!(first, "the CAS activates exactly once");
    assert!(!replay, "the same proof cannot activate twice");
    assert!(
        !stale,
        "a proof for the old epoch cannot activate after the epoch moved"
    );
    assert_eq!(
        row,
        (
            ENV.to_owned(),
            4,
            "awaiting_reauth".to_owned(),
            Some("t1".to_owned()),
            None
        )
    );
    shutdown(daemon);
}
