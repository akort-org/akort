//! A daemon opened on a template equals one that created its database itself, except for what [`normalized`] names.

use std::collections::BTreeMap;
use std::sync::Arc;

use rusqlite::Connection;
use rusqlite::types::Value;

use super::super::test_support::template::open_in;
use super::*;
use crate::routing::accounts::{list, verify_fresh_launch};

/// The columns that differ between any two fresh opens: wall-clock stamps, a size that follows compression, and the homes [`assert_own_homes`] checks.
const PER_OPEN: [(&str, &str); 7] = [
    ("environment", "created_at"),
    ("schema_migrations", "applied_at"),
    ("event_log_usage", "logged_bytes"),
    ("account_sources", "home_path"),
    ("account_sources", "home_dev"),
    ("account_sources", "home_ino"),
    ("account_sources", "home_chain_pins"),
];

fn config(dir: &TempDir, seeded: bool) -> DaemonConfig {
    let config = DaemonConfig::new(&dir.0)
        .with_environment(ids::ENV_LOCAL, "Local")
        .with_clock(Arc::new(ManualClock::new(at(10, 50))));
    if seeded {
        config.with_atlas_seed()
    } else {
        config
    }
}

fn rotation(hexed: &str) -> v1::SpkiRotationRecord {
    let bytes = hex::decode(hexed).expect("hex");
    v1::SpkiRotationRecord::decode(bytes.as_slice()).expect("a rotation record")
}

/// What each open makes up at random, with what stands for it: the stream epoch, and the UUID in every journal row id.
fn made_up(daemon: &AkortDaemon) -> Vec<(String, &'static str)> {
    let mut made_up = vec![(daemon.stream_epoch().to_owned(), "<epoch>")];
    let ids: Vec<String> = daemon.read(|state| state.tables.activity.keys().cloned().collect());
    for id in ids {
        let (cursor, uuid) = id.split_once('-').expect("a cursor and a UUID");
        assert_eq!((cursor.len(), uuid.len()), (20, 32), "{id}");
        made_up.push((uuid.to_owned(), "<journal row>"));
    }
    made_up
}

/// Rewrites what is [`made_up`], the per-open columns, and the key and signature of the host-key record.
fn normalized(table: &str, made_up: &[(String, &str)], mut row: BTreeMap<String, Value>) -> String {
    if table == "event_log" {
        let (Some(Value::Integer(codec)), Some(Value::Blob(body))) =
            (row.remove("codec"), row.remove("body"))
        else {
            panic!("an event without a body");
        };
        let body = storage::codec::decode(&"event", codec, &body).expect("decode");
        row.insert("body".into(), Value::Blob(body.into_owned()));
    }
    if row.get("key") == Some(&Value::Text("mesh.spki_rotation".into())) {
        let Some(Value::Text(stored)) = row.get("value") else {
            panic!("a rotation record is text");
        };
        let mut record = rotation(stored);
        record.current_spki.clear();
        record.origin_ed25519_sig.clear();
        row.insert("value".into(), Value::Text(format!("{record:?}")));
    }
    for (_, column) in PER_OPEN.iter().filter(|(named, _)| *named == table) {
        assert!(row.remove(*column).is_some(), "{table}.{column}");
    }
    for value in row.values_mut() {
        match value {
            Value::Text(text) => *text = without(text, made_up),
            Value::Blob(bytes) => {
                for (value, _) in made_up {
                    while let Some(at) = bytes
                        .windows(value.len())
                        .position(|window| window == value.as_bytes())
                    {
                        bytes[at..at + value.len()].fill(b'#');
                    }
                }
            }
            Value::Null | Value::Integer(_) | Value::Real(_) => {}
        }
    }
    format!("{row:?}")
}

fn without(text: &str, made_up: &[(String, &str)]) -> String {
    let replace = |text: String, (value, name): &(String, &str)| text.replace(value, name);
    made_up.iter().fold(text.to_owned(), replace)
}

fn query(conn: &Connection, sql: &str) -> Vec<BTreeMap<String, Value>> {
    let mut statement = conn.prepare(sql).expect("prepare");
    let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
    statement
        .query_map([], |row| {
            let cells = columns.iter().enumerate();
            cells
                .map(|(i, name)| Ok((name.clone(), row.get(i)?)))
                .collect()
        })
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

/// Every table's rows, plus the schema and the pragmas the file itself records.
fn contents(daemon: &AkortDaemon) -> BTreeMap<String, Vec<String>> {
    let conn = Connection::open(daemon.database_path()).expect("open");
    let made_up = made_up(daemon);
    let mut contents = BTreeMap::new();
    for pragma in [
        "journal_mode",
        "page_size",
        "auto_vacuum",
        "user_version",
        "application_id",
    ] {
        let set = query(&conn, &format!("PRAGMA {pragma}"));
        contents.insert(format!("PRAGMA {pragma}"), vec![format!("{set:?}")]);
    }
    let schema = query(
        &conn,
        "SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name",
    );
    for object in &schema {
        let (Some(Value::Text(kind)), Some(Value::Text(name))) =
            (object.get("type"), object.get("name"))
        else {
            panic!("an unnamed object: {object:?}");
        };
        if kind == "table" {
            let rows = query(&conn, &format!("SELECT * FROM \"{name}\""));
            let mut rows: Vec<String> = rows
                .into_iter()
                .map(|row| normalized(name, &made_up, row))
                .collect();
            rows.sort();
            contents.insert(name.clone(), rows);
        }
    }
    let schema = schema.iter().map(|object| format!("{object:?}")).collect();
    contents.insert("sqlite_master".into(), schema);
    contents
}

fn assert_same(fresh: &AkortDaemon, templated: &AkortDaemon) {
    let (expected, found) = (contents(fresh), contents(templated));
    assert!(expected.keys().eq(found.keys()), "the same tables");
    for (table, rows) in &expected {
        let other = &found[table];
        for (row, other) in rows.iter().zip(other) {
            assert_eq!(row, other, "{table}");
        }
        assert_eq!(rows.len(), other.len(), "rows of {table}");
    }
    assert_eq!(fresh.head(), templated.head());
    let internal = |daemon: &AkortDaemon| daemon.read(|state| state.internal.clone());
    assert!(internal(fresh) == internal(templated), "the internal state");
    let tables = |daemon: &AkortDaemon| {
        let tables = daemon.read(|state| format!("{:?}", state.tables));
        without(&tables, &made_up(daemon))
    };
    assert!(tables(fresh) == tables(templated), "the served tables");
}

/// Every seeded source launches, and each Local one in a home under this daemon's own state dir.
fn assert_own_homes(daemon: &AkortDaemon) {
    let conn = Connection::open(daemon.database_path()).expect("open");
    let accounts = daemon.state_dir().canonicalize().expect("a state dir");
    let accounts = accounts.join("accounts");
    let mut homes = 0;
    let mut sources = 0;
    for provider in ["claude", "codex", "antigravity", "opencode", "local_v1"] {
        for source in list(&conn, provider).expect("list the sources") {
            let home = verify_fresh_launch(&conn, daemon.state_dir(), &source)
                .unwrap_or_else(|error| panic!("{} launches: {error}", source.account_id));
            if let Some(home) = home {
                assert_eq!(home, accounts.join(provider).join(&source.account_id));
                homes += 1;
            }
            sources += 1;
        }
    }
    assert_eq!((sources, homes), (7, 6));
}

#[test]
fn a_seed_over_an_existing_source_is_refused() {
    let dir = TempDir::new("template-partial");
    let daemon = AkortDaemon::open(config(&dir, false)).expect("open a bare daemon");
    daemon.shutdown();
    drop(daemon);
    let conn = Connection::open(dir.0.join(storage::DATABASE_FILE)).expect("open");
    conn.execute(
        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind, priority, enabled,
           refresh_owner, base_url, created_at_ms, updated_at_ms)
         VALUES (?1, 'local_v1', 'own', 'custom', 0, 1, 'none', 'https://gpu.example/v1', 1, 1)",
        [ids::ACCOUNT_STUDIO_GPU],
    )
    .expect("insert one source");
    drop(conn);
    let refused = AkortDaemon::open(config(&dir, true))
        .err()
        .expect("a refusal");
    assert!(refused.to_string().contains("seed rejected"), "{refused}");
    assert!(!dir.0.join("accounts/claude/claude-max").exists());
}

#[test]
fn a_seeded_store_with_a_missing_or_foreign_source_is_refused() {
    let run = TempDir::new("template-damaged-run");
    for (damage, left) in [
        ("DELETE FROM account_sources", 0),
        (
            "DELETE FROM account_sources WHERE account_id = 'codex-team'",
            6,
        ),
        (
            "UPDATE account_sources SET provider = 'codex', generation = generation + 1 WHERE account_id = 'claude-max'",
            7,
        ),
    ] {
        for templated in [false, true] {
            let dir = TempDir::new("template-damaged");
            let daemon = match templated {
                true => open_in(&run.0, config(&dir, true)),
                false => AkortDaemon::open(config(&dir, true)),
            }
            .expect("open a seeded daemon");
            daemon.shutdown();
            drop(daemon);

            let conn = Connection::open(dir.0.join(storage::DATABASE_FILE)).expect("open");
            let guard: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE name = 'account_sources_never_deleted'",
                    [],
                    |row| row.get(0),
                )
                .expect("the delete guard");
            conn.execute_batch(&format!(
                "DROP TRIGGER account_sources_never_deleted; {damage}; {guard};"
            ))
            .expect("damage the sources");

            let refused = AkortDaemon::open(config(&dir, true))
                .err()
                .unwrap_or_else(|| panic!("templated {templated}: opened after {damage}"));
            assert!(refused.to_string().contains("seed rejected"), "{refused}");
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM account_sources", [], |row| row.get(0))
                .expect("count the sources");
            assert_eq!(count, left, "nothing is refilled after {damage}");
        }
    }
}

#[test]
fn a_templated_open_equals_a_fresh_one() {
    for seeded in [false, true] {
        let run = TempDir::new("template-run");
        let (fresh_dir, dir) = (
            TempDir::new("template-fresh"),
            TempDir::new("template-copy"),
        );
        let fresh = AkortDaemon::open(config(&fresh_dir, seeded)).expect("open a fresh daemon");
        let templated = open_in(&run.0, config(&dir, seeded)).expect("open on a template");
        assert_same(&fresh, &templated);
        let journal: Vec<_> = fresh.read(|state| {
            let rows = state.tables.activity.values();
            rows.map(|row| (row.kind(), row.agent_id.clone())).collect()
        });
        let rollover = v1::ActivityKind::RouteRollover;
        let recorded = seeded.then(|| (rollover, Some(ids::AGENT_MAP_VIEW.to_owned())));
        assert_eq!(journal, Vec::from_iter(recorded), "the seed's one event");
        if seeded {
            assert_own_homes(&fresh);
            assert_own_homes(&templated);
        }
        fresh.shutdown();
        templated.shutdown();
    }
}

#[test]
fn daemons_of_one_test_share_only_the_seeded_rows() {
    let run = TempDir::new("template-shared-run");
    let dirs = ["a", "b"].map(|name| TempDir::new(&format!("template-{name}")));
    let [first, second] = [0, 1].map(|i| {
        let opened = open_in(&run.0, config(&dirs[i], true));
        opened.expect("open on a template")
    });
    assert_same(&first, &second);
    assert_own_homes(&first);
    assert_own_homes(&second);
    assert_ne!(first.stream_epoch(), second.stream_epoch());
    let record = |daemon: &AkortDaemon| {
        let conn = Connection::open(daemon.database_path()).expect("open");
        let stored = storage::read_meta(&conn, "mesh.spki_rotation").expect("read");
        rotation(&stored.expect("a record"))
    };
    assert_ne!(record(&first).current_spki, record(&second).current_spki);
    assert_eq!(record(&first).rotation_seq, 1);

    let epoch = first.stream_epoch().to_owned();
    first.shutdown();
    drop(first);
    let reopened = open_in(&run.0, config(&dirs[0], true)).expect("reopen");
    assert_eq!(reopened.stream_epoch(), epoch, "an existing database stays");
    assert_own_homes(&reopened);
    reopened.shutdown();
    second.shutdown();
}

#[test]
fn racing_opens_each_get_a_whole_database() {
    let run = TempDir::new("template-race");
    let dirs: Vec<TempDir> = (0..8).map(|_| TempDir::new("template-racer")).collect();
    let start = std::sync::Barrier::new(dirs.len());
    std::thread::scope(|scope| {
        for (i, dir) in dirs.iter().enumerate() {
            let (run, start) = (&run.0, &start);
            scope.spawn(move || {
                start.wait();
                let daemon = open_in(run, config(dir, i % 2 == 0)).expect("open on a template");
                let conn = Connection::open(daemon.database_path()).expect("open");
                let check: String = conn
                    .query_row("PRAGMA integrity_check", [], |row| row.get(0))
                    .expect("integrity check");
                assert_eq!(check, "ok");
                daemon.shutdown();
            });
        }
    });
    let left = std::fs::read_dir(&run.0).expect("list").count();
    assert_eq!(
        left, 2,
        "one seeded and one bare template, and no build folder"
    );
}

#[test]
#[should_panic(expected = "template")]
fn a_template_that_cannot_be_built_fails_the_test() {
    let dir = TempDir::new("template-unbuildable");
    let run = dir.0.join("file");
    std::fs::write(&run, b"not a folder").expect("write");
    let _ = open_in(&run, config(&dir, false));
}
