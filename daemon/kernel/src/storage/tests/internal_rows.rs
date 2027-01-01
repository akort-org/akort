//! Internal state is stored as one row per entry: what a commit writes, and what a reload gives back.

use std::collections::BTreeMap;
use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

use super::super::codec::MAX_RAW_BYTES;
use super::super::codec::tests::logged;
use super::super::internal_rows::{INITIALIZED, changed_entries, persist};
use super::super::open::load_state;
use super::*;
use crate::state::{AgentMeta, Attestation, InternalState, MissionMeta, NodeMeta, NodeSpecMeta};
use crate::test_support::TempDir;

/// Writes what changed from `before` to `now`, as one transaction's final flush does.
pub(super) fn save(sql: &Connection, before: &InternalState, now: &InternalState) {
    persist(sql, 1, Some(before), &mut Vec::new(), 0, now).expect("persist");
}

fn open(dir: &Path) -> Result<Store, DaemonError> {
    Store::open(
        OpenOptions {
            state_dir: dir,
            environment_id: Some("env-rows"),
            clock: Arc::new(crate::clock::SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        },
        |_| Ok(()),
    )
}

fn opened(dir: &TempDir) -> Store {
    open(&dir.0).unwrap_or_else(|error| panic!("open store: {error}"))
}

/// Closes the store and gives back the state a new one loads.
fn reopened(dir: &TempDir, store: Store) -> InternalState {
    store.shutdown();
    drop(store);
    memory(&opened(dir))
}

fn memory(store: &Store) -> InternalState {
    store.state.read().internal.clone()
}

async fn commit(store: &Store, change: impl FnOnce(&mut Tx) + Send + 'static) {
    let run = store.run(move |w| {
        w.internal(|tx| {
            change(tx);
            Ok(())
        })
    });
    run.await.expect("run").expect("commit").expect("decided");
}

/// Changes internal state in a savepoint that is kept.
fn kept(tx: &mut Tx, change: impl FnOnce(&mut InternalState)) {
    tx.savepoint(|tx| {
        change(tx.internal());
        Ok::<_, DaemonError>(())
    })
    .expect("savepoint usable")
    .expect("kept");
}

fn row(sql: &Connection, key: &str) -> Option<String> {
    let read = "SELECT body FROM state_snapshots WHERE key = ?1";
    let mut stmt = sql.prepare(read).expect("prepare");
    let mut rows = stmt.query([key]).expect("query");
    let row = rows.next().expect("read");
    row.map(|row| row.get(0).expect("text"))
}

fn spec(text: &str) -> NodeSpecMeta {
    NodeSpecMeta {
        spec: Some(text.to_owned()),
        ..Default::default()
    }
}

/// How a level relates to the savepoint inside it: untouched before it, touched before it, or itself a savepoint.
#[derive(Clone, Copy, Debug)]
enum Outer {
    Untouched,
    Touched,
    Savepoint,
}

const OUTERS: [Outer; 3] = [Outer::Untouched, Outer::Touched, Outer::Savepoint];

/// Runs `body` as the level `outer` describes.
fn level(tx: &mut Tx, outer: Outer, body: impl FnOnce(&mut Tx)) {
    match outer {
        Outer::Untouched => body(tx),
        Outer::Touched => {
            tx.internal();
            body(tx);
        }
        Outer::Savepoint => tx
            .savepoint(|tx| {
                body(tx);
                Ok::<_, DaemonError>(())
            })
            .expect("savepoint usable")
            .expect("kept"),
    }
}

#[tokio::test]
async fn an_entry_inserted_in_a_savepoint_and_then_removed_is_absent_after_a_reopen() {
    for outer in OUTERS {
        let dir = TempDir::new("rows-insert-remove");
        let store = opened(&dir);
        commit(&store, move |tx| {
            level(tx, outer, |tx| {
                kept(tx, |state| {
                    state.node_specs.insert("k".into(), spec("new"));
                });
                assert!(row(tx.sql, "node_specs/k").is_some(), "stored by then");
                tx.internal().node_specs.remove("k");
            });
        })
        .await;
        let stored = store.read_sql_blocking(|sql| Ok(row(sql, "node_specs/k")));
        assert_eq!(stored.expect("read"), None, "{outer:?}");
        assert!(reopened(&dir, store).node_specs.is_empty(), "{outer:?}");
    }
}

#[tokio::test]
async fn an_entry_edited_in_a_savepoint_and_then_restored_reopens_as_it_was() {
    for outer in OUTERS {
        let dir = TempDir::new("rows-edit-restore");
        let store = opened(&dir);
        commit(&store, |tx| {
            let specs = &mut tx.internal().node_specs;
            specs.insert("k".into(), spec("original"));
        })
        .await;
        let before = memory(&store);
        commit(&store, move |tx| {
            level(tx, outer, |tx| {
                kept(tx, |state| {
                    state.node_specs.insert("k".into(), spec("edited"));
                });
                let stored = row(tx.sql, "node_specs/k").expect("a row");
                assert!(stored.contains("edited"), "{stored}");
                let specs = &mut tx.internal().node_specs;
                specs.insert("k".into(), spec("original"));
            });
        })
        .await;
        assert!(memory(&store) == before, "{outer:?}");
        assert!(reopened(&dir, store) == before, "{outer:?}");
    }
}

/// Xorshift, the same on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) % bound
    }
}

/// Few ids and values, so that a level often undoes what a savepoint inside it stored.
fn random_steps(tx: &mut Tx, random: &mut Random, depth: u32) {
    const IDS: [&str; 4] = ["a", "b", "a/b", "/"];
    for _ in 0..random.below(7) {
        let id = IDS[random.below(4) as usize];
        let value = random.below(3);
        match random.below(9) {
            0 | 1 => {
                let meta = AgentMeta {
                    ordinal: value,
                    ..Default::default()
                };
                tx.internal().agents.insert(id.into(), meta);
            }
            2 => {
                tx.internal().agents.remove(id);
            }
            3 => {
                let meta = NodeMeta {
                    review_rounds: value as u32,
                    ..Default::default()
                };
                tx.internal().nodes.insert(id.into(), meta);
            }
            4 => {
                tx.internal().nodes.remove(id);
            }
            5 => tx.internal().sequence = value,
            _ if depth < 3 => {
                let fails = random.below(2) == 0;
                let ended = tx.savepoint(|tx| {
                    random_steps(tx, random, depth + 1);
                    match fails {
                        true => Err(DaemonError::Invalid("undone".into())),
                        false => Ok(()),
                    }
                });
                assert_eq!(ended.expect("savepoint usable").is_err(), fails);
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn random_nested_savepoints_always_reload_as_memory_has_them() {
    const SEED: u64 = 0x5eed_d1b0_0000_0008;
    println!("seed {SEED:#x}");
    let dir = TempDir::new("rows-random");
    let mut store = opened(&dir);
    let mut random = Random(SEED);
    let mut changed = 0;
    for sequence in 0..1_000 {
        let before = memory(&store);
        let run = store.run(move |w| {
            let decided = w.internal(|tx| {
                random_steps(tx, &mut random, 0);
                match random.below(10) {
                    0 => Err(crate::error::invalid()),
                    _ => Ok(()),
                }
            });
            (random, decided.expect("commit").is_ok())
        });
        let (next, accepted) = run.await.expect("run");
        random = next;
        let now = memory(&store);
        assert!(accepted || now == before, "sequence {sequence}: a refusal");
        changed += u32::from(now != before);
        let stored = store.read_sql_blocking(|sql| Ok(load_state(sql)?.internal));
        let stored = stored.expect("load");
        assert!(stored == now, "seed {SEED:#x}, sequence {sequence}");
        if sequence % 100 == 99 {
            store.shutdown();
            drop(store);
            store = opened(&dir);
            assert!(memory(&store) == now, "seed {SEED:#x}, reopen {sequence}");
        }
    }
    assert!(changed > 100, "only {changed} sequences changed anything");
}

#[test]
fn an_id_may_hold_any_text() {
    let mut sql = Connection::open_in_memory().expect("open");
    migrate_schema(&mut sql).expect("migrate");
    let mut state = InternalState::default();
    for id in ["", "/", "a/b//c", "scalars", "agents/k", "é\n\"%"] {
        state.agents.insert(id.into(), AgentMeta::default());
        state.review_slots.insert(id.into(), 1);
    }
    save(&sql, &InternalState::default(), &state);
    assert!(load_state(&sql).expect("load").internal == state);
}

fn stored_counts(store: &Store) -> (i64, i64) {
    let read =
        "SELECT (SELECT COUNT(*) FROM state_snapshots), (SELECT COUNT(*) FROM meta WHERE key = ?1)";
    store
        .read_sql_blocking(|sql| {
            Ok(sql.query_row(read, [INITIALIZED], |row| Ok((row.get(0)?, row.get(1)?)))?)
        })
        .expect("counts")
}

#[tokio::test]
async fn the_marker_commits_and_rolls_back_with_the_first_rows() {
    let dir = TempDir::new("rows-marker");
    let store = opened(&dir);
    assert_eq!(stored_counts(&store), (0, 0), "a new database");
    let refused = store.run(|w| {
        w.internal(|tx| {
            kept(tx, |state| state.sequence = 7);
            Err::<(), _>(crate::error::invalid())
        })
    });
    let refused = refused.await.expect("run").expect("no storage error");
    assert!(refused.is_err());
    assert_eq!(stored_counts(&store), (0, 0), "rolled back together");
    commit(&store, |tx| tx.internal().sequence = 7).await;
    assert_eq!(stored_counts(&store), (1, 1));
    commit(&store, |tx| tx.internal().sequence = 8).await;
    assert_eq!(stored_counts(&store), (1, 1));
    assert_eq!(reopened(&dir, store).sequence, 8);
}

/// Creates a database with a few rows, then runs `damage` on the closed file.
async fn damaged(damage: &str) -> TempDir {
    let dir = TempDir::new("rows-damaged");
    let store = opened(&dir);
    commit(&store, |tx| {
        let state = tx.internal();
        state.sequence = 7;
        state.agents.insert("a".into(), AgentMeta::default());
    })
    .await;
    store.shutdown();
    drop(store);
    let sql = Connection::open(dir.0.join(DATABASE_FILE)).expect("open");
    sql.execute_batch(damage).expect("damage");
    sql.close().expect("close");
    dir
}

#[tokio::test]
async fn a_database_without_rows_or_marker_opens_as_new() {
    let dir = damaged(
        "DELETE FROM state_snapshots; DELETE FROM meta WHERE key = 'internal_state.initialized';",
    )
    .await;
    assert!(memory(&opened(&dir)) == InternalState::default());
}

#[tokio::test]
async fn damaged_rows_are_refused_and_the_file_stays_as_it_is() {
    const OLD: &str = "state snapshot internal: saved by an earlier pre-release build; move the state folder aside and start again";
    for (damage, why) in [
        ("DELETE FROM state_snapshots", "every row is missing"),
        (
            "DELETE FROM state_snapshots WHERE key = 'scalars'",
            "state snapshot scalars: missing",
        ),
        (
            "DELETE FROM state_snapshots WHERE key = 'scalars'; DELETE FROM meta",
            "state snapshot scalars: missing",
        ),
        (
            "INSERT INTO state_snapshots (key, cursor, body) VALUES ('gadgets/a', 1, '{}')",
            "\"gadgets/a\": unknown key",
        ),
        (
            "INSERT INTO state_snapshots (key, cursor, body) VALUES ('agents', 1, '{}')",
            "\"agents\": unknown key",
        ),
        (
            "INSERT INTO state_snapshots (key, cursor, body) VALUES (x'00', 1, '{}')",
            "key is not text",
        ),
        (
            "INSERT INTO state_snapshots (key, cursor, body) VALUES ('internal', 1, '{}')",
            OLD,
        ),
        (
            "DELETE FROM state_snapshots; DELETE FROM meta; INSERT INTO state_snapshots (key, cursor, body) VALUES ('internal', 1, '{}')",
            OLD,
        ),
        (
            "UPDATE state_snapshots SET body = CAST(body AS BLOB) WHERE key = 'agents/a'",
            "agents/a: codec 0: stored as Blob",
        ),
        (
            "UPDATE state_snapshots SET codec = 1 WHERE key = 'agents/a'",
            "agents/a: codec 1: stored as Text",
        ),
        (
            "UPDATE state_snapshots SET codec = 2 WHERE key = 'scalars'",
            "scalars: codec 2: unknown codec",
        ),
        (
            "UPDATE state_snapshots SET codec = 'x' WHERE key = 'scalars'",
            "scalars: codec is not an integer",
        ),
        (
            "UPDATE state_snapshots SET body = body || ' x' WHERE key = 'scalars'",
            "scalars: malformed JSON (Syntax)",
        ),
    ] {
        let dir = damaged(damage).await;
        let file = dir.0.join(DATABASE_FILE);
        let before = std::fs::read(&file).expect("read");
        match open(&dir.0) {
            Err(DaemonError::Corrupt(reason)) => assert!(reason.contains(why), "{reason}"),
            Err(other) => panic!("{damage}: not a corrupt row: {other:?}"),
            Ok(_) => panic!("{damage}: opened"),
        }
        let after = std::fs::read(&file).expect("read");
        assert!(before == after, "{damage}: the refusal changed the file");
    }
}

#[test]
fn a_row_over_the_frame_limit_is_stored_raw_and_logged() {
    let mut sql = Connection::open_in_memory().expect("open");
    migrate_schema(&mut sql).expect("migrate");
    let mut state = InternalState::default();
    let text = "hunter2 ".repeat(MAX_RAW_BYTES / 8);
    state.node_specs.insert("big".into(), spec(&text));
    state.node_specs.insert("small".into(), spec("hunter2"));
    let log = logged(|| save(&sql, &InternalState::default(), &state));
    assert_eq!(log.lines().count(), 1, "{} bytes logged", log.len());
    let stored = row(&sql, "node_specs/big").expect("raw text");
    assert!(stored.len() > MAX_RAW_BYTES);
    let bytes = format!("bytes={}", stored.len());
    for part in [
        "WARN",
        "code=\"internal_row_uncompressed\"",
        "key=\"node_specs/big\"",
        &bytes,
    ] {
        assert!(log.contains(part), "{part} in {log}");
    }
    assert!(!log.contains("hunter2"));
    assert!(load_state(&sql).expect("load").internal == state);
}

/// An id as long as the daemon's own.
fn id(kind: &str, n: usize) -> String {
    format!("{kind}-019a0000-0000-7000-8000-{n:012}")
}

fn agents(count: usize) -> impl Iterator<Item = (String, AgentMeta)> {
    (0..count).map(|n| {
        let meta = AgentMeta {
            mission_id: id("mission", n / 2),
            turn_id: id("turn", n),
            ordinal: n as u64,
            owned_files: vec![format!("daemon/kernel/src/part_{n}.rs")],
            ..Default::default()
        };
        (id("agent", n), meta)
    })
}

#[tokio::test]
async fn changing_one_of_5000_agents_writes_its_row_and_the_scalars() {
    let dir = TempDir::new("rows-budget");
    let store = opened(&dir);
    commit(&store, |tx| tx.internal().agents.extend(agents(5_000))).await;
    let changed = id("agent", 42);
    let key = format!("agents/{changed}");
    let written = store.run(move |w| {
        let note = "CREATE TEMP TABLE written (key TEXT, bytes INTEGER);
             CREATE TEMP TRIGGER note_insert AFTER INSERT ON main.state_snapshots
             BEGIN INSERT INTO written VALUES (NEW.key, octet_length(NEW.body)); END;
             CREATE TEMP TRIGGER note_update AFTER UPDATE ON main.state_snapshots
             BEGIN INSERT INTO written VALUES (NEW.key, octet_length(NEW.body)); END;
             CREATE TEMP TRIGGER note_delete AFTER DELETE ON main.state_snapshots
             BEGIN INSERT INTO written VALUES (OLD.key, 0); END;";
        w.conn.execute_batch(note).expect("note the writes");
        let decided = w.internal(|tx| {
            let meta = tx.internal().agents.get_mut(&changed);
            meta.expect("an agent").explicit_stop = true;
            Ok(())
        });
        decided.expect("commit").expect("decided");
        let mut stmt = w
            .conn
            .prepare("SELECT key, bytes FROM written ORDER BY key")
            .expect("prepare");
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
        let rows = rows
            .expect("query")
            .collect::<Result<Vec<(String, i64)>, _>>();
        rows.expect("rows")
    });
    let written = written.await.expect("run");
    let keys: Vec<&str> = written.iter().map(|(key, _)| key.as_str()).collect();
    assert_eq!(keys, [key.as_str(), "scalars"]);
    let bytes: i64 = written.iter().map(|(_, bytes)| bytes).sum();
    println!("{} rows, {bytes} bytes", written.len());
    assert!(written.len() <= 3 && bytes <= 16 * 1024, "{bytes} bytes");
    let now = memory(&store);
    assert!(reopened(&dir, store) == now);
}

/// The maps of 90 heavy days: 4,500 agents, 9,000 nodes, 9,000 specs and 2,500 missions.
fn heavy() -> InternalState {
    let mut state = InternalState::default();
    state.agents.extend(agents(4_500));
    for n in 0..9_000 {
        let meta = NodeMeta {
            mission_id: id("mission", n % 2_500),
            repo_id: id("repo", n % 3),
            attestation: Some(Attestation {
                head_sha: format!("{n:040x}"),
                baseline_id: id("baseline", n),
                attempt_id: id("attempt", n),
                ..Default::default()
            }),
            ..Default::default()
        };
        state.nodes.insert(id("node", n), meta);
        let text = format!("node {n}: ") + &"what the lane must build. ".repeat(20);
        state.node_specs.insert(id("node", n), spec(&text));
    }
    for n in 0..2_500 {
        let meta = MissionMeta {
            owner_environment_id: "env-rows".into(),
            target_folders: vec!["/projects/akort".into()],
            ..Default::default()
        };
        state.missions.insert(id("mission", n), meta);
    }
    state
}

/// Reads one byte of every 64, so that each cache line of a long text is loaded.
fn load(text: &str) -> usize {
    let bytes = text.as_bytes().iter().step_by(64);
    bytes.map(|byte| usize::from(*byte)).sum()
}

fn walk_map<V>(
    before: &BTreeMap<String, V>,
    now: &BTreeMap<String, V>,
    read: fn(&V) -> usize,
) -> usize {
    let pairs = before.iter().zip(now);
    pairs
        .map(|((a, was), (b, is))| load(a) + load(b) + read(was) + read(is))
        .sum()
}

/// Loads the keys and texts of both [`heavy`] states in the order `changed_entries` does, comparing nothing.
fn plain_walk(before: &InternalState, now: &InternalState) -> usize {
    let agents = walk_map(&before.agents, &now.agents, |meta| {
        let files: usize = meta.owned_files.iter().map(|file| load(file)).sum();
        load(&meta.mission_id) + load(&meta.turn_id) + files
    });
    let nodes = walk_map(&before.nodes, &now.nodes, |meta| {
        let attested = meta.attestation.as_ref().map_or(0, |attestation| {
            load(&attestation.head_sha)
                + load(&attestation.baseline_id)
                + load(&attestation.attempt_id)
        });
        load(&meta.mission_id) + load(&meta.repo_id) + attested
    });
    let missions = walk_map(&before.missions, &now.missions, |meta| {
        let folders: usize = meta.target_folders.iter().map(|folder| load(folder)).sum();
        load(&meta.owner_environment_id) + folders
    });
    let specs = walk_map(&before.node_specs, &now.node_specs, |meta| {
        meta.spec.as_deref().map_or(0, load)
    });
    agents + nodes + missions + specs
}

/// Measured under a load of 40 to 63 on 24 cores: 0.9 to 2.1 walks; 4.0 to 6.1 with three times the work, over 11 when
/// every entry is serialized.
const MAX_PLAIN_WALKS: f64 = 3.0;

#[test]
fn comparing_25000_entries_costs_at_most_a_few_plain_walks() {
    let before = heavy();
    let mut now = before.clone();
    now.nodes.modify(&id("node", 77), |meta| meta.done = true);
    let count = now.agents.len() + now.nodes.len() + now.node_specs.len() + now.missions.len();
    assert_eq!(count, 25_000);
    // Alternating lets other load slow both alike; the fastest run of each is the least disturbed.
    let (mut fastest, mut reference) = (Duration::MAX, Duration::MAX);
    for _ in 0..20 {
        let start = Instant::now();
        black_box(plain_walk(black_box(&before), black_box(&now)));
        reference = reference.min(start.elapsed());
        let start = Instant::now();
        let changed = black_box(changed_entries(black_box(&before), black_box(&now)));
        fastest = fastest.min(start.elapsed());
        let changed: Vec<String> = changed.iter().map(ToString::to_string).collect();
        assert_eq!(changed, [format!("nodes/{}", id("node", 77))]);
    }
    let ratio = fastest.as_secs_f64() / reference.as_secs_f64();
    let measured = format!("{fastest:?}, a plain walk {reference:?}, ratio {ratio:.2}");
    println!("compared {count} entries in {measured}");
    assert!(ratio <= MAX_PLAIN_WALKS, "{measured}");
}
