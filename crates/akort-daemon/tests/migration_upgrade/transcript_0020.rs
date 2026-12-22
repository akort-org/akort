//! 0020 moves every transcript row from `entities` to `transcript_items`, or changes nothing.

use std::path::Path;
use std::time::{Duration, Instant};

use akort_daemon::storage::{DATABASE_FILE, LATEST_SCHEMA_VERSION, migrate_through};
use akort_daemon::{AkortDaemon, DaemonConfig, v1};
use prost::Message;
use rusqlite::{Connection, params};

use crate::common::*;
use crate::peer_lane_support::db;
use crate::released::{CHECKSUMS, all_rows};
use crate::rollbacks::SCHEMA;
use crate::support::ENV;

const LARGE: u64 = 100_000;
const THREADS: u64 = 40;
const STORED: &str =
    "SELECT id, body, updated_cursor FROM entities WHERE kind = 'transcript' ORDER BY id";
const MOVED: &str = "SELECT id, body, updated_cursor FROM transcript_items ORDER BY id";

/// Row `n`: ids sort unlike ordinals, every tenth ordinal repeats, some rows carry references or markers.
fn item(n: u64) -> v1::TranscriptItem {
    use v1::transcript_item::Body;
    let reference = |kind: &str, id: String| v1::Ref {
        kind: kind.into(),
        id,
        revision: 1,
        environment_id: ENV.into(),
    };
    let body = if n.is_multiple_of(50) {
        Body::Marker(v1::MarkerNotice {
            marker_id: format!("marker-{n}"),
            label: "checkpoint".into(),
        })
    } else {
        Body::Text(v1::TextSegment {
            author_id: format!("agent-{}", n % THREADS),
            text: format!("row {n} {}", "lorem ipsum ".repeat(1 + (n % 60) as usize)),
            continuation_ref: n
                .is_multiple_of(7)
                .then(|| reference("artifact", format!("art-{}", n % 1_000))),
            ..Default::default()
        })
    };
    let position = n / THREADS;
    v1::TranscriptItem {
        r#ref: Some(reference(
            "transcript",
            format!("transcript-{:06}", (n * 7_919) % LARGE),
        )),
        thread_id: format!("thread-{:02}", n % THREADS),
        turn_id: format!("turn-{}", position / 20),
        ordinal: position - position % 10 / 9 + 1,
        body: Some(body),
        ..Default::default()
    }
}

fn id(item: &v1::TranscriptItem) -> String {
    item.r#ref.as_ref().expect("ref").id.clone()
}

fn insert(conn: &Connection, id: &str, body: &[u8], cursor: i64) {
    conn.prepare_cached(
        "INSERT INTO entities (kind, id, body, updated_cursor) VALUES ('transcript', ?1, ?2, ?3)",
    )
    .expect("prepare")
    .execute(params![id, body, cursor])
    .expect("0019-era row");
}

/// A 0019 database a daemon of this environment opened, holding `items` and two logged events.
fn at_0019(name: &str, items: impl Iterator<Item = v1::TranscriptItem>) -> TestDir {
    let dir = TestDir::new(name);
    let mut conn = db(&dir);
    conn.pragma_update(None, "journal_mode", "WAL")
        .expect("wal");
    migrate_through(&mut conn, 19).expect("migrate through 19");
    let tx = conn.transaction().expect("begin");
    tx.execute(
        "INSERT INTO environment (singleton, environment_id, stream_epoch, created_at) VALUES (1, ?1, 'epoch-1', '')",
        [ENV],
    )
    .expect("environment");
    for (cursor, scope) in [(1, Some("scope")), (2, None)] {
        tx.execute(
            "INSERT INTO event_log (environment_id, stream_epoch, cursor, event_id, aggregate_kind, aggregate_id, body, scope)
             VALUES (?1, 'epoch-1', ?2, 'epoch-1:' || ?2, 'agents', 'a', ?3, ?4)",
            params![
                ENV,
                cursor,
                v1::Event::default().encode_to_vec(),
                scope.map(str::as_bytes)
            ],
        )
        .expect("event");
    }
    for (n, item) in items.enumerate() {
        insert(&tx, &id(&item), &item.encode_to_vec(), n as i64 + 1);
    }
    tx.commit().expect("commit");
    dir
}

fn open(dir: &TestDir) -> Result<std::sync::Arc<AkortDaemon>, akort_daemon::DaemonError> {
    AkortDaemon::open(
        DaemonConfig::new(dir.path())
            .with_environment(ENV, ENV)
            .with_clock(clock()),
    )
}

fn refused(dir: &TestDir) -> String {
    match open(dir) {
        Ok(_) => panic!("the upgrade must fail"),
        Err(error) => error.to_string(),
    }
}

/// Everything a 0019 daemon reads.
fn everything(conn: &Connection) -> Vec<Vec<Vec<rusqlite::types::Value>>> {
    [SCHEMA, CHECKSUMS, STORED, "SELECT * FROM event_log"]
        .map(|sql| all_rows(conn, sql))
        .into()
}

/// Asserts the database is a whole 0019 one the 0019 schema still accepts.
fn assert_untouched(dir: &TestDir, before: &[Vec<Vec<rusqlite::types::Value>>]) {
    let mut conn = db(dir);
    assert!(everything(&conn) == before, "the 0019 database changed");
    migrate_through(&mut conn, 19).expect("still a 0019 database");
    let check = all_rows(&conn, "PRAGMA integrity_check");
    assert_eq!(check, vec![vec!["ok".to_owned().into()]]);
}

/// Highest size of `path` seen until dropped, sampled while a migration runs.
struct Peak {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    sampler: std::thread::JoinHandle<u64>,
}

impl Peak {
    fn of(path: std::path::PathBuf) -> Self {
        use std::sync::atomic::Ordering;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        let sampler = std::thread::spawn(move || {
            let (mut peak, started) = (0, Instant::now());
            while !stopped.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(300) {
                peak = peak.max(std::fs::metadata(&path).map_or(0, |meta| meta.len()));
                std::thread::sleep(Duration::from_millis(2));
            }
            peak
        });
        Self { stop, sampler }
    }

    fn take(self) -> u64 {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.sampler.join().expect("sampler")
    }
}

#[tokio::test]
async fn upgrade_0019_to_0020_moves_100k_rows_once() {
    let dir = at_0019("migration-0020-large", (0..LARGE).map(item));
    let before = all_rows(&db(&dir), STORED);
    assert_eq!(before.len() as u64, LARGE);
    let events = all_rows(&db(&dir), "SELECT body, scope FROM event_log");

    let wal = Peak::of(dir.path().join(format!("{DATABASE_FILE}-wal")));
    let (started, opened) = (Instant::now(), chrono::Utc::now().timestamp_millis());
    {
        let mut conn = db(&dir);
        migrate_through(&mut conn, LATEST_SCHEMA_VERSION).expect("upgrade");
        println!(
            "migrated {LARGE} rows in {:?}, peak WAL {} bytes, database {} bytes",
            started.elapsed(),
            wal.take(),
            std::fs::metadata(dir.path().join(DATABASE_FILE))
                .expect("db")
                .len(),
        );
    }

    for pass in ["upgrade", "reopen"] {
        let daemon = open(&dir).expect(pass);
        for thread in ["thread-00", "thread-07"] {
            let rows = daemon.transcript_rows(thread).expect("rows");
            assert_eq!(rows.len() as u64, LARGE / THREADS, "{pass}");
            let keys: Vec<_> = rows.iter().map(|row| (row.ordinal, id(row))).collect();
            assert!(keys.is_sorted_by(|a, b| a < b), "{pass}: (ordinal, id)");
            let repeated = keys.windows(2).filter(|pair| pair[0].0 == pair[1].0);
            assert!(repeated.count() > 0, "{pass}: duplicate ordinals survive");
        }
        shutdown(daemon);
        let conn = db(&dir);
        assert!(all_rows(&conn, MOVED) == before, "{pass}: byte for byte");
        assert!(all_rows(&conn, STORED).is_empty(), "{pass}");
        assert_eq!(all_rows(&conn, CHECKSUMS).len(), 20, "{pass}");
    }

    let conn = db(&dir);
    let refs = all_rows(&conn, "SELECT COUNT(*) FROM transcript_refs");
    let expected = (0..LARGE).filter(|n| n.is_multiple_of(7) && !n.is_multiple_of(50));
    assert_eq!(refs, vec![vec![(expected.count() as i64).into()]]);
    assert_eq!(
        all_rows(
            &conn,
            "SELECT body, scope FROM event_log WHERE committed_at_ms IS NULL"
        ),
        events,
        "old events are neither rewritten nor dated"
    );
    let (logged, legacy): (i64, i64) = conn
        .query_row(
            "SELECT logged_bytes, legacy_committed_at_ms FROM event_log_usage",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("usage");
    assert!(legacy >= opened, "dated to the migration");
    let summed = "SELECT SUM(LENGTH(body)) + SUM(COALESCE(LENGTH(scope), 0)) FROM event_log";
    assert_eq!(all_rows(&conn, summed), vec![vec![logged.into()]]);
    assert!(all_rows(&conn, "SELECT * FROM event_log_floor").is_empty());
}

#[tokio::test]
async fn a_row_the_new_table_cannot_hold_aborts_the_upgrade_and_is_named() {
    let past = v1::TranscriptItem {
        ordinal: i64::MAX as u64 + 1,
        ..item(1)
    };
    let (past_id, renamed) = (id(&past), item(2));
    let cases: [(&str, Vec<u8>, &str); 4] = [
        ("undecodable", vec![0xff], "undecodable"),
        (
            "transcript-other",
            renamed.encode_to_vec(),
            "transcript-other",
        ),
        (past_id.as_str(), past.encode_to_vec(), "exceeds"),
        (
            "nameless",
            v1::TranscriptItem::default().encode_to_vec(),
            "nameless",
        ),
    ];
    for (bad, body, named) in cases {
        let dir = at_0019("migration-0020-refused", (10..1_500).map(item));
        insert(&db(&dir), bad, &body, 1);
        let before = everything(&db(&dir));
        for _ in 0..2 {
            let error = refused(&dir);
            assert!(error.contains(bad) && error.contains(named), "{error}");
        }
        assert_untouched(&dir, &before);

        db(&dir)
            .execute(
                "DELETE FROM entities WHERE kind = 'transcript' AND id = ?1",
                [bad],
            )
            .expect("repair");
        shutdown(open(&dir).expect("the repaired database upgrades"));
        assert_eq!(all_rows(&db(&dir), MOVED).len(), 1_490);
    }
}

#[tokio::test]
async fn the_highest_storable_ordinal_moves() {
    let top = v1::TranscriptItem {
        ordinal: i64::MAX as u64,
        ..item(1)
    };
    let dir = at_0019("migration-0020-top", [top.clone()].into_iter());
    let daemon = open(&dir).expect("upgrade");
    let rows = daemon.transcript_rows(&top.thread_id).expect("rows");
    assert_eq!(rows, [top]);
    shutdown(daemon);
}

#[tokio::test]
async fn an_abort_halfway_through_leaves_0019_and_a_retry_succeeds() {
    let dir = at_0019("migration-0020-abort", (0..3_000).map(item));
    let conn = db(&dir);
    conn.execute_batch(
        "CREATE TABLE deletes (id TEXT);
         CREATE TRIGGER halfway BEFORE DELETE ON entities
         WHEN OLD.kind = 'transcript' AND (SELECT COUNT(*) FROM deletes) = 1500
         BEGIN SELECT RAISE(ROLLBACK, 'cut'); END;
         CREATE TRIGGER counted AFTER DELETE ON entities BEGIN INSERT INTO deletes VALUES (OLD.id); END;",
    )
    .expect("triggers");
    let before = everything(&conn);
    drop(conn);
    let error = refused(&dir);
    assert!(error.contains("cut"), "{error}");
    assert_untouched(&dir, &before);
    assert!(all_rows(&db(&dir), "SELECT * FROM deletes").is_empty());

    db(&dir)
        .execute_batch("DROP TRIGGER halfway; DROP TRIGGER counted; DROP TABLE deletes;")
        .expect("lift");
    shutdown(open(&dir).expect("retry"));
    let conn = db(&dir);
    assert!(all_rows(&conn, MOVED) == before[2]);
    assert!(all_rows(&conn, STORED).is_empty());
}

fn copy_ledger(from: &Path, to: &Path) {
    for suffix in ["", "-wal"] {
        let name = format!("{DATABASE_FILE}{suffix}");
        std::fs::copy(from.join(&name), to.join(&name)).expect("copy");
    }
}

#[tokio::test]
async fn a_kill_before_the_commit_leaves_0019_and_a_retry_succeeds() {
    let dir = at_0019("migration-0020-kill", (0..3_000).map(item));
    let before = everything(&db(&dir));
    let killed = TestDir::new("migration-0020-killed");
    {
        // The files as a kill leaves them: every page of the move in the WAL, no commit frame.
        let conn = db(&dir);
        conn.pragma_update(None, "cache_size", 10).expect("spill");
        let sql = crate::support::MIGRATION_SQLS[19].1;
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE; {sql};
             INSERT INTO transcript_items (id, thread_id, ordinal, body, updated_cursor)
               SELECT id, 't', 1, body, updated_cursor FROM entities WHERE kind = 'transcript';
             DELETE FROM entities WHERE kind = 'transcript';"
        ))
        .expect("uncommitted move");
        copy_ledger(dir.path(), killed.path());
        let wal = killed.path().join(format!("{DATABASE_FILE}-wal"));
        assert!(std::fs::metadata(wal).expect("wal").len() > 1 << 20);
        conn.execute_batch("ROLLBACK").expect("rollback");
    }
    assert_untouched(&killed, &before);
    shutdown(open(&killed).expect("retry"));
    assert!(all_rows(&db(&killed), MOVED) == before[2]);
}

#[tokio::test]
async fn a_transcript_row_left_in_entities_fails_the_boot() {
    let dir = at_0019("migration-0020-stray", (0..10).map(item));
    shutdown(open(&dir).expect("upgrade"));
    let stray = item(77);
    insert(&db(&dir), &id(&stray), &stray.encode_to_vec(), 1);
    let error = refused(&dir);
    assert!(error.contains("unknown entity kind transcript"), "{error}");
    let kept = all_rows(&db(&dir), STORED);
    assert_eq!(kept.len(), 1, "the row is still there to repair");
}
