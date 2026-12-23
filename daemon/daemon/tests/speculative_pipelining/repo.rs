//! Real git on real worktrees.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use crate::common::TestDir;
use crate::support::World;

/// Runs git under a wall-clock limit, away from the user's configuration.
pub fn try_git(dir: &Path, args: &[&str]) -> Output {
    Command::new("timeout")
        .args(["60", "git", "-C"])
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_EDITOR", "true")
        .output()
        .expect("spawn git")
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = try_git(dir, args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git {args:?}: {stderr}");
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    stdout.trim().to_owned()
}

pub fn write(dir: &Path, path: &str, body: impl AsRef<[u8]>) {
    let path = dir.join(path);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    std::fs::write(path, body).expect("write");
}

pub fn read(dir: &Path, path: &str) -> String {
    std::fs::read_to_string(dir.join(path)).expect("read")
}

pub fn shown(path: &Path) -> &str {
    path.to_str().expect("utf8 path")
}

/// HEAD, the index and every file of a lane's worktree, byte for byte.
#[derive(Debug, PartialEq, Eq)]
pub struct Checkout {
    head: String,
    tip: String,
    index: Vec<u8>,
    files: BTreeMap<PathBuf, Vec<u8>>,
}

impl Checkout {
    pub fn of(world: &World, id: &str) -> Self {
        let tree = world.tree(id);
        let git_dir = PathBuf::from(world.git(id, &["rev-parse", "--absolute-git-dir"]));
        let mut files = BTreeMap::new();
        let mut pending = vec![tree];
        while let Some(dir) = pending.pop() {
            for entry in std::fs::read_dir(dir).expect("read dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    let body = std::fs::read(&path).expect("read");
                    files.insert(path, body);
                }
            }
        }
        Self {
            head: std::fs::read_to_string(git_dir.join("HEAD")).expect("HEAD"),
            tip: world.tip(id),
            index: std::fs::read(git_dir.join("index")).expect("index"),
            files,
        }
    }

    #[track_caller]
    pub fn assert_unchanged(&self, world: &World, id: &str) {
        assert_eq!(&Self::of(world, id), self, "{id} was touched");
    }
}

/// Every git run of this process, one line each, logged by a wrapper that is first on its PATH.
pub struct CountedGit(PathBuf);

const GIT_LOG: &str = "AKORT_TEST_GIT_LOG";
/// Bounds the process of a counted test.
const COUNTED_LIMIT: Duration = Duration::from_secs(240);

impl CountedGit {
    /// `Some` in the process that counts; else runs `test` there, to its end, and returns `None`.
    pub fn here(test: &str) -> Option<Self> {
        if let Some(log) = std::env::var_os(GIT_LOG) {
            return Some(Self(log.into()));
        }
        let dir = TestDir::new("counted-git");
        let path = std::env::var_os("PATH").expect("PATH");
        let real = std::env::split_paths(&path)
            .map(|dir| dir.join("git"))
            .find(|git| git.is_file())
            .expect("git on PATH");
        let log = dir.path().join("git.log");
        let wrapper = dir.path().join("git");
        let (logged, real) = (log.display(), real.display());
        let script = format!("#!/bin/sh\necho \"$*\" >>'{logged}'\nexec '{real}' \"$@\"\n");
        std::fs::write(&wrapper, script).expect("wrapper");
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&wrapper, mode).expect("chmod");
        let dirs = [dir.path().to_owned()];
        let path = std::env::join_paths(dirs.into_iter().chain(std::env::split_paths(&path)));
        let mut child = Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", test, "--nocapture"])
            .env("PATH", path.expect("PATH"))
            .env(GIT_LOG, &log)
            .spawn()
            .expect("counted test");
        let until = Instant::now() + COUNTED_LIMIT;
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll") {
                break status;
            }
            if Instant::now() > until {
                let _ = child.kill();
                let _ = child.wait();
                panic!("{test} did not end");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "{test}: {status}");
        assert!(log.exists(), "{test} never ran");
        None
    }

    pub fn runs(&self) -> Vec<String> {
        let log = std::fs::read_to_string(&self.0).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }
}
