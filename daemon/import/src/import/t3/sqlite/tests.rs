// SPDX-License-Identifier: AGPL-3.0-only
//! Isolation from a source that another process uses, or used until it was killed.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::SystemTime;

use akort_proto::v1::IssueCode;

use super::super::fork_db::tests::assert_wal_too_large;
use super::super::tests::logs::logged;
use super::*;
use crate::harness::session_store::test_support::TempDir;
use crate::import::snapshots::MAX_SNAPSHOT_DB_BYTES;

const WRITER_DB: &str = "AKORT_TEST_UMCODE_WRITER_DB";
const SEED: &str = "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;
    CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO t VALUES (1, 'checkpointed');
    PRAGMA wal_checkpoint(TRUNCATE); INSERT INTO t VALUES (2, 'only in the wal');";

/// Not a check of its own: the body of the writer process of the tests below.
#[test]
fn writer_process() {
    let Some(path) = std::env::var_os(WRITER_DB) else {
        return;
    };
    let conn = Connection::open(path).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    for sql in std::io::stdin().lines() {
        match conn.execute_batch(&sql.unwrap()) {
            Ok(()) => println!("@done"),
            Err(err) => println!("@failed {err}"),
        }
    }
}

struct Writer {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Writer {
    fn start(db: &Path, sql: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "import::t3::sqlite::tests::writer_process"])
            .arg("--nocapture")
            .env(WRITER_DB, db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut writer = Self {
            child,
            input,
            output,
        };
        writer.run(sql);
        writer
    }

    fn run(&mut self, sql: &str) {
        writeln!(self.input, "{}", sql.replace('\n', " ")).unwrap();
        let mut line = String::new();
        while !line.contains('@') {
            line.clear();
            assert_ne!(self.output.read_line(&mut line).unwrap(), 0, "writer died");
        }
        assert!(line.contains("@done"), "{line}");
    }
}

/// Kills the writer, which leaves its sidecars behind as a crash does.
impl Drop for Writer {
    fn drop(&mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

struct Source {
    root: PathBuf,
    state: TempDir,
    _src: TempDir,
}

impl Source {
    fn new(name: &str) -> Self {
        let src = TempDir::new(&format!("iso-{name}-src"));
        Self {
            root: fs::canonicalize(&src.0).unwrap(),
            state: TempDir::new(&format!("iso-{name}-state")),
            _src: src,
        }
    }

    fn crashed(name: &str, sql: &str) -> Self {
        let source = Self::new(name);
        drop(Writer::start(&source.file(""), sql));
        source
    }

    fn file(&self, suffix: &str) -> PathBuf {
        self.root.join(format!("{T3_DB}{suffix}"))
    }

    fn open(&self) -> Result<OpenedSqlite, Rejection> {
        open_sqlite_readonly(&self.root, true, &self.state.0)
    }

    fn copies(&self) -> usize {
        fs::read_dir(&self.state.0).unwrap().count()
    }

    fn files(&self) -> BTreeMap<String, (Vec<u8>, SystemTime)> {
        fs::read_dir(&self.root)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let modified = entry.metadata().unwrap().modified().unwrap();
                let name = entry.file_name().into_string().unwrap();
                (name, (fs::read(entry.path()).unwrap(), modified))
            })
            .collect()
    }

    /// Everything the opener shows, and proof that it wrote nothing beside the source.
    fn read(&self, copies: usize) -> (Vec<i64>, String) {
        let before = self.files();
        let (ids, log) = logged(|| {
            let opened = self.open().unwrap();
            assert_eq!(self.copies(), copies);
            let tx = opened.conn.unchecked_transaction().unwrap();
            let ids = ids(&tx);
            drop(tx);
            opened.verify_unchanged().unwrap();
            ids
        });
        let after = self.files();
        assert_eq!(
            before.keys().collect::<Vec<_>>(),
            after.keys().collect::<Vec<_>>()
        );
        for (name, file) in &before {
            assert!(file.0 == after[name].0, "the bytes of {name} changed");
            assert_eq!(file.1, after[name].1, "the mtime of {name} changed");
        }
        assert_eq!(self.copies(), 0);
        (ids, log)
    }
}

fn ids(conn: &Connection) -> Vec<i64> {
    let mut stmt = conn.prepare("SELECT id FROM t ORDER BY id").unwrap();
    let rows = stmt.query_map([], |row| row.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

/// Overwrites in place, because a live writer has the file mapped.
fn overwrite(path: &Path, bytes: &[u8]) {
    let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.write_all(bytes).unwrap();
}

#[test]
fn a_crashed_wal_is_recovered_without_a_write_whatever_its_shm_holds() {
    let source = Source::crashed("crash", SEED);
    let len = usize::try_from(source.file("-shm").metadata().unwrap().len()).unwrap();
    let stale = fs::read(source.file("-shm")).unwrap();
    for shm in [stale, vec![0; len], vec![0xa5; len], Vec::new()] {
        fs::write(source.file("-shm"), shm).unwrap();
        assert_eq!(source.read(0), (vec![1, 2], String::new()));
    }
}

#[test]
fn an_uncommitted_or_torn_wal_tail_stays_invisible() {
    let rows = "WITH RECURSIVE n(i) AS (SELECT 3 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
         INSERT INTO t SELECT i, hex(zeroblob(2000)) FROM n;";
    let uncommitted = format!("{SEED} PRAGMA cache_size = 1; BEGIN; {rows}");
    let source = Source::crashed("uncommitted", &uncommitted);
    let wal = source.file("-wal").metadata().unwrap().len();
    assert!(
        wal > 400 * 4000,
        "the open transaction reached the WAL: {wal}"
    );
    assert_eq!(source.read(0), (vec![1, 2], String::new()));

    let source = Source::crashed("torn", &format!("{SEED} INSERT INTO t VALUES (3, 'torn');"));
    let wal = fs::OpenOptions::new()
        .write(true)
        .open(source.file("-wal"))
        .unwrap();
    wal.set_len(wal.metadata().unwrap().len() - 100).unwrap();
    assert_eq!(source.read(0), (vec![1, 2], String::new()));
}

#[test]
fn a_live_database_over_the_copy_limit_is_read_in_place_while_it_is_written() {
    let source = Source::new("live");
    let big = format!("INSERT INTO t VALUES (3, zeroblob({MAX_SNAPSHOT_DB_BYTES}));");
    let mut writer = Writer::start(
        &source.file(""),
        &format!(
            "{SEED} {big} PRAGMA wal_checkpoint(TRUNCATE); INSERT INTO t VALUES (4, 'wal'); SELECT 1 FROM t LIMIT 1;"
        ),
    );
    assert!(source.file("").metadata().unwrap().len() > MAX_SNAPSHOT_DB_BYTES);
    assert_eq!(source.read(0), (vec![1, 2, 3, 4], String::new()));

    let opened = source.open().unwrap();
    let tx = opened.conn.unchecked_transaction().unwrap();
    assert_eq!(ids(&tx), [1, 2, 3, 4]);
    writer.run("DELETE FROM t WHERE id = 1; INSERT INTO t VALUES (5, 'new'); PRAGMA wal_checkpoint(PASSIVE);");
    assert_eq!(ids(&tx), [1, 2, 3, 4], "the snapshot of the transaction");
    drop(tx);
    opened.verify_unchanged().unwrap();
    assert_eq!(ids(&opened.conn), [2, 3, 4, 5]);
}

#[test]
fn a_writer_that_starts_during_a_recovered_read_neither_waits_nor_changes_it() {
    let source = Source::crashed("restart", SEED);
    let opened = source.open().unwrap();
    let tx = opened.conn.unchecked_transaction().unwrap();
    assert_eq!(ids(&tx), [1, 2]);
    let started = std::time::Instant::now();
    let mut writer = Writer::start(
        &source.file(""),
        "PRAGMA synchronous = OFF; INSERT INTO t VALUES (3, 'new'); DELETE FROM t WHERE id = 1; PRAGMA wal_checkpoint(PASSIVE);",
    );
    for id in 4..200 {
        writer.run(&format!("INSERT INTO t VALUES ({id}, 'more');"));
    }
    writer.run("PRAGMA wal_checkpoint(PASSIVE);");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "the writer waited"
    );
    assert_eq!(ids(&tx), [1, 2]);
    let check: String = tx
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    drop(tx);
    opened.verify_unchanged().unwrap();
    assert_eq!(source.open().map(|now| ids(&now.conn).len()).unwrap(), 198);
}

#[test]
fn a_live_shm_that_sqlite_refuses_is_read_from_a_copy_or_rejected_over_the_limit() {
    let source = Source::new("refused");
    let mut writer = Writer::start(&source.file(""), SEED);
    overwrite(&source.file("-shm"), &[0; 136]);
    let (ids, log) = source.read(1);
    assert_eq!(ids, [1, 2]);
    assert!(log.contains("umcode_shm_unusable"), "{log}");

    let big = format!("INSERT INTO t VALUES (3, zeroblob({MAX_SNAPSHOT_DB_BYTES}));");
    writer.run(&big);
    overwrite(&source.file("-shm"), &[0; 136]);
    let (result, log) = logged(|| source.open().map(|_| ()));
    let (first, limit) = log.split_once('\n').unwrap();
    assert!(first.contains("umcode_shm_unusable"), "{log}");
    assert_wal_too_large(&result.unwrap_err(), limit, "main");
    assert_eq!(source.copies(), 0);
}

#[test]
fn a_live_shm_without_a_read_mark_is_still_read() {
    let source = Source::new("mark");
    let seed = Connection::open(source.file("")).unwrap();
    seed.execute_batch(SEED).unwrap();
    seed.close().unwrap();
    assert!(!source.file("-wal").exists());
    let _writer = Writer::start(&source.file(""), "INSERT INTO t VALUES (3, 'first');");
    let (ids, log) = source.read(0);
    assert_eq!(ids, [1, 2, 3]);
    assert_eq!(log, "");
}

#[test]
fn a_shm_without_its_wal_does_not_get_a_new_wal() {
    let source = Source::crashed("no-wal", SEED);
    fs::remove_file(source.file("-wal")).unwrap();
    assert_eq!(source.read(0), (vec![1], String::new()));
}

#[test]
fn a_cold_database_that_changes_during_the_read_is_rejected() {
    let source = Source::new("cold");
    let seed = Connection::open(source.file("")).unwrap();
    seed.execute_batch(SEED).unwrap();
    seed.close().unwrap();
    assert_eq!(source.read(0), (vec![1, 2], String::new()));
    let opened = source.open().unwrap();
    let _writer = Writer::start(
        &source.file(""),
        "INSERT INTO t VALUES (3, 'new'); PRAGMA wal_checkpoint(TRUNCATE);",
    );
    let rejection = opened.verify_unchanged().unwrap_err();
    assert_eq!(rejection.code(), Some(IssueCode::InvalidArgument));
}

#[test]
fn a_hot_rollback_journal_is_refused_and_left_alone() {
    let source = Source::crashed(
        "hot",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO t VALUES (1, 'old');
         PRAGMA cache_size = 1; BEGIN;
         WITH RECURSIVE n(i) AS (SELECT 2 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
         INSERT INTO t SELECT i, hex(zeroblob(2000)) FROM n;",
    );
    assert!(source.file("-journal").metadata().unwrap().len() > 0);
    let before = source.files();
    assert!(source.open().is_err());
    assert!(before == source.files());
}
