use akort_daemon::clock::digest_hex;
use akort_daemon::storage::migrate_through;
use akort_daemon::{AkortDaemon, DaemonConfig, DaemonError};

use super::peer_lane_support::{db, fresh_db};
use super::released::{CHECKSUMS, all_rows, released};
use super::rollbacks::{
    ROLLBACK_0012, ROLLBACK_0013, ROLLBACK_0015, ROLLBACK_0016, ROLLBACK_0017, ROLLBACK_0018,
    ROLLBACK_0019, ROLLBACK_0020, ROLLBACK_0021, SCHEMA, rollback_0022,
};
use super::rowid_0014::{rollback_0014, shipped_0014};
use super::support::{ENV, MIGRATION_SQLS};
use super::wave4_schema::assert_wave4_schema;
use super::wave4_support::predecessor_tables;
use crate::common::*;

#[tokio::test]
async fn wave4_0012_upgrade_keeps_receipts_the_daemon_wrote() {
    let reference = TestDir::new("migration-0012-native-reference");
    let mut conn = db(&reference);
    migrate_through(&mut conn, 11).expect("reference 0011 schema");
    let schema_0011 = all_rows(&conn, SCHEMA);
    drop(conn);

    let dir = TestDir::new("migration-0012-native");
    let daemon = open_seeded(&dir, clock());
    install_probe_policy(&daemon).await;
    shutdown(daemon);
    let conn = db(&dir);
    rollback_0022(&conn);
    conn.execute_batch(ROLLBACK_0021).expect("0020 shape");
    conn.execute_batch(ROLLBACK_0020).expect("0019 shape");
    conn.execute_batch(ROLLBACK_0019).expect("0018 shape");
    conn.execute_batch(ROLLBACK_0018).expect("0017 shape");
    conn.execute_batch(ROLLBACK_0017).expect("0016 shape");
    conn.execute_batch(ROLLBACK_0016).expect("0015 shape");
    conn.execute_batch(ROLLBACK_0015).expect("0014 shape");
    conn.execute_batch(&rollback_0014()).expect("0013 shape");
    conn.execute_batch(ROLLBACK_0013).expect("0012 shape");
    conn.execute_batch(ROLLBACK_0012).expect("0011 shape");
    assert_eq!(
        all_rows(&conn, SCHEMA),
        schema_0011,
        "the rollback is a real 0011 schema"
    );
    assert_eq!(all_rows(&conn, CHECKSUMS), released(11));
    let receipts = all_rows(&conn, predecessor_tables(11)[0]);
    assert!(!receipts.is_empty(), "the daemon wrote receipts at 0011");
    drop(conn);

    let shipped_0013 = digest_hex(&[MIGRATION_SQLS[12].1.as_bytes()]);
    for pass in ["upgrade", "reopen"] {
        shutdown(open_seeded(&dir, clock()));
        let conn = db(&dir);
        let after = all_rows(&conn, CHECKSUMS);
        assert_eq!(
            &after[..12],
            released(12).as_slice(),
            "{pass}: released checksums"
        );
        assert_eq!(after.len(), 22, "{pass}: 0013 to 0022 applied once");
        assert_eq!(
            after[12],
            vec![13.into(), shipped_0013.clone().into()],
            "{pass}: 0013 records the shipped sql"
        );
        assert_eq!(
            after[13],
            vec![14.into(), shipped_0014().into()],
            "{pass}: 0014 records the shipped sql"
        );
        assert_eq!(
            all_rows(&conn, predecessor_tables(11)[0]),
            receipts,
            "{pass}: daemon-written receipts survive"
        );
    }
}

#[tokio::test]
async fn wave4_0012_on_a_fresh_db() {
    let (_dir, conn) = fresh_db("migration-0012-fresh");
    assert_wave4_schema(&conn);
}

#[tokio::test]
async fn wave4_0013_on_a_fresh_db() {
    let (_dir, conn) = fresh_db("migration-0013-fresh");
    assert_wave4_schema(&conn);
}

#[tokio::test]
async fn a_db_with_a_tampered_0013_checksum_is_refused() {
    let (dir, conn) = fresh_db("migration-0013-tampered");
    conn.execute(
        "UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 13",
        [],
    )
    .expect("tamper");
    drop(conn);
    match AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ENV, ENV)
            .with_clock(clock()),
    ) {
        Err(DaemonError::MigrationChecksum {
            version, recorded, ..
        }) => assert_eq!((version, recorded.as_str()), (13, "tampered")),
        Err(other) => panic!("expected a checksum refusal, got {other}"),
        Ok(daemon) => {
            shutdown(daemon);
            panic!("a tampered-0013 database opened");
        }
    }
}

#[tokio::test]
async fn a_db_with_a_tampered_0012_checksum_is_refused() {
    let (dir, conn) = fresh_db("migration-0012-tampered");
    conn.execute(
        "UPDATE schema_migrations SET checksum = 'tampered' WHERE version = 12",
        [],
    )
    .expect("tamper");
    drop(conn);
    match AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ENV, ENV)
            .with_clock(clock()),
    ) {
        Err(DaemonError::MigrationChecksum {
            version, recorded, ..
        }) => assert_eq!((version, recorded.as_str()), (12, "tampered")),
        Err(other) => panic!("expected a checksum refusal, got {other}"),
        Ok(daemon) => {
            shutdown(daemon);
            panic!("a tampered-0012 database opened");
        }
    }
}
