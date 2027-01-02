// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{Receiver, channel};
use std::thread;

use super::*;
use crate::tests::TempDir;

const WRITER_DB: &str = "AKORT_TEST_T3_OPEN_WRITER_DB";
/// Longer than SQLite's own wait, so only a writer that hangs reaches it.
const REPLY: Duration = Duration::from_secs(30);
const WAL_SEED: &str = "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; \
    CREATE TABLE t (body TEXT); INSERT INTO t VALUES ('checkpointed'); \
    PRAGMA wal_checkpoint(TRUNCATE); INSERT INTO t VALUES ('only in the wal');";
const ROLLBACK_SEED: &str = "PRAGMA journal_mode = DELETE; \
    CREATE TABLE t (body TEXT); INSERT INTO t VALUES ('rollback');";
const WAL_ROWS: [&str; 2] = ["checkpointed", "only in the wal"];

/// The second process: runs each line it gets; does nothing in a normal test run.
#[test]
fn writer_process() {
    let Some(path) = std::env::var_os(WRITER_DB) else {
        return;
    };
    let conn = Connection::open(path).expect("writer open");
    for line in std::io::stdin().lines() {
        match line.expect("stdin").as_str() {
            "close" => {
                drop(conn);
                println!("\n@closed");
                return;
            }
            sql => match conn.execute_batch(sql) {
                Ok(()) => println!("\n@done"),
                Err(error) => println!("\n@failed: {error}"),
            },
        }
    }
}

/// Killed when it is dropped.
struct Writer {
    child: Child,
    replies: Receiver<String>,
}

impl Writer {
    fn start(db: &Path, sql: &str) -> Self {
        let mut child = Command::new(std::env::current_exe().expect("exe"))
            .args(["--exact", "t3::open::tests::writer_process", "--nocapture"])
            .env(WRITER_DB, db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn writer");
        let output = BufReader::new(child.stdout.take().expect("stdout"));
        let (send, replies) = channel();
        thread::spawn(move || {
            let lines = output.lines().map_while(Result::ok);
            for line in lines.filter(|line| line.starts_with('@')) {
                if send.send(line).is_err() {
                    return;
                }
            }
        });
        let mut writer = Self { child, replies };
        writer.run(sql);
        writer
    }

    fn ask(&mut self, line: &str) -> String {
        let input = self.child.stdin.as_mut().expect("stdin");
        writeln!(input, "{line}").expect("send");
        self.replies.recv_timeout(REPLY).expect("a reply in time")
    }

    fn run(&mut self, sql: &str) {
        assert_eq!(self.ask(sql), "@done", "{sql}");
    }

    fn close(mut self) {
        assert_eq!(self.ask("close"), "@closed");
    }

    fn kill(self) {}
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An empty folder for a database of the name T3 or its fork uses.
struct Place {
    _tmp: TempDir,
    root: PathBuf,
    name: &'static str,
}

impl Place {
    fn path(&self, end: &str) -> PathBuf {
        self.root.join(format!("{}{end}", self.name))
    }

    fn writer(&self, sql: &str) -> Writer {
        Writer::start(&self.path(""), sql)
    }

    fn closed(self, sql: &str) -> Self {
        self.writer(sql).close();
        self
    }

    fn dir(&self) -> Dir {
        Dir::open(&self.root).expect("dir")
    }

    fn db_stamp(&self) -> Option<Stamp> {
        self.dir().stamp(self.name).expect("stamp")
    }

    fn rows(&self) -> Result<Vec<String>, ReadError> {
        self.rows_while(|_| Ok(()))
    }

    /// Reads the rows, lets `act` happen and ends the read with what it gives.
    fn rows_while(
        &self,
        act: impl FnOnce(&Transaction<'_>) -> Result<(), ReadError>,
    ) -> Result<Vec<String>, ReadError> {
        let read = |sql: &Transaction<'_>| {
            let rows = rows(sql)?;
            act(sql).map(|()| rows)
        };
        Ok(with_read(&self.dir(), self.name, read)?.expect("a database"))
    }

    /// Every name, with its bytes if it is a file.
    fn bytes(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        let entries = fs::read_dir(&self.root).expect("list");
        let entry = |entry: std::io::Result<fs::DirEntry>| {
            let entry = entry.expect("entry");
            let name = entry.file_name().into_string().expect("name");
            (name, fs::read(entry.path()).ok())
        };
        entries.map(entry).collect()
    }
}

fn rows(sql: &Transaction<'_>) -> Result<Vec<String>, ReadError> {
    let mut statement = sql
        .prepare("SELECT body FROM t ORDER BY rowid")
        .map_err(sql_error)?;
    let rows = statement
        .query_map([], |row| row.get(0))
        .map_err(sql_error)?;
    rows.collect::<Result<_, _>>().map_err(sql_error)
}

/// Runs `test` for each case with both databases' names, and prints how many that were.
fn for_each<T: Copy>(cases: &[T], expected: usize, test: impl Fn(Place, T)) {
    let mut variants = 0;
    for (folder, name) in [
        ("t3", "statev2.sqlite"),
        ("t3/fork", "orchestration.sqlite"),
    ] {
        for case in cases {
            let tmp = TempDir::new("t3-open");
            let root = tmp.path().join(folder);
            fs::create_dir_all(&root).expect("folder");
            test(
                Place {
                    _tmp: tmp,
                    root,
                    name,
                },
                *case,
            );
            variants += 1;
        }
    }
    assert_eq!(variants, expected);
    println!("variants: {variants}");
}

#[test]
fn five_states_return_rows_or_sentence_and_leave_source_bytes_unchanged() {
    let states = [
        "running",
        "killed",
        "closed",
        "wal without shm",
        "no wal",
        "empty wal",
        "emptied wal",
        "empty shm",
    ];
    for_each(&states, 16, |place, state| {
        let seed = if state == "no wal" {
            ROLLBACK_SEED
        } else {
            WAL_SEED
        };
        let mut writer = Some(place.writer(seed));
        match state {
            "running" => {}
            "emptied wal" => {
                let writer = writer.as_mut().expect("writer");
                writer.run("PRAGMA wal_checkpoint(TRUNCATE);");
                let wal = fs::metadata(place.path("-wal")).expect("wal");
                assert_eq!((wal.len(), place.path("-shm").exists()), (0, true));
            }
            "killed" | "wal without shm" | "empty shm" => writer.take().expect("writer").kill(),
            _ => writer.take().expect("writer").close(),
        }
        match state {
            "wal without shm" => fs::remove_file(place.path("-shm")).expect("remove"),
            "empty wal" => fs::write(place.path("-wal"), "").expect("write"),
            "empty shm" => fs::write(place.path("-shm"), "").expect("write"),
            _ => {}
        }
        let before = place.bytes();
        let expected = match state {
            "wal without shm" => Err(START_T3),
            "no wal" => Ok(vec!["rollback".to_owned()]),
            _ => Ok(WAL_ROWS.map(str::to_owned).to_vec()),
        };
        assert_eq!(place.rows(), expected, "{state}");
        assert_eq!(place.bytes(), before, "{state}");
    });
}

#[test]
fn every_other_set_of_files_is_refused_before_sqlite_opens_one() {
    let (none, empty, full) = (None, Some(""), Some("x"));
    let sets = [
        [empty, none, full],
        [full, none, none],
        [full, none, full],
        [empty, full, full],
        [full, full, full],
        [none, full, none],
        [none, empty, none],
        [none, full, full],
        [none, none, full],
        [none, none, empty],
    ];
    for_each(&sets, 20, |place, set| {
        let place = place.closed(WAL_SEED);
        let sides = SIDES.into_iter().zip(set);
        for (end, text) in sides {
            if let Some(text) = text {
                fs::write(place.path(end), text).expect("write");
            }
        }
        let before = place.bytes();
        hooks::take_opened();
        assert_eq!(place.rows(), Err(START_T3), "{set:?}");
        assert_eq!((hooks::take_opened(), place.bytes()), (0, before));
    });
}

#[test]
fn an_empty_database_is_refused_with_its_sentence() {
    for_each(&[()], 2, |place, ()| {
        for end in ["", "-wal", "-shm"] {
            fs::write(place.path(end), if end.is_empty() { "" } else { "x" }).expect("write");
        }
        let before = place.bytes();
        assert_eq!(place.rows(), Err(START_T3));
        assert_eq!(place.bytes(), before);
    });
}

#[test]
fn immutable_read_held_at_barrier_rejects_writer_changes_a_to_d() {
    let insert = "PRAGMA wal_autocheckpoint = 0; INSERT INTO t VALUES ('new');";
    let journal = "BEGIN IMMEDIATE; INSERT INTO t VALUES ('new');";
    let cases = ['a', 'b', 'c', 'd'].map(|case| [(case, false), (case, true)]);
    for_each(cases.as_flattened(), 16, |place, (case, has_failed)| {
        let place = place.closed(if case == 'd' { ROLLBACK_SEED } else { WAL_SEED });
        let before = place.db_stamp();
        let mut writer = None;
        let result = place.rows_while(|_| {
            match case {
                'a' => writer = Some(place.writer(insert)),
                'b' => place.writer(insert).kill(),
                'c' => place.writer(insert).close(),
                _ => {
                    writer = Some(place.writer(journal));
                    assert!(place.path("-journal").exists());
                }
            }
            if has_failed { Err(UNREADABLE) } else { Ok(()) }
        });
        assert_eq!(result, Err(CHANGED), "{case} {has_failed}");
        assert_eq!(place.db_stamp() == before, case != 'c', "{case}");
    });
}

#[test]
fn a_second_process_stays_locked_out_while_we_read() {
    let cases = [(false, false), (false, true), (true, false), (true, true)];
    for_each(&cases, 8, |place, (has_second_look, closes)| {
        let mut writer = place.writer(WAL_SEED);
        let wal = || fs::metadata(place.path("-wal")).map(|meta| meta.len()).ok();
        let before = wal();
        let result = place.rows_while(|sql| {
            if has_second_look {
                assert_eq!(place.rows().expect("second look"), WAL_ROWS);
            }
            if closes {
                writer.close();
            } else {
                // To leave WAL, SQLite needs the database for itself.
                let reply = writer.ask("PRAGMA busy_timeout = 0; PRAGMA journal_mode = DELETE;");
                assert_eq!(reply, "@failed: database is locked");
            }
            assert!(before.is_some_and(|size| size > 0));
            assert_eq!(wal(), before, "the -wal we read from is still there");
            assert_eq!(rows(sql)?, WAL_ROWS);
            Ok(())
        });
        assert_eq!(result.expect("rows"), WAL_ROWS);
    });
}

#[cfg(unix)]
#[test]
fn side_file_without_permission_is_refused() {
    use std::os::unix::fs::PermissionsExt;

    for_each(&["-wal", "-shm"], 4, |place, end| {
        place.writer(WAL_SEED).kill();
        let side = place.path(end);
        fs::set_permissions(&side, fs::Permissions::from_mode(0o000)).expect("mode");
        assert!(fs::read(&side).is_err(), "this test needs an ordinary user");
        assert_eq!(place.rows(), Err(START_T3), "{end}");
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_side_that_is_no_regular_file_is_refused_before_sqlite_opens_one() {
    let cases = SIDES.map(|end| ["link", "folder", "pipe"].map(|kind| (end, kind)));
    for_each(cases.as_flattened(), 18, |place, (end, kind)| {
        let place = place.closed(WAL_SEED);
        let side = place.path(end);
        match kind {
            "link" => std::os::unix::fs::symlink(place.path(""), side).expect("link"),
            "folder" => fs::create_dir(side).expect("folder"),
            _ => crate::tests::make_pipe(&side),
        }
        hooks::take_opened();
        assert_eq!(place.rows(), Err(START_T3), "{end} {kind}");
        assert_eq!(hooks::take_opened(), 0);
    });
}

#[test]
fn a_missing_database_is_none_and_nothing_is_opened_or_made() {
    for_each(&[()], 2, |place, ()| {
        hooks::take_opened();
        let read = with_read(&place.dir(), place.name, |_| Ok(()));
        assert_eq!(read, Ok(None));
        assert_eq!((hooks::take_opened(), place.bytes().len()), (0, 0));
    });
}

#[test]
fn a_drive_without_locks_has_its_own_sentence() {
    let error = ffi::Error::new(ffi::SQLITE_IOERR_LOCK);
    let sentence = sql_error(rusqlite::Error::SqliteFailure(error, None)).reason();
    assert_eq!(
        sentence,
        "T3's data is on a drive that Akort can't read safely"
    );
}

/// Reads while `act` happens just before SQLite opens the files; all names and bytes must stay as `act` left them.
fn assert_changed_and_kept(place: Place, act: impl FnOnce(&Place) + 'static) {
    let place = Rc::new(place);
    let left = Rc::new(OnceCell::new());
    let (at, result) = (Rc::clone(&place), Rc::clone(&left));
    hooks::take_opened();
    hooks::on_before_open(move || {
        act(&at);
        result.set(at.bytes()).expect("once");
    });
    assert_eq!(place.rows(), Err(CHANGED));
    assert_eq!(hooks::take_opened(), 1, "no second attempt");
    let (mut after, left) = (place.bytes(), left.get().expect("left"));
    let shm = format!("{}-shm", place.name);
    // The one exception on Windows, where SQLite itself may make an empty `-shm`.
    if cfg!(windows) && !left.contains_key(&shm) && after.get(&shm) == Some(&Some(Vec::new())) {
        after.remove(&shm);
    }
    assert_eq!(&after, left);
}

#[test]
fn closed_between_look_and_open_is_source_changed_without_second_open() {
    for_each(&[()], 2, |place, ()| {
        let writer = place.writer(WAL_SEED);
        assert_changed_and_kept(place, |place| {
            writer.close();
            assert_eq!(place.bytes().len(), 1, "T3 left only its database");
        });
    });
}

/// Windows lets nobody rename a file that SQLite has open.
#[cfg(unix)]
#[test]
fn a_database_exchanged_for_an_empty_file_keeps_its_wal() {
    for_each(&[()], 2, |place, ()| {
        place.writer(WAL_SEED).kill();
        assert_changed_and_kept(place, |place| {
            let empty = place.path(".empty");
            fs::write(&empty, "").expect("write");
            fs::rename(empty, place.path("")).expect("exchange");
            let wal = fs::metadata(place.path("-wal")).expect("wal");
            assert!(wal.len() > 0);
        });
    });
}

/// SQLite opens `-shm` past the layer, so `readonly_shm=1` alone keeps it.
#[test]
fn an_shm_that_went_before_sqlite_opened_it_is_not_made_again() {
    for_each(&[()], 2, |place, ()| {
        place.writer(WAL_SEED).kill();
        assert_changed_and_kept(place, |place| {
            fs::remove_file(place.path("-shm")).expect("remove");
        });
    });
}

#[test]
fn normal_read_survives_writer_commits_and_checkpoints() {
    for_each(&[()], 2, |place, ()| {
        let mut writer = place.writer(WAL_SEED);
        let result = place.rows_while(|sql| {
            for _ in 0..2 {
                writer.run("INSERT INTO t VALUES ('new'); PRAGMA wal_checkpoint(PASSIVE);");
                assert_eq!(rows(sql)?, WAL_ROWS);
            }
            Ok(())
        });
        assert_eq!(result.expect("rows"), WAL_ROWS);
        assert_eq!(place.rows().expect("rows").len(), 4, "the writer did write");
    });
}

/// Windows lets nobody rename a file that SQLite has open.
#[cfg(unix)]
#[test]
fn normal_read_rejects_replaced_database_file() {
    for_each(&[false, true], 4, |place, has_failed| {
        let _writer = place.writer(WAL_SEED);
        let other = place.path(".other");
        fs::copy(place.path(""), &other).expect("copy");
        let time = fs::metadata(place.path("")).and_then(|meta| meta.modified());
        let file = fs::File::options().write(true).open(&other).expect("open");
        file.set_modified(time.expect("time")).expect("time");
        let before = place.db_stamp().expect("stamp");
        let result = place.rows_while(|_| {
            fs::rename(&other, place.path("")).expect("replace");
            if has_failed { Err(UNREADABLE) } else { Ok(()) }
        });
        assert_eq!(result, Err(CHANGED));
        let after = place.db_stamp().expect("stamp");
        assert_eq!((after.size, after.modified), (before.size, before.modified));
    });
}

/// The open folder moves away and another one takes its name before SQLite opens the path.
#[cfg(unix)]
#[test]
fn a_folder_that_was_exchanged_before_sqlite_opened_it_gives_no_rows() {
    let cases = [
        ("copy", CHANGED),
        ("same file", CHANGED),
        ("link", UNREADABLE),
    ];
    for_each(&cases, 6, |place, (case, expected)| {
        let place = place.closed(WAL_SEED);
        let (root, name) = (place.root.clone(), place.name);
        let moved = root.with_extension("moved");
        hooks::on_before_open(move || {
            fs::rename(&root, &moved).expect("move");
            if case == "link" {
                return std::os::unix::fs::symlink(&moved, &root).expect("link");
            }
            fs::create_dir(&root).expect("folder");
            let (from, to) = (moved.join(name), root.join(name));
            match case {
                "copy" => fs::copy(from, to).map(drop).expect("copy"),
                _ => fs::hard_link(from, to).expect("hard link"),
            }
        });
        assert_eq!(place.rows(), Err(expected), "{case}");
    });
}

#[cfg(unix)]
#[test]
fn a_source_behind_a_link_is_read() {
    for_each(&[()], 2, |place, ()| {
        let place = place.closed(WAL_SEED);
        let link = place.root.with_extension("link");
        std::os::unix::fs::symlink(place.root.parent().expect("parent"), &link).expect("link");
        let root = link.join(place.root.file_name().expect("name"));
        let place = Place { root, ..place };
        assert_eq!(place.rows().expect("rows"), WAL_ROWS);
    });
}

#[test]
fn a_path_is_written_so_that_sqlite_reads_it_back() {
    let cases = [
        (
            "/home/a b/100%?#/db",
            false,
            "file:///home/a b/100%25%3F%23/db?immutable=1",
        ),
        (r"/a\b/db", false, r"file:///a\b/db?immutable=1"),
        (
            r"\\?\C:\Users\ü#\db",
            true,
            "file:///C:/Users/ü%23/db?immutable=1",
        ),
        (
            r"\\?\UNC\server\share\db",
            true,
            "file:////server/share/db?immutable=1",
        ),
    ];
    for (path, is_windows, expected) in cases {
        assert_eq!(uri(path, Way::Immutable, is_windows), expected);
    }
    assert_eq!(uri("/db", Way::Locked, false), "file:///db?readonly_shm=1");
    println!("variants: {}", cases.len());
    assert_eq!(cases.len(), 4);
}
