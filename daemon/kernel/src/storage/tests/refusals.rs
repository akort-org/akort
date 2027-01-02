//! Databases this binary must refuse, and leave byte for byte as they were.

use std::collections::BTreeMap;
use std::path::Path;

use super::*;

/// The checksum every database made before the single schema file recorded for version 1.
const PRE_RELEASE_V1: &str = "c1082fecc47670fc";

const MIGRATIONS_TABLE: &str = "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, checksum TEXT NOT NULL, applied_at TEXT NOT NULL);";

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("akort-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn database(&self) -> PathBuf {
        self.0.join(DATABASE_FILE)
    }

    /// Every file by name with its bytes.
    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        std::fs::read_dir(&self.0)
            .expect("list")
            .map(|entry| {
                let entry = entry.expect("entry");
                let bytes = std::fs::read(entry.path()).expect("read");
                (entry.file_name().to_string_lossy().into_owned(), bytes)
            })
            .collect()
    }

    fn write(&self, journal_mode: &str, script: &str) {
        let sql = Connection::open(self.database()).expect("open");
        sql.pragma_update(None, "journal_mode", journal_mode)
            .expect("journal mode");
        sql.execute_batch(script).expect("fixture");
        sql.close().expect("close");
    }

    /// The refusal every way of opening gives, once each has left the directory as it was.
    fn refused(&self) -> String {
        type Open = fn(&Path) -> Result<(), DaemonError>;
        let opens: [(&str, Open); 3] = [
            ("open", |dir| Store::open_preflight(dir, None).map(drop)),
            ("preflight", |dir| preflight_state_dir(dir, None).map(drop)),
            ("migrate", |dir| {
                migrate_schema(&mut Connection::open(dir.join(DATABASE_FILE))?)
            }),
        ];
        let before = self.files();
        assert_eq!(before.keys().collect::<Vec<_>>(), [DATABASE_FILE]);
        let mut refusals = Vec::new();
        for (way, open) in opens {
            let error = open(&self.0).expect_err(way).to_string();
            let after = self.files();
            assert!(
                after.keys().eq(before.keys()),
                "{way} left {:?}",
                after.keys()
            );
            assert!(after == before, "{way} changed the refused file");
            refusals.push(error);
        }
        refusals.dedup();
        assert_eq!(refusals.len(), 1, "{refusals:?}");
        refusals.remove(0)
    }

    fn assert_asks_for_a_reset(&self) {
        let error = self.refused();
        let database = self.database().display().to_string();
        for part in ["pre-release", "reset", database.as_str()] {
            assert!(error.contains(part), "{part:?} in {error}");
        }
        assert!(!error.contains("newer than"), "{error}");
    }
}

fn record(version: i64, checksum: &str) -> String {
    format!("INSERT INTO schema_migrations VALUES ({version}, '{checksum}', 'then');")
}

#[test]
fn a_database_of_another_program_is_refused_untouched() {
    for journal_mode in ["delete", "wal"] {
        for script in [
            "CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO notes (body) VALUES ('mine');".to_owned(),
            "CREATE VIEW one AS SELECT 1;".to_owned(),
            format!("{MIGRATIONS_TABLE} CREATE TABLE notes (id INTEGER PRIMARY KEY);"),
        ] {
            let dir = Dir::new("refuse-foreign");
            dir.write(journal_mode, &script);
            let error = dir.refused();
            let foreign = "not an Akort database: it has content but records no schema version";
            assert!(
                error.contains(foreign),
                "{journal_mode} {script}: {error}"
            );
        }
    }
}

#[test]
fn a_pre_release_database_is_refused_untouched_and_asks_for_a_reset() {
    let versions = |newest: i64| -> String {
        (2..=newest)
            .map(|version| record(version, "other"))
            .collect()
    };
    let old = record(1, PRE_RELEASE_V1);
    for journal_mode in ["delete", "wal"] {
        for rows in [
            format!("{old}{}", versions(22)),
            old.clone(),
            versions(2),
            record(LATEST_SCHEMA_VERSION + 1, "other"),
        ] {
            let dir = Dir::new("refuse-pre-release");
            let script = format!(
                "{MIGRATIONS_TABLE} {rows}
                 CREATE TABLE environment (singleton INTEGER PRIMARY KEY, environment_id TEXT);
                 INSERT INTO environment VALUES (1, 'env-old');"
            );
            dir.write(journal_mode, &script);
            dir.assert_asks_for_a_reset();
        }
    }
}

#[test]
fn every_changed_schema_file_asks_for_a_reset_and_is_left_untouched() {
    let mut variants = 0;
    for version in 1..=LATEST_SCHEMA_VERSION {
        let dir = Dir::new("refuse-changed-file");
        drop(Store::open_preflight(&dir.0, None).expect("a fresh database"));
        let sql = Connection::open(dir.database()).expect("open");
        let changed = sql
            .execute(
                "UPDATE schema_migrations SET checksum = 'other' WHERE version = ?1",
                [version],
            )
            .expect("an older file's checksum");
        assert_eq!(changed, 1, "version {version} is recorded");
        sql.close().expect("close");
        dir.assert_asks_for_a_reset();
        variants += 1;
    }
    assert_eq!(variants, 3, "the shipped schema files");
    println!("variants: {variants}");
}

#[test]
fn recorded_rows_without_a_version_number_are_not_an_empty_history() {
    for journal_mode in ["delete", "wal"] {
        let dir = Dir::new("refuse-null-version");
        dir.write(
            journal_mode,
            "CREATE TABLE schema_migrations (version INTEGER, checksum TEXT, applied_at TEXT);
             INSERT INTO schema_migrations VALUES (NULL, 'other', 'then');",
        );
        dir.assert_asks_for_a_reset();
    }
}

#[test]
fn a_forward_migrated_database_is_refused_untouched_as_newer() {
    let dir = Dir::new("refuse-newer");
    drop(Store::open_preflight(&dir.0, None).expect("a fresh database"));
    let newer = LATEST_SCHEMA_VERSION + 1;
    dir.write("wal", &record(newer, "later"));
    let error = dir.refused();
    let named = format!("schema version {newer} is newer than this akortd supports");
    assert!(error.contains(&named), "{error}");
}

#[test]
fn a_missing_or_empty_file_is_a_fresh_database() {
    for empty in [false, true] {
        let dir = Dir::new("fresh");
        if empty {
            std::fs::write(dir.database(), b"").expect("empty file");
        }
        for _ in 0..2 {
            drop(Store::open_preflight(&dir.0, None).expect("opens"));
        }
        assert_eq!(
            schema_version(&dir.database()).expect("version"),
            LATEST_SCHEMA_VERSION as u32
        );
    }
}
