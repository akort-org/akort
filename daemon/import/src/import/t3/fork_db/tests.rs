// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::PathBuf;

use akort_daemon_kernel::test_support::TempDir;

use super::super::sqlite::hooks::on_before_copy;
use super::super::tests::logs::logged;
use super::*;
use crate::import::snapshots::MAX_SNAPSHOT_DB_BYTES;
use crate::import::test_support::UMCODE_FORK_SQL;

const FULL: ForkShape = ForkShape {
    member_links: true,
    roles: true,
    todos: true,
    plans: true,
    node_last_thread_id: true,
    node_attested_sha: true,
    node_compacted_into: true,
};

struct Source {
    root: PathBuf,
    state: TempDir,
    _src: TempDir,
}

impl Source {
    fn new(name: &str) -> Self {
        let src = TempDir::new(&format!("fork-{name}-src"));
        Self {
            root: fs::canonicalize(&src.0).unwrap(),
            state: TempDir::new(&format!("fork-{name}-state")),
            _src: src,
        }
    }

    fn seeded(name: &str, extra: &str) -> Self {
        let source = Self::new(name);
        fs::create_dir(source.dir()).unwrap();
        seed(&source.db(), &format!("{UMCODE_FORK_SQL}{extra}"));
        source
    }

    fn dir(&self) -> PathBuf {
        self.root.join(FORK_DIR)
    }

    fn db(&self) -> PathBuf {
        self.dir().join(FORK_DB)
    }

    fn wal(&self) -> PathBuf {
        self.dir().join("orchestration.sqlite-wal")
    }

    /// The result, and everything it logged; proves that no file was left or added anywhere.
    fn open(&self) -> (Result<ForkDb, Rejection>, String) {
        let before = names(&self.dir());
        let main = Dir::open(&self.root).unwrap();
        let (result, log) = logged(|| open_fork(&main, &self.state.0));
        assert_eq!(names(&self.dir()), before, "the source directory changed");
        if !matches!(result, Ok(ForkDb::Ready(_))) {
            assert!(names(&self.state.0).is_empty(), "a private copy was left");
        }
        assert!(!log.contains(self.root.to_str().unwrap()), "{log}");
        (result, log)
    }

    fn ready(&self) -> (Box<OpenedFork>, String) {
        match self.open() {
            (Ok(ForkDb::Ready(fork)), log) => (fork, log),
            (_, log) => panic!("not ready: {log}"),
        }
    }

    fn assert_unreadable(&self, fault: &str) {
        let (result, log) = self.open();
        assert!(matches!(result, Ok(ForkDb::Unreadable)), "{log}");
        assert!(log.contains("WARN"), "{log}");
        assert!(log.contains("umcode_fork_unreadable"), "{log}");
        assert!(log.contains(fault), "{fault} not in {log}");
    }

    fn assert_absent(&self) {
        let (result, log) = self.open();
        assert!(matches!(result, Ok(ForkDb::Absent)), "{log}");
        assert_eq!(log, "");
    }
}

fn seed(path: &Path, sql: &str) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(&format!("PRAGMA synchronous = OFF; {sql}"))
        .unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn grow(path: &Path, bytes: u64) {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .unwrap();
    file.set_len(bytes).unwrap();
}

/// The one outcome of a WAL over the limit, for both databases and both ways to hit it.
pub(in crate::import::t3) fn assert_wal_too_large(rejection: &Rejection, log: &str, db: &str) {
    assert_eq!(rejection.code(), Some(IssueCode::Unsupported));
    assert_eq!(
        rejection.issue().provider.as_ref().unwrap().reason_code,
        "Umcode closed without saving its database. Start Umcode once, quit it, then import again."
    );
    let warnings: Vec<&str> = log.lines().collect();
    assert_eq!(warnings.len(), 1, "{log}");
    assert!(warnings[0].contains("WARN"), "{log}");
    assert!(
        warnings[0].contains("reason=\"umcode_wal_too_large\""),
        "{log}"
    );
    assert!(warnings[0].contains(&format!("db=\"{db}\"")), "{log}");
    let field = |name: &str| -> u64 {
        let (_, rest) = log.split_once(&format!(" {name}=")).unwrap();
        rest.split_whitespace().next().unwrap().parse().unwrap()
    };
    assert_eq!(field("limit_bytes"), MAX_SNAPSHOT_DB_BYTES);
    assert!(field("db_bytes") + field("wal_bytes") > MAX_SNAPSHOT_DB_BYTES);
}

#[test]
fn an_absent_directory_or_file_is_silent() {
    let source = Source::new("absent");
    source.assert_absent();
    fs::create_dir(source.dir()).unwrap();
    source.assert_absent();
}

#[test]
fn a_complete_database_opens_read_only_with_its_full_shape() {
    let source = Source::seeded("full", "");
    let (fork, log) = source.ready();
    assert_eq!(fork.shape, FULL);
    assert_eq!(log, "");
    fork.sqlite.verify_unchanged().unwrap();
    let write = fork.sqlite.conn.execute("DELETE FROM fork_orch_roles", []);
    assert!(write.is_err(), "the connection must refuse writes");
}

#[test]
fn a_newer_version_with_a_complete_shape_is_read_with_a_warning() {
    let source = Source::seeded("newer", "PRAGMA user_version = 26;");
    let (fork, log) = source.ready();
    assert_eq!(fork.shape, FULL);
    assert!(log.contains("umcode_fork_newer"), "{log}");
    assert!(log.contains("user_version=26"), "{log}");
}

#[test]
fn older_versions_report_what_they_lack() {
    let drop_plans = "DROP TABLE fork_orch_plan_findings; DROP TABLE fork_orch_plan_decisions;
         DROP TABLE fork_orch_plan_edges; DROP TABLE fork_orch_plan_stamps;
         DROP TABLE fork_orch_plan_nodes; DROP TABLE fork_orch_plans;";
    let no_plans = ForkShape {
        plans: false,
        node_last_thread_id: false,
        node_attested_sha: false,
        node_compacted_into: false,
        ..FULL
    };
    let members_only =
        format!("{drop_plans} DROP TABLE fork_orch_todos; DROP TABLE fork_orch_roles;");
    let old_nodes =
        "DROP TABLE fork_orch_plan_nodes; CREATE TABLE fork_orch_plan_nodes (plan_id, node_id,
         title, kind, status, thread_id, verified_head_sha, sort_key);";
    let cases = [
        (drop_plans, no_plans),
        (
            &members_only,
            ForkShape {
                member_links: true,
                ..ForkShape::default()
            },
        ),
        (
            "DROP TABLE fork_orch_members;
             CREATE TABLE fork_orch_members (thread_id, role_slug, reservation_id);",
            ForkShape {
                member_links: false,
                ..FULL
            },
        ),
        (
            old_nodes,
            ForkShape {
                plans: true,
                ..ForkShape {
                    roles: true,
                    todos: true,
                    ..no_plans
                }
            },
        ),
    ];
    for (index, (sql, expected)) in cases.into_iter().enumerate() {
        let source = Source::seeded(
            &format!("old-{index}"),
            &format!("PRAGMA foreign_keys = OFF; {sql}"),
        );
        let (fork, log) = source.ready();
        assert_eq!(fork.shape, expected, "case {index}");
        assert_eq!(log, "");
    }
}

#[test]
fn a_missing_required_table_or_column_is_unreadable() {
    let cases = [
        (
            "ALTER TABLE fork_orch_todos RENAME COLUMN why TO y;",
            "MissingColumn(\"fork_orch_todos\", \"why\")",
        ),
        (
            "ALTER TABLE fork_orch_plans RENAME COLUMN title TO t;",
            "MissingColumn(\"fork_orch_plans\", \"title\")",
        ),
        (
            "DROP TABLE fork_orch_plan_edges;",
            "MissingTable(\"fork_orch_plan_edges\")",
        ),
        (
            "DROP TABLE fork_orch_reservations;",
            "MissingTable(\"fork_orch_reservations\")",
        ),
        (
            "DROP TABLE fork_orch_members; DROP TABLE fork_orch_reservations;",
            "MissingTable(\"fork_orch_members\")",
        ),
    ];
    for (index, (sql, fault)) in cases.into_iter().enumerate() {
        Source::seeded(&format!("bad-{index}"), sql).assert_unreadable(fault);
    }
}

#[test]
fn garbage_and_wrong_types_are_unreadable() {
    let source = Source::new("types");
    fs::write(source.dir(), "a file").unwrap();
    source.assert_unreadable("Open(");
    fs::remove_file(source.dir()).unwrap();
    fs::create_dir_all(source.db()).unwrap();
    source.assert_unreadable("Open(");
    fs::remove_dir(source.db()).unwrap();
    for bytes in [Vec::new(), vec![b'x'; 4096]] {
        fs::write(source.db(), bytes).unwrap();
        source.assert_unreadable("Open(");
    }

    let source = Source::seeded("corrupt", "");
    let mut bytes = fs::read(source.db()).unwrap();
    bytes[100..4096].fill(0xff);
    fs::write(source.db(), bytes).unwrap();
    source.assert_unreadable("Open(");
}

#[cfg(unix)]
#[test]
fn symlinks_at_every_level_are_unreadable() {
    use std::os::unix::fs::symlink;

    let real = Source::seeded("link-real", "");
    let source = Source::new("link");
    symlink(real.dir(), source.dir()).unwrap();
    source.assert_unreadable("Open(");
    fs::remove_file(source.dir()).unwrap();

    fs::create_dir(source.dir()).unwrap();
    symlink(real.db(), source.db()).unwrap();
    source.assert_unreadable("Open(");
    fs::remove_file(source.db()).unwrap();
    symlink(source.root.join("nowhere"), source.db()).unwrap();
    source.assert_unreadable("Open(");
    fs::remove_file(source.db()).unwrap();

    seed(
        &source.db(),
        &format!("PRAGMA journal_mode = WAL; {UMCODE_FORK_SQL}"),
    );
    symlink(real.db(), source.wal()).unwrap();
    source.assert_unreadable("Open(");
}

#[cfg(unix)]
#[test]
fn a_database_swapped_before_sqlite_opens_it_is_unreadable() {
    let other = Source::seeded("swap-other", "");
    let source = Source::seeded("swap", "");
    let (from, to) = (other.db(), source.db());
    crate::import::source::hooks::on_before_open(move || fs::rename(&from, &to).unwrap());
    source.assert_unreadable("Open(");
}

#[test]
fn a_crashed_wal_is_read_from_a_private_copy() {
    let source = Source::new("crash");
    let live = Source::new("crash-live");
    fs::create_dir(source.dir()).unwrap();
    fs::create_dir(live.dir()).unwrap();
    let writer = Connection::open(live.db()).unwrap();
    writer
        .execute_batch(&format!(
            "PRAGMA synchronous = OFF; PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; {UMCODE_FORK_SQL}"
        ))
        .unwrap();
    fs::copy(live.db(), source.db()).unwrap();
    fs::copy(live.wal(), source.wal()).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let state = source.state.0.clone();
        on_before_copy(move || {
            let copy = state.join(&names(&state)[0]);
            let mode = fs::metadata(copy).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        });
    }
    let (fork, log) = source.ready();
    assert_eq!(fork.shape, FULL);
    assert_eq!(log, "");
    assert_eq!(names(&source.state.0).len(), 1);
    drop(fork);
    assert!(names(&source.state.0).is_empty());

    let main = Dir::open(&source.root).unwrap();
    let missing_state = source.state.0.join("missing");
    let (result, log) = logged(|| open_fork(&main, &missing_state));
    assert!(matches!(result, Ok(ForkDb::Unreadable)));
    assert!(log.contains("umcode_fork_unreadable"), "{log}");
}

#[test]
fn the_wal_limit_rejects_through_the_size_check_and_the_copy() {
    let source = Source::new("wal-limit");
    fs::create_dir(source.dir()).unwrap();
    let wal_mode = format!("PRAGMA journal_mode = WAL; {UMCODE_FORK_SQL}");
    let check = |case: &str| {
        let (result, log) = source.open();
        let rejection = result.err().unwrap_or_else(|| panic!("{case}: {log}"));
        assert_wal_too_large(&rejection, &log, "fork");
    };
    for grows in [source.wal(), source.db()] {
        let _ = fs::remove_file(source.db());
        let _ = fs::remove_file(source.wal());
        seed(&source.db(), &wal_mode);
        grow(&source.wal(), 4096);
        on_before_copy(move || grow(&grows, MAX_SNAPSHOT_DB_BYTES + 1));
        check("copy overflow");
        check("size check");
    }
}

#[test]
fn the_probe_and_every_later_read_share_one_snapshot() {
    let source = Source::seeded("migrated", "PRAGMA journal_mode = WAL;");
    let writer = Connection::open(source.db()).unwrap();
    writer.execute_batch("PRAGMA user_version = 25;").unwrap();
    let (fork, _) = source.ready();
    assert!(fork.shape.roles);
    writer
        .execute_batch("ALTER TABLE fork_orch_roles RENAME TO moved;")
        .unwrap();
    assert!(has_tables(&fork.sqlite.conn, &ROLE_TABLES).unwrap());
    drop(fork);
    let (fork, _) = source.ready();
    assert!(!fork.shape.roles);
}

#[test]
fn a_crashed_wal_with_a_blank_shm_is_read_in_place_without_a_write() {
    let source = Source::new("blank-shm");
    let live = Source::new("blank-shm-live");
    fs::create_dir(source.dir()).unwrap();
    fs::create_dir(live.dir()).unwrap();
    let writer = Connection::open(live.db()).unwrap();
    writer
        .execute_batch(&format!(
            "PRAGMA synchronous = OFF; PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; {UMCODE_FORK_SQL}"
        ))
        .unwrap();
    fs::copy(live.db(), source.db()).unwrap();
    fs::copy(live.wal(), source.wal()).unwrap();
    fs::write(source.dir().join("orchestration.sqlite-shm"), [0; 32768]).unwrap();
    let files = || -> Vec<_> {
        let paths = names(&source.dir())
            .into_iter()
            .map(|name| source.dir().join(name));
        paths
            .map(|path| {
                (
                    fs::read(&path).unwrap(),
                    fs::metadata(&path).unwrap().modified().unwrap(),
                )
            })
            .collect()
    };
    let before = files();
    let (fork, log) = source.ready();
    assert_eq!((fork.shape, log.as_str()), (FULL, ""));
    assert!(names(&source.state.0).is_empty());
    drop(fork);
    assert!(before == files(), "the source was written");
}
