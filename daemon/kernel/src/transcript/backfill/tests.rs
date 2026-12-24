use std::cell::Cell;
use std::path::PathBuf;

use akort_proto::v1;
use prost::Message;
use rusqlite::{Connection, params};

use super::{FIRST_BATCH, NEXT_BATCH, STORED, needed_bytes};
use crate::error::DaemonError;
use crate::storage::migrate_probed;
use crate::transcript::sql::tests::assert_seeks;
use crate::transcript::test_support::{recounted, row};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn old_ledger(items: &[v1::TranscriptItem]) -> (Scratch, Connection) {
    let dir = std::env::temp_dir().join(format!("akort-backfill-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("dir");
    let mut conn = Connection::open(dir.join("ledger.sqlite3")).expect("open");
    migrate_probed(&mut conn, 19, &|_| panic!("0019 moves no row")).expect("0019");
    for item in items {
        conn.execute(
            "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('transcript', ?1, ?2, 7)",
            params![crate::state::ref_id(&item.r#ref), item.encode_to_vec()],
        )
        .expect("row");
    }
    (Scratch(dir), conn)
}

fn version(conn: &Connection) -> i64 {
    let newest = "SELECT MAX(version) FROM schema_migrations";
    conn.query_row(newest, [], |row| row.get(0))
        .expect("version")
}

fn stored(conn: &Connection) -> i64 {
    let rows = "SELECT COUNT(*) FROM entities WHERE kind = 'transcript'";
    conn.query_row(rows, [], |row| row.get(0)).expect("count")
}

#[test]
fn too_little_free_space_names_both_sizes_and_changes_nothing() {
    let items: Vec<_> = (0..700)
        .map(|n| row(&format!("i-{n:03}"), "t", n))
        .collect();
    let (dir, mut conn) = old_ledger(&items);
    let bytes = items.iter().map(|item| 5 + item.encoded_len() as u64).sum();
    let needed = needed_bytes(700, bytes);

    let error = migrate_probed(&mut conn, i64::MAX, &|asked| {
        assert_eq!(asked, dir.0.canonicalize().expect("dir"));
        Ok(needed - 1)
    })
    .expect_err("one byte short")
    .to_string();
    for part in [needed.to_string(), (needed - 1).to_string(), "700".into()] {
        assert!(error.contains(&part), "{part} in {error}");
    }
    assert_eq!((version(&conn), stored(&conn)), (19, 700));

    let failed = migrate_probed(&mut conn, i64::MAX, &|_| {
        Err(DaemonError::Io(std::io::Error::other("statvfs")))
    });
    assert!(
        failed.is_err(),
        "an unreadable filesystem is not assumed free"
    );
    assert_eq!((version(&conn), stored(&conn)), (19, 700));

    migrate_probed(&mut conn, i64::MAX, &|_| Ok(needed)).expect("exactly enough");
    assert_eq!(version(&conn), crate::storage::LATEST_SCHEMA_VERSION);
    assert_eq!(stored(&conn), 0);
    let (rows, _) = recounted(&conn);
    assert_eq!(rows.len(), 700);
    assert!(rows.iter().all(|row| row.6 == 7), "cursors are kept");
}

#[test]
fn a_platform_without_a_probe_migrates_and_an_empty_ledger_never_asks() {
    let (_dir, mut conn) = old_ledger(&[row("one", "t", 1)]);
    let asked = Cell::new(0);
    migrate_probed(&mut conn, i64::MAX, &|_| {
        asked.set(asked.get() + 1);
        Err(DaemonError::Unsupported("no statvfs".into()))
    })
    .expect("migrate");
    assert_eq!((asked.get(), recounted(&conn).0.len()), (1, 1));

    let (_dir, mut conn) = old_ledger(&[]);
    migrate_probed(&mut conn, i64::MAX, &|_| panic!("no row, no question")).expect("migrate");
    assert!(recounted(&conn).0.is_empty());
}

#[test]
fn the_row_move_reads_its_batches_through_the_primary_key() {
    let (_dir, conn) = old_ledger(&[]);
    for (name, statement) in [
        ("first", FIRST_BATCH),
        ("next", NEXT_BATCH),
        ("stored", STORED),
    ] {
        assert_seeks(&conn, name, statement);
    }
}
