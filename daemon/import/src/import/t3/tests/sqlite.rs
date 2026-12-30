// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::Path;

use akort_proto::v1::IssueCode;

use super::super::fork_db::tests::assert_wal_too_large;
use super::super::sqlite::hooks::on_before_copy;
use super::super::sqlite::{open_sqlite_readonly, sqlite_uri};
use super::logs::logged;
use super::{T3_BASE, t3_db};
use crate::harness::session_store::test_support::TempDir;
use crate::import::snapshots::{
    MAX_SNAPSHOT_DB_BYTES, T3_DB, scan, scan_and_load_snapshot, unchanged,
};
use crate::import::source::SourceKind;

#[cfg(unix)]
#[test]
fn a_t3_database_swapped_before_sqlite_opens_it_is_never_read() {
    let state = TempDir::new("snap-t3-swap-state");
    let source = TempDir::new("snap-t3-swap-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let db = root.join(T3_DB);
    let seed = |path: &Path, text: &str| {
        t3_db(
            path,
            &format!(
                "{T3_BASE} INSERT INTO projection_threads VALUES ('t');
                     INSERT INTO projection_thread_messages VALUES ('m', 't', 'user', '{text}', '1');"
            ),
        )
    };
    seed(&db, "checked");
    let other = source.0.join("other.sqlite");
    seed(&other, "swapped-in secret");
    let (swapped, target) = (db.clone(), other.clone());
    crate::import::source::hooks::on_before_open(move || {
        fs::rename(&target, &swapped).unwrap();
    });
    let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0);
    assert!(
        scanned.is_err(),
        "a database replaced after its checks is refused"
    );
}

#[test]
fn t3_live_wal_cold_wal_and_crashed_wal_open_strictly_readonly() {
    let state = TempDir::new("snap-wal-state");

    // 1. Live WAL with active writer holding -shm and uncommitted/committed frames.
    let live_src = TempDir::new("snap-wal-live");
    let live_root = fs::canonicalize(&live_src.0).unwrap();
    let live_db = live_root.join(T3_DB);
    let writer = rusqlite::Connection::open(&live_db).unwrap();
    writer
        .execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t-live');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't-live', 'user', 'from wal', '1');"
        ))
        .unwrap();
    assert!(live_root.join("statev2.sqlite-shm").exists());
    assert!(
        live_root
            .join("statev2.sqlite-wal")
            .metadata()
            .unwrap()
            .len()
            > 0
    );
    let scanned = scan(SourceKind::T3Code, live_root.to_str().unwrap(), &state.0).unwrap();
    assert_eq!(scanned.migration.as_ref().unwrap().threads.len(), 1);
    assert!(unchanged(
        SourceKind::T3Code,
        &live_root,
        &scanned.fingerprint
    ));
    let (_, turns) = scan_and_load_snapshot(
        SourceKind::T3Code,
        live_root.to_str().unwrap(),
        &state.0,
        &["thread:t-live".into()],
        10,
    )
    .unwrap();
    assert_eq!(turns["thread:t-live"].turns[0].text, "from wal");
    drop(writer);

    // 2. Cold quiesced WAL (no -shm, no -wal): opens via immutable=1 and creates zero sidecars.
    let cold_src = TempDir::new("snap-wal-cold");
    let cold_root = fs::canonicalize(&cold_src.0).unwrap();
    let cold_db = cold_root.join(T3_DB);
    {
        let conn = rusqlite::Connection::open(&cold_db).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t-cold');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't-cold', 'user', 'cold wal', '1');
                 PRAGMA wal_checkpoint(TRUNCATE);"
        ))
        .unwrap();
    }
    let _ = fs::remove_file(cold_root.join("statev2.sqlite-shm"));
    let _ = fs::remove_file(cold_root.join("statev2.sqlite-wal"));
    let scanned = scan(SourceKind::T3Code, cold_root.to_str().unwrap(), &state.0).unwrap();
    assert_eq!(scanned.migration.as_ref().unwrap().threads.len(), 1);
    assert!(!cold_root.join("statev2.sqlite-shm").exists());
    assert!(!cold_root.join("statev2.sqlite-wal").exists());

    // 3. Crashed WAL (non-empty -wal without -shm): reads private copy, leaves source dir untouched.
    let crash_src = TempDir::new("snap-wal-crash");
    let crash_root = fs::canonicalize(&crash_src.0).unwrap();
    let crash_db = crash_root.join(T3_DB);
    {
        let conn = rusqlite::Connection::open(&crash_db).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
                 PRAGMA wal_autocheckpoint = 0;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t-crash');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't-crash', 'user', 'recovered wal', '1');"
        ))
        .unwrap();
        // Copy raw files while writer holds WAL uncheckpointed to simulate crashed WAL without -shm.
        fs::copy(&crash_db, crash_root.join("raw.sqlite")).unwrap();
        fs::copy(
            crash_root.join("statev2.sqlite-wal"),
            crash_root.join("raw.sqlite-wal"),
        )
        .unwrap();
    }
    let _ = fs::remove_file(&crash_db);
    let _ = fs::remove_file(crash_root.join("statev2.sqlite-wal"));
    let _ = fs::remove_file(crash_root.join("statev2.sqlite-shm"));
    fs::rename(crash_root.join("raw.sqlite"), &crash_db).unwrap();
    fs::rename(
        crash_root.join("raw.sqlite-wal"),
        crash_root.join("statev2.sqlite-wal"),
    )
    .unwrap();
    assert!(!crash_root.join("statev2.sqlite-shm").exists());
    assert!(
        crash_root
            .join("statev2.sqlite-wal")
            .metadata()
            .unwrap()
            .len()
            > 0
    );
    let scanned = scan(SourceKind::T3Code, crash_root.to_str().unwrap(), &state.0).unwrap();
    assert_eq!(scanned.migration.as_ref().unwrap().threads.len(), 1);
    assert!(
        !crash_root.join("statev2.sqlite-shm").exists(),
        "crashed WAL recovery must never create -shm in source dir"
    );
    let (_, turns) = scan_and_load_snapshot(
        SourceKind::T3Code,
        crash_root.to_str().unwrap(),
        &state.0,
        &["thread:t-crash".into()],
        10,
    )
    .unwrap();
    assert_eq!(turns["thread:t-crash"].turns[0].text, "recovered wal");
}

#[cfg(unix)]
#[test]
fn unchanged_rejects_root_swap_and_missing_db() {
    let state = TempDir::new("snap-unchanged-state");
    let parent = TempDir::new("snap-unchanged-src");
    let root = fs::canonicalize(&parent.0).unwrap().join("t3");
    fs::create_dir_all(&root).unwrap();
    t3_db(
        &root.join(T3_DB),
        &format!(
            "{T3_BASE}
                 INSERT INTO projection_threads VALUES ('t1');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '1');"
        ),
    );
    let scanned = scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).unwrap();
    assert!(unchanged(SourceKind::T3Code, &root, &scanned.fingerprint));

    let moved = fs::canonicalize(&parent.0).unwrap().join("moved");
    fs::rename(&root, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &root).unwrap();
    assert!(!unchanged(SourceKind::T3Code, &root, &scanned.fingerprint));
}

#[test]
fn sqlite_uri_percent_encodes_reserved_chars_and_preserves_utf8() {
    let uri = sqlite_uri(Path::new("/home/ümit/a%b?c#d/statev2.sqlite"), true).unwrap();
    assert_eq!(
        uri,
        "file:/home/ümit/a%25b%3Fc%23d/statev2.sqlite?mode=ro&immutable=1"
    );
    let ro = sqlite_uri(Path::new("/tmp/db.sqlite"), false).unwrap();
    assert_eq!(ro, "file:/tmp/db.sqlite?mode=ro&readonly_shm=1");
}

#[cfg(unix)]
#[test]
fn t3_rejects_symlinked_wal_and_journal_sidecars() {
    let state = TempDir::new("snap-sidecar-state");
    let source = TempDir::new("snap-sidecar-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let decoy = root.join("decoy");
    fs::write(&decoy, "decoy").unwrap();

    let wal_dir = root.join("wal-symlink");
    fs::create_dir_all(&wal_dir).unwrap();
    let wal_db = wal_dir.join(T3_DB);
    {
        let conn = rusqlite::Connection::open(&wal_db).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t1');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '1');"
        ))
        .unwrap();
    }
    let _ = fs::remove_file(wal_dir.join("statev2.sqlite-wal"));
    fs::write(wal_dir.join("statev2.sqlite-shm"), "shm").unwrap();
    std::os::unix::fs::symlink(&decoy, wal_dir.join("statev2.sqlite-wal")).unwrap();
    let wal_err = scan(SourceKind::T3Code, wal_dir.to_str().unwrap(), &state.0)
        .err()
        .and_then(|r| r.code());
    assert_eq!(wal_err, Some(akort_proto::v1::IssueCode::InvalidArgument));

    let del_dir = root.join("journal-symlink");
    fs::create_dir_all(&del_dir).unwrap();
    let del_db = del_dir.join(T3_DB);
    t3_db(
        &del_db,
        &format!(
            "PRAGMA journal_mode = DELETE;
                 {T3_BASE}
                 INSERT INTO projection_threads VALUES ('t1');
                 INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '1');"
        ),
    );
    std::os::unix::fs::symlink(&decoy, del_dir.join("statev2.sqlite-journal")).unwrap();
    let del_err = scan(SourceKind::T3Code, del_dir.to_str().unwrap(), &state.0)
        .err()
        .and_then(|r| r.code());
    assert_eq!(del_err, Some(akort_proto::v1::IssueCode::InvalidArgument));
}

#[test]
fn a_main_wal_over_the_limit_rejects_through_the_size_check_and_the_copy() {
    let state = TempDir::new("snap-wal-limit-state");
    let source = TempDir::new("snap-wal-limit-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let (db, wal) = (root.join(T3_DB), root.join("statev2.sqlite-wal"));
    let set_len = |path: &Path, bytes: u64| {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(bytes).unwrap();
    };
    let check = |case: &str| {
        let (result, log) =
            logged(|| scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0).map(|_| ()));
        let rejection = result.err().unwrap_or_else(|| panic!("{case}: {log}"));
        assert_wal_too_large(&rejection, &log, "main");
        assert!(!log.contains(root.to_str().unwrap()), "{log}");
        assert_eq!(fs::read_dir(&state.0).unwrap().count(), 0, "{case}");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2, "{case}");
    };
    for grows in [wal.clone(), db.clone()] {
        let _ = fs::remove_file(&db);
        let _ = fs::remove_file(&wal);
        t3_db(&db, &format!("PRAGMA journal_mode = WAL; {T3_BASE}"));
        fs::write(&wal, [0; 4096]).unwrap();
        on_before_copy(move || set_len(&grows, MAX_SNAPSHOT_DB_BYTES + 1));
        check("copy overflow");
        check("size check");
    }
}

#[test]
fn a_private_copy_directory_that_cannot_be_made_rejects_the_import() {
    let state = TempDir::new("snap-wal-nostate");
    let source = TempDir::new("snap-wal-nostate-src");
    let root = fs::canonicalize(&source.0).unwrap();
    let db = root.join(T3_DB);
    t3_db(&db, &format!("PRAGMA journal_mode = WAL; {T3_BASE}"));
    fs::write(root.join("statev2.sqlite-wal"), [0; 4096]).unwrap();
    let err = open_sqlite_readonly(&root, true, &state.0.join("missing"))
        .err()
        .unwrap();
    assert_eq!(err.code(), Some(IssueCode::Unsupported));
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
}
