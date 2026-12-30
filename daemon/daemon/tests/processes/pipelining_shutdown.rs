#![cfg(target_os = "linux")]

//! A stopping akortd keeps its state directory locked until git is done moving a lane's worktree.

use crate::common;

use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use akort_daemon::daemon::UNIX_SOCKET_FILE;
use akort_daemon::error::{DaemonError, Rejection, issue};
use akort_daemon::storage::{DATABASE_FILE, Tx};
use akort_daemon::{AkortDaemon, DaemonConfig, v1};
use rustix::process::{Pid, Signal, kill_process};

const MISSION: &str = "mission-stop";
const P: &str = "lane-p";
const N: &str = "lane-n";
/// Only ever elapses when the test is about to fail.
const LIMIT: Duration = Duration::from_secs(60);
/// How long the lock is watched while git is held, once the stopping akortd has only the move left to wait for.
const WATCH: Duration = Duration::from_secs(1);

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("spawn git");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git {args:?}: {stderr}");
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    stdout.trim().to_owned()
}

fn commit(dir: &Path, name: &str, text: &str) -> String {
    fs::write(dir.join(name), text).expect("write");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", name]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A `git` that announces a fast-forward and holds it until `release` exists or the test directory is gone.
fn holding_git(dir: &Path) -> PathBuf {
    let bin = dir.join("bin");
    fs::create_dir(&bin).expect("bin");
    let path = std::env::var_os("PATH").expect("PATH");
    let real = std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|git| git.is_file())
        .expect("git on PATH");
    let script = format!(
        "#!/bin/sh\nPATH=/usr/bin:/bin\ncase \" $* \" in *\" --ff-only \"*)\n  : >'{held}'\n  while [ -e '{held}' ] && [ ! -e '{release}' ]; do sleep 0.02; done ;;\nesac\nexec '{real}' \"$@\"\n",
        held = dir.join("held").display(),
        release = dir.join("release").display(),
        real = real.display(),
    );
    let wrapper = bin.join("git");
    common::write_program(&wrapper, script);
    bin
}

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        // A Unix socket path must stay under 108 bytes, which a long TMPDIR leaves no room for.
        let temp = std::env::temp_dir();
        let short = temp.as_os_str().len() <= 40;
        let base = if short { temp } else { "/tmp".into() };
        let path = base.join(format!("akortd-stop-{}", uuid::Uuid::now_v7().simple()));
        fs::create_dir(&path).expect("test dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Lane {
    dir: TestDir,
    tree: PathBuf,
    c1: String,
    c2: String,
    f1: String,
}

impl Lane {
    fn new() -> Self {
        let dir = TestDir::new();
        let main = dir.path().join("repo");
        fs::create_dir(&main).expect("repo");
        git(&main, &["init", "-q", "-b", "main"]);
        commit(&main, "base.txt", "base\n");
        git(&main, &["switch", "-q", "-c", "p"]);
        let c1 = commit(&main, "p.txt", "p\n");
        let tree = dir.path().join("lane");
        let shown = tree.to_str().expect("utf8");
        git(&main, &["worktree", "add", "-q", "-b", "n", shown, &c1]);
        let c2 = commit(&tree, "n.txt", "n\n");
        let f1 = commit(&main, "p.txt", "final\n");
        Self {
            dir,
            tree,
            c1,
            c2,
            f1,
        }
    }

    fn state_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    /// `N` launched on C1, `P` finished at F1, and the reconcile that merges them queued.
    async fn seed(&self) {
        let daemon = AkortDaemon::open(DaemonConfig::new(self.state_dir())).expect("open daemon");
        let root = self.dir.path().join("repo").display().to_string();
        let seeded = daemon.host(move |tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                project_id: "project".into(),
                ..Default::default()
            });
            let bind = "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at)
                        VALUES ('project', ?1, 'now')";
            sql(tx, bind, &[&root])
        });
        seeded.await.expect("host").expect("mission");
        for (id, worktree) in [(P, None), (N, Some(&self.tree))] {
            let node = v1::PlanNode {
                id: id.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                worktree_ref: worktree.map(|path| v1::Ref {
                    kind: "worktree".into(),
                    id: path.display().to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let added = daemon.plan_add_node(MISSION, "repo", node).await;
            added.expect("node");
        }
        let (c1, c2, f1) = (self.c1.clone(), self.c2.clone(), self.f1.clone());
        let owed = daemon.host(move |tx| {
            let row = "INSERT INTO node_upstreams
                (dependent_id, prerequisite_id, disposition, base_sha, consumed_contracts,
                 final_sha, proven_upstream_sha, proven_tip, state)
                VALUES (?1, ?2, 'speculative', ?3, '{}', ?4, ?3, ?5, 'none')";
            sql(tx, row, &[N, P, &c1, &f1, &c2])?;
            let target = ("plan_nodes", N);
            tx.enqueue("reconcile:stop", "plan_reconcile", target, b"{}".to_vec());
            Ok(())
        });
        owed.await.expect("host").expect("upstream");
        daemon.shutdown();
    }

    fn tip(&self) -> String {
        git(&self.tree, &["rev-parse", "HEAD"])
    }

    fn lock_is_free(&self) -> bool {
        let lock = File::open(self.state_dir().join("akortd.lock")).expect("lock file");
        lock.try_lock().is_ok()
    }

    /// `(open moves, dep state)` as a successor would find them.
    fn ledger(&self) -> (i64, String) {
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY;
        let path = self.state_dir().join(DATABASE_FILE);
        let conn = rusqlite::Connection::open_with_flags(path, flags).expect("ledger");
        let read = "SELECT (SELECT COUNT(*) FROM node_reconcile_moves), state
                    FROM node_upstreams WHERE dependent_id = ?1";
        conn.query_row(read, [N], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("row")
    }
}

fn sql(tx: &Tx, statement: &str, values: &[&str]) -> Result<(), Rejection> {
    let done = tx
        .sql()
        .execute(statement, rusqlite::params_from_iter(values));
    done.map(drop).map_err(|error| {
        eprintln!("{}", DaemonError::from(error));
        issue(v1::IssueCode::Unsupported)
    })
}

struct Akortd {
    child: Child,
    log: PathBuf,
}

impl Akortd {
    fn start(lane: &Lane, bin: &Path) -> Self {
        let log = lane.dir.path().join("akortd.log");
        let stderr = File::create(&log).expect("log");
        let mut path = std::ffi::OsString::from(bin);
        path.push(":");
        path.push(std::env::var_os("PATH").expect("PATH"));
        let child = Command::new(env!("CARGO_BIN_EXE_akortd"))
            .env_remove("AKORT_COORD_URL")
            .env("RUST_LOG", "info")
            .env("PATH", path)
            .arg("--state-dir")
            .arg(lane.state_dir())
            .args(["--update-check-interval-secs", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .expect("spawn akortd");
        Self { child, log }
    }

    fn logged(&self) -> String {
        let mut text = String::new();
        let _ = File::open(&self.log).and_then(|mut log| log.read_to_string(&mut text));
        text
    }

    fn wait_until(&mut self, what: &str, mut holds: impl FnMut(&mut Child) -> bool) {
        let deadline = Instant::now() + LIMIT;
        while !holds(&mut self.child) {
            let late = Instant::now() >= deadline;
            assert!(!late, "{what} within {LIMIT:?}\n{}", self.logged());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn exited(&mut self) -> bool {
        self.child.try_wait().expect("poll akortd").is_some()
    }
}

impl Drop for Akortd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn the_state_lock_outlives_a_worktree_move() {
    let lane = Lane::new();
    lane.seed().await;
    let bin = holding_git(lane.dir.path());
    let mut akortd = Akortd::start(&lane, &bin);
    let (held, release) = (
        lane.dir.path().join("held"),
        lane.dir.path().join("release"),
    );
    akortd.wait_until("git was asked to move the lane", |_| held.exists());
    assert_eq!(lane.tip(), lane.c2);
    let socket = lane.state_dir().join(UNIX_SOCKET_FILE);
    akortd.wait_until("akortd served", |_| socket.exists());

    let pid = i32::try_from(akortd.child.id())
        .ok()
        .and_then(Pid::from_raw);
    kill_process(pid.expect("pid"), Signal::TERM).expect("SIGTERM");
    // The socket goes after the servers drained, right before akortd waits for the move.
    let stopping = Instant::now();
    let mut drained: Option<Instant> = None;
    while drained.is_none_or(|at| at.elapsed() < WATCH) {
        if drained.is_none() && !socket.exists() {
            drained = Some(Instant::now());
        }
        let late = drained.is_none() && stopping.elapsed() >= LIMIT;
        assert!(!late, "akortd kept serving\n{}", akortd.logged());
        let free = lane.lock_is_free();
        assert!(
            !free,
            "a successor could start mid-move\n{}",
            akortd.logged()
        );
        assert!(
            !akortd.exited(),
            "akortd left git behind\n{}",
            akortd.logged()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(lane.tip(), lane.c2, "git is still held");

    fs::write(&release, "").expect("release git");
    akortd.wait_until("akortd stopped", |child| {
        child.try_wait().expect("poll akortd").is_some()
    });
    let merged = lane.tip();
    assert_ne!(merged, lane.c2, "{}", akortd.logged());
    let parents = git(&lane.tree, &["rev-parse", "HEAD^1", "HEAD^2"]);
    assert_eq!(parents, format!("{}\n{}", lane.c2, lane.f1));
    assert!(lane.lock_is_free());
    let settled = (0, "reconciled".to_owned());
    assert_eq!(lane.ledger(), settled, "the writer outlived the move too");
}
