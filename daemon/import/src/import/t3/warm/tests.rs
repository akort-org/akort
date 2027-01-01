// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use akort_daemon_kernel::test_support::TempDir;

use super::*;
use crate::import::snapshots::{MigrationPlan, T3_DB, scan};
use crate::import::source::SourceKind;
use crate::import::t3::sqlite::open_sqlite_readonly;
use crate::import::t3::tests::logs::logged;
use crate::import::t3::tests::{add_threads, lineage};
use crate::import::test_support::UMCODE_MAIN_SQL;

/// Warms the smallest table, with many ranges for each thread.
const FORCED: Limits = Limits {
    min_span: 1,
    range: 1,
    threads: 4,
    ..Limits::DEFAULT
};
const SUBS: usize = 40;
const THREADS: usize = 30;
const SESSIONS: usize = 20;
const ALL: usize = SUBS + THREADS + SESSIONS;

thread_local! {
    static LIMITS: Cell<Limits> = const { Cell::new(Limits::DEFAULT) };
}

/// The limits of `warm` on this thread.
pub(super) fn limits() -> Limits {
    LIMITS.get()
}

struct Source {
    root: PathBuf,
    state: TempDir,
    _src: TempDir,
}

impl Source {
    fn new(name: &str) -> Self {
        let src = TempDir::new(&format!("warm-{name}-src"));
        Self {
            root: fs::canonicalize(&src.0).unwrap(),
            state: TempDir::new(&format!("warm-{name}-state")),
            _src: src,
        }
    }

    fn with(name: &str, sql: &str) -> Self {
        let source = Self::new(name);
        let conn = Connection::open(source.file("")).unwrap();
        conn.execute_batch(sql).unwrap();
        conn.close().unwrap();
        source
    }

    fn seeded(name: &str) -> Self {
        let source = Self::new(name);
        seed(&source.file(""), "DELETE").close().unwrap();
        source
    }

    /// The files of a database whose writer died with every row still in the WAL.
    fn crashed(name: &str, suffixes: &[&str]) -> Self {
        let (source, live) = (Self::new(name), Self::new(&format!("{name}-live")));
        let writer = seed(&live.file(""), "WAL");
        for suffix in suffixes {
            fs::copy(live.file(suffix), source.file(suffix)).unwrap();
        }
        drop(writer);
        source
    }

    fn file(&self, suffix: &str) -> PathBuf {
        self.root.join(format!("{T3_DB}{suffix}"))
    }

    fn files(&self) -> BTreeMap<String, (Vec<u8>, SystemTime)> {
        let entries = fs::read_dir(&self.root).unwrap().map(|entry| {
            let entry = entry.unwrap();
            let modified = entry.metadata().unwrap().modified().unwrap();
            let name = entry.file_name().into_string().unwrap();
            (name, (fs::read(entry.path()).unwrap(), modified))
        });
        entries.collect()
    }

    /// Warms as a scan does; `before` runs once the main connection is in its read transaction.
    fn warm_after(&self, limits: Limits, before: impl FnOnce()) -> Warmed {
        let opened = open_sqlite_readonly(&self.root, true, &self.state.0).unwrap();
        let tx = opened.conn.unchecked_transaction().unwrap();
        let schema = Schema::load(&tx).unwrap();
        before();
        let twin = opened.twin().expect("a database that is read in place");
        run(&twin, &tx, &schema, limits)
    }

    fn warm(&self, limits: Limits) -> Warmed {
        self.warm_after(limits, || ())
    }

    fn plan(&self, limits: Limits) -> (MigrationPlan, String) {
        LIMITS.set(limits);
        let root = self.root.to_str().unwrap();
        let (scanned, log) = logged(|| scan(SourceKind::T3Code, root, &self.state.0));
        LIMITS.set(Limits::DEFAULT);
        (scanned.unwrap().migration.unwrap(), log)
    }
}

/// The real schema with one listed thread; each payload is long enough for overflow pages.
fn seed(path: &Path, journal: &str) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA journal_mode = {journal}; PRAGMA wal_autocheckpoint = 0; {UMCODE_MAIN_SQL}"
    ))
    .unwrap();
    add_threads(&conn, &[("top", "1", &lineage("top", None, "", ""))]);
    let count = |rows: usize| {
        format!("WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {rows})")
    };
    conn.execute_batch(&format!(
        "INSERT INTO projection_thread_messages (message_id, thread_id, role, text, is_streaming, created_at, updated_at)
           VALUES ('m', 'top', 'user', 'q', 0, '1', '1');
         {} INSERT INTO orchestration_v2_projection_subagents (subagent_id, thread_id, parent_node_id,
             provider, child_thread_id, origin, status, started_at, updated_at, payload_json)
           SELECT 's' || i, 'top', 'n', 'claude', 'child' || i, 'app', 'running', '1', '1', '{{}}' FROM n;
         {} INSERT INTO orchestration_v2_projection_provider_threads
             (provider_thread_id, thread_id, provider, driver, status, updated_at, payload_json)
           SELECT 'pt' || i, 'top', 'claude', 'claudeAgent', 'idle', '1',
             json_object('fill', hex(zeroblob(5000)), 'nativeSessionId', 'thread-session-' || i) FROM n;
         {} INSERT INTO orchestration_v2_projection_provider_sessions
             (provider_session_id, provider, driver, status, updated_at, payload_json)
           SELECT 'ps' || i, 'codex', 'codex', 'idle', '1',
             json_object('fill', hex(zeroblob(5000)), 'nativeSessionId', 'session-' || i) FROM n;",
        count(SUBS),
        count(THREADS),
        count(SESSIONS)
    ))
    .unwrap();
    conn
}

fn done(rows: usize, threads: usize) -> Warmed {
    Warmed {
        rows,
        threads,
        failure: None,
    }
}

#[test]
fn a_forced_run_reads_every_row_and_writes_nothing_beside_the_source() {
    let cold = Source::new("cold");
    seed(&cold.file(""), "WAL").close().unwrap();
    assert!(!cold.file("-wal").exists());
    let sources = [
        ("rollback", Source::seeded("rollback")),
        ("cold WAL", cold),
        (
            "WAL of a dead writer",
            Source::crashed("crash", &["", "-wal", "-shm"]),
        ),
    ];
    for (case, source) in sources {
        let before = source.files();
        assert_eq!(source.warm(FORCED), done(ALL, 4), "{case}");
        assert!(before == source.files(), "{case}: the source changed");
        assert_eq!(fs::read_dir(&source.state.0).unwrap().count(), 0, "{case}");
    }
}

#[test]
fn a_small_source_starts_no_thread_and_a_short_one_only_a_few() {
    let source = Source::seeded("small");
    assert_eq!(source.warm(Limits::DEFAULT), done(0, 0));
    let wide = Limits {
        range: 500,
        ..FORCED
    };
    assert_eq!(source.warm(wide), done(ALL, 3), "one range for each table");
}

#[test]
fn the_row_cap_holds_for_each_table() {
    let source = Source::seeded("cap");
    let capped = Limits { rows: 7, ..FORCED };
    assert_eq!(source.warm(capped), done(3 * 7, 4));
}

#[test]
fn missing_tables_and_columns_and_wide_gaps_between_rows_are_fine() {
    let none = Source::with("none", "CREATE TABLE projection_threads (thread_id TEXT);");
    assert_eq!(none.warm(FORCED), done(0, 0));

    let partial = Source::with(
        "partial",
        "CREATE TABLE orchestration_v2_projection_subagents (subagent_id TEXT, thread_id TEXT);
         INSERT INTO orchestration_v2_projection_subagents (rowid, subagent_id, thread_id)
           VALUES (-5, 'a', 't'), (1, 'b', 't'), (9223372036854775807, 'c', 't');
         CREATE TABLE orchestration_v2_projection_provider_threads (provider_thread_id TEXT);
         INSERT INTO orchestration_v2_projection_provider_threads VALUES ('no payload');
         CREATE TABLE orchestration_v2_projection_provider_sessions (payload_json TEXT);
         INSERT INTO orchestration_v2_projection_provider_sessions VALUES ('not json'), (NULL);",
    );
    let wide = Limits {
        range: 1_000,
        ..FORCED
    };
    assert_eq!(partial.warm(wide), done(3 + 2, 4));
}

#[cfg(unix)]
#[test]
fn a_replaced_database_is_not_read() {
    let (source, other) = (Source::seeded("swap"), Source::seeded("swap-other"));
    let warmed = source.warm_after(FORCED, || {
        fs::rename(other.file(""), source.file("")).unwrap();
    });
    let failure = Some(Failure::new("umcode_warm_open_failed"));
    assert_eq!(
        warmed,
        Warmed {
            rows: 0,
            threads: 4,
            failure
        }
    );
}

#[test]
fn a_private_copy_is_not_warmed() {
    let source = Source::crashed("copy", &["", "-wal"]);
    let opened = open_sqlite_readonly(&source.root, true, &source.state.0).unwrap();
    assert!(opened.twin().is_none());
}

#[test]
fn a_scan_gives_the_same_plan_cold_warmed_and_past_the_deadline() {
    let source = Source::seeded("plan");
    let (cold, log) = source.plan(Limits::DEFAULT);
    assert!(!log.contains("umcode_warm_"), "{log}");
    assert_eq!(cold.threads.len(), 1);
    assert_eq!(cold.owned_sessions.len(), THREADS + SESSIONS);

    let (warmed, log) = source.plan(FORCED);
    assert!(!log.contains("umcode_warm_"), "{log}");
    assert_eq!(warmed, cold);

    let late = Limits {
        time: Duration::ZERO,
        ..FORCED
    };
    let (late, log) = source.plan(late);
    assert_eq!(log.matches("umcode_warm_").count(), 1, "{log}");
    assert!(
        log.contains("reason=\"umcode_warm_deadline\" code=None rows=0 threads=4"),
        "{log}"
    );
    assert_eq!(late, cold);
}

#[cfg(target_os = "linux")]
#[ignore = "reads live ~/.t3/userdata read-only; set AKORT_UMCODE_TIMING"]
#[test]
fn real_umcode_timing_probe() {
    use std::ops::ControlFlow;

    use crate::import::MAX_MIGRATED_THREAD_MESSAGES;
    use crate::import::snapshots::{StreamRequest, Streamed, stream_snapshot};

    let mode = std::env::var("AKORT_UMCODE_TIMING").unwrap_or_default();
    if mode.is_empty() {
        return;
    }
    let home = std::env::var_os("HOME").expect("HOME set");
    let userdata = fs::canonicalize(PathBuf::from(home).join(".t3/userdata")).expect("userdata");
    let db = userdata.join(T3_DB);
    assert!(db.is_file(), "missing {}", db.display());
    let root = userdata.to_str().expect("utf8 path");
    let state = TempDir::new("real-umcode-timing");

    let evict = || {
        let file = fs::File::open(&db).expect("open readonly");
        rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed).expect("fadvise");
    };

    match mode.as_str() {
        "preview_off" | "preview_on" => {
            let limits = if mode == "preview_off" {
                Limits {
                    min_span: u64::MAX,
                    ..Limits::DEFAULT
                }
            } else {
                Limits::DEFAULT
            };
            LIMITS.set(limits);
            evict();
            let t0 = Instant::now();
            let cold = scan(SourceKind::T3Code, root, &state.0).expect("cold scan");
            let cold_ms = t0.elapsed().as_millis();
            let t1 = Instant::now();
            let warm = scan(SourceKind::T3Code, root, &state.0).expect("warm scan");
            let warm_ms = t1.elapsed().as_millis();
            LIMITS.set(Limits::DEFAULT);
            let threads = warm.migration.as_ref().map_or(0, |m| m.threads.len());
            assert_eq!(
                cold.migration.as_ref().map_or(0, |m| m.threads.len()),
                threads
            );
            println!("[timing] mode={mode} cold_ms={cold_ms} warm_ms={warm_ms} threads={threads}");
        }
        "stream_on" => {
            LIMITS.set(Limits::DEFAULT);
            let preview = scan(SourceKind::T3Code, root, &state.0).expect("preview scan");
            let paths: Vec<String> = preview
                .migration
                .expect("migration")
                .threads
                .into_iter()
                .map(|t| t.source_path)
                .collect();
            let req = StreamRequest {
                thread_source_paths: &paths,
                max_messages_per_thread: MAX_MIGRATED_THREAD_MESSAGES,
                first_batch: 1,
                later_batches: 5,
            };
            evict();
            let t0 = Instant::now();
            let mut scan_ready_ms = None;
            let mut first_batch_ms = None;
            let mut last_batch_ms = None;
            let mut batches = 0usize;
            let mut threads = 0usize;
            stream_snapshot(
                SourceKind::T3Code,
                root,
                &state.0,
                &req,
                None,
                &mut |part| {
                    let elapsed = t0.elapsed().as_millis();
                    match part {
                        Streamed::Scan(_) => scan_ready_ms = Some(elapsed),
                        Streamed::Threads(batch) => {
                            if first_batch_ms.is_none() {
                                first_batch_ms = Some(elapsed);
                            }
                            last_batch_ms = Some(elapsed);
                            batches += 1;
                            threads += batch.paths.len();
                        }
                    }
                    ControlFlow::Continue(())
                },
            )
            .expect("stream_snapshot");
            let total_ms = t0.elapsed().as_millis();
            println!(
                "[timing] mode=stream_on scan_ready_ms={} first_batch_ms={} last_batch_ms={} total_ms={} batches={} threads={}",
                scan_ready_ms.unwrap_or(0),
                first_batch_ms.unwrap_or(0),
                last_batch_ms.unwrap_or(0),
                total_ms,
                batches,
                threads
            );
        }
        other => panic!("unknown AKORT_UMCODE_TIMING={other}"),
    }
}
