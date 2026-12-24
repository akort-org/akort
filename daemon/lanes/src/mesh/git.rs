//! S6 `ContainedGit` (B1): git in an Akort-owned private repo, run through B0, with limits before any object work.
//!
//! Every invocation is one bwrap launch with exactly one writable path (`rw_dir`), `env_clear` plus the 08
//! allowlist, and the full `-c` override set. An owned `GIT_DIR` is re-sealed before each run, because a lane
//! agent can write into a slot's `slot.git` between commands.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;

use super::lane_process::{self, LaneLauncher, Launched, ProcLedger, RunCgroup, RunLimits};
use super::{BootClock, ProcIdentity};
use crate::Io;
use crate::containment::{ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir};
use crate::error::DaemonError;

const SANDBOX_AGENT: &str = "akort-git";
const ENV_ALLOWLIST: [&str; 4] = ["PATH", "LANG", "LC_ALL", "TZ"];
const MAX_CAPTURE_BYTES: usize = 16 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// 08's `-c` set plus the knobs that could spawn helpers; command-line `-c` beats every config file.
pub const CONFIG_OVERRIDES: &[&str] = &[
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "core.sshCommand=false",
    "core.attributesFile=/dev/null",
    "core.pager=cat",
    "core.editor=false",
    "core.askPass=",
    "core.untrackedCache=false",
    "core.useReplaceRefs=false",
    "core.commitGraph=false",
    "credential.helper=",
    "protocol.file.allow=never",
    "protocol.allow=never",
    "submodule.recurse=false",
    "diff.external=",
    "gc.auto=0",
    "maintenance.auto=false",
    "fetch.fsckObjects=true",
    "transfer.fsckObjects=true",
    "safe.bareRepository=explicit",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitLimits {
    pub memory_bytes: u64,
    pub pids: u32,
    pub command_timeout: Duration,
    pub fsize_bytes: u64,
    pub nofile: u64,
}

impl GitLimits {
    pub const MAX_BUNDLE_BYTES: u64 = 512 * 1024 * 1024;
    pub const MAX_OBJECTS: u64 = 1_000_000;
    pub const MAX_EXPANDED_BYTES: u64 = 2 * 1024 * 1024 * 1024;

    fn run_limits(&self) -> RunLimits {
        RunLimits {
            memory_bytes: self.memory_bytes,
            pids: self.pids,
            cpu_millicores: 1000,
            fsize_bytes: Some(self.fsize_bytes),
            nofile: Some(self.nofile),
        }
    }
}

impl Default for GitLimits {
    /// S6: 1 GiB + scratch, 64 pids, 1 core, 600 s, `max_bundle_bytes` + 64 MiB, 256 fds.
    fn default() -> Self {
        Self {
            memory_bytes: 1024 * 1024 * 1024 + 256 * 1024 * 1024,
            pids: 64,
            command_timeout: Duration::from_secs(600),
            fsize_bytes: Self::MAX_BUNDLE_BYTES + 64 * 1024 * 1024,
            nofile: 256,
        }
    }
}

/// Short-lived quarantine and WIP git runs are not persisted (S7 lists the durable holders).
pub struct NoLedger;

impl ProcLedger for NoLedger {
    fn record<'a>(&'a self, _identity: &'a ProcIdentity) -> Io<'a, Result<(), DaemonError>> {
        Box::pin(async { Ok(()) })
    }
}

/// Host-wide launch context. Every sandboxed path must sit outside `state_dir` (containment refuses overlap).
#[derive(Clone)]
pub struct GitSandbox {
    policy: ContainmentPolicy,
    socket_dir: PathBuf,
    launcher: LaneLauncher,
    ledger: Arc<dyn ProcLedger>,
    clock: Arc<dyn BootClock>,
    run_prefix: Option<String>,
}

impl GitSandbox {
    pub fn new(
        policy: ContainmentPolicy,
        state_dir: &Path,
        launcher: LaneLauncher,
        clock: Arc<dyn BootClock>,
    ) -> Result<Self, DaemonError> {
        let socket_dir = ensure_agent_socket_dir(state_dir, SANDBOX_AGENT)
            .map_err(|error| DaemonError::Containment(error.to_string()))?;
        Ok(Self {
            policy,
            socket_dir,
            launcher,
            ledger: Arc::new(NoLedger),
            clock,
            run_prefix: None,
        })
    }

    /// For runs whose `ProcIdentity` must survive a crash (B6 promotion git).
    pub fn with_ledger(mut self, ledger: Arc<dyn ProcLedger>) -> Self {
        self.ledger = ledger;
        self
    }

    /// Names every run's cgroup `run-git-<prefix>-<uuid>`, so `LaneLauncher::reap_prefix(prefix)` finds it after a crash.
    pub fn with_run_prefix(mut self, prefix: &str) -> Self {
        self.run_prefix = Some(prefix.to_owned());
        self
    }
}

/// Where one git invocation reads and writes; an owned `git_dir` is never the user's repo.
#[derive(Clone)]
pub struct ContainedGit {
    sandbox: GitSandbox,
    pub git_dir: PathBuf,
    pub work_tree: Option<PathBuf>,
    pub rw_dir: PathBuf,
    pub ro_dir: PathBuf,
    pub alternates: Vec<PathBuf>,
    pub index_file: Option<PathBuf>,
    pub object_dir: Option<PathBuf>,
    pub extra_ro: Vec<PathBuf>,
    pub limits: GitLimits,
    owned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl GitOutput {
    pub fn success(&self) -> bool {
        self.status == 0
    }

    pub fn ok(self, what: &str) -> Result<Self, DaemonError> {
        if self.success() {
            return Ok(self);
        }
        Err(DaemonError::QuarantineRejected(format!(
            "git {what} exited {}: {}",
            self.status,
            String::from_utf8_lossy(&self.stderr).trim()
        )))
    }
}

impl ContainedGit {
    /// An Akort-owned private repo (`q.git`, `<imp>.git`, mirror, `wip.git`, `slot.git`); `git_dir` lives in `rw_dir`.
    pub fn private(sandbox: &GitSandbox, git_dir: &Path, rw_dir: &Path, ro_dir: &Path) -> Self {
        Self {
            sandbox: sandbox.clone(),
            git_dir: git_dir.to_path_buf(),
            work_tree: None,
            rw_dir: rw_dir.to_path_buf(),
            ro_dir: ro_dir.to_path_buf(),
            alternates: Vec::new(),
            index_file: None,
            object_dir: None,
            extra_ro: Vec::new(),
            limits: GitLimits::default(),
            owned: true,
        }
    }

    /// The sole user-repo exception (B6 final `update-ref`): its config is read but never sealed or rewritten.
    pub fn user_repo(sandbox: &GitSandbox, git_dir: &Path, ro_dir: &Path) -> Self {
        Self {
            owned: false,
            ..Self::private(sandbox, git_dir, git_dir, ro_dir)
        }
    }

    /// Read-only queries in the user's repo (WIP capture's `rev-parse`): its git dir and work tree are bound
    /// read-only and the one writable path is `scratch`. Never sealed: the user's config is the user's own.
    pub fn user_read(sandbox: &GitSandbox, git_dir: &Path, scratch: &Path, ro_dir: &Path) -> Self {
        Self {
            owned: false,
            ..Self::private(sandbox, git_dir, scratch, ro_dir)
        }
    }

    pub fn with_work_tree(mut self, work_tree: &Path) -> Self {
        self.work_tree = Some(work_tree.to_path_buf());
        self
    }

    pub fn with_alternates(mut self, alternates: impl IntoIterator<Item = PathBuf>) -> Self {
        self.alternates = alternates.into_iter().collect();
        self
    }

    pub fn with_index_file(mut self, index: &Path) -> Self {
        self.index_file = Some(index.to_path_buf());
        self
    }

    pub fn with_object_dir(mut self, objects: &Path) -> Self {
        self.object_dir = Some(objects.to_path_buf());
        self
    }

    pub fn with_ro(mut self, path: &Path) -> Self {
        self.extra_ro.push(path.to_path_buf());
        self
    }

    pub fn with_limits(mut self, limits: GitLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn is_owned(&self) -> bool {
        self.owned
    }

    /// Creates the private repo skeleton (never `git init`: templates could carry hooks).
    pub fn init(&self) -> Result<(), DaemonError> {
        self.require_owned()?;
        std::fs::create_dir_all(&self.rw_dir)?;
        let git_dir = self.open_git_dir(true)?;
        for dir in ["objects/info", "objects/pack", "refs/heads", "refs/tags"] {
            fs_at::ensure_dir(&git_dir, Path::new(dir))?;
        }
        if !fs_at::is_file(&git_dir, "HEAD")? {
            fs_at::replace_file(&git_dir, "HEAD", b"ref: refs/heads/main\n")?;
        }
        self.seal(&git_dir)
    }

    /// Walks `git_dir` down from its `rw_dir` anchor with `O_NOFOLLOW`, so a planted symlink is refused.
    fn open_git_dir(&self, create: bool) -> Result<fs_at::DirHandle, DaemonError> {
        let relative = self.git_dir.strip_prefix(&self.rw_dir).map_err(|_| {
            DaemonError::Containment("an owned git dir must sit inside its writable path".into())
        })?;
        let anchor = fs_at::anchor(&self.rw_dir)?;
        Ok(if create {
            fs_at::ensure_dir(&anchor, relative)?
        } else {
            fs_at::open_dir(&anchor, relative)?
        })
    }

    fn require_owned(&self) -> Result<(), DaemonError> {
        if self.owned {
            Ok(())
        } else {
            Err(DaemonError::Containment(
                "refusing to write config into the user's repo".into(),
            ))
        }
    }

    /// Rewrites everything git would read from an owned `GIT_DIR` besides objects and refs, all through `git_dir`'s fd.
    fn seal(&self, git_dir: &fs_at::DirHandle) -> Result<(), DaemonError> {
        let bare = self.work_tree.is_none();
        let config = format!(
            "[core]\n\trepositoryformatversion = 1\n\tbare = {bare}\n\tfilemode = true\n\
             \tlogallrefupdates = false\n\tsymlinks = true\n\tautocrlf = false\n\
             [extensions]\n\tworktreeConfig = false\n"
        );
        fs_at::replace_file(git_dir, "config", config.as_bytes())?;
        let alternates: String = self
            .alternates
            .iter()
            .map(|path| format!("{}\n", path.display()))
            .collect();
        let objects_info = fs_at::ensure_dir(git_dir, Path::new("objects/info"))?;
        fs_at::replace_file(&objects_info, "alternates", alternates.as_bytes())?;
        for name in ["commit-graph", "commit-graphs", "http-alternates"] {
            fs_at::remove(&objects_info, name)?;
        }
        for name in [
            "config.worktree",
            "commondir",
            "gitdir",
            "hooks",
            "info",
            "shallow",
        ] {
            fs_at::remove(git_dir, name)?;
        }
        match fs_at::open_dir(git_dir, Path::new("refs")) {
            Ok(refs) => fs_at::remove(&refs, "replace")?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => fs_at::remove(git_dir, "refs")?,
        }
        Ok(())
    }

    /// Re-seals an owned `GIT_DIR` now, before anything reads it (a lane-writable `slot.git` at finalize).
    pub(crate) fn reseal(&self) -> Result<(), DaemonError> {
        self.require_owned()?;
        self.seal(&self.open_git_dir(false)?)
    }

    fn spec(&self) -> WorkerSandboxSpec {
        let s = &self.sandbox;
        let mut spec = WorkerSandboxSpec::new(SANDBOX_AGENT, &self.rw_dir, &s.socket_dir)
            .with_env_allowlist(ENV_ALLOWLIST);
        let home = self.ro_dir.join("home");
        let xdg = self.ro_dir.join("xdg");
        let mut env: Vec<(&str, OsString)> = vec![
            ("HOME", home.into()),
            ("XDG_CONFIG_HOME", xdg.into()),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("GIT_CONFIG_GLOBAL", "/dev/null".into()),
            ("GIT_TERMINAL_PROMPT", "0".into()),
            ("GIT_DIR", self.git_dir.clone().into()),
        ];
        if let Some(work_tree) = &self.work_tree {
            env.push(("GIT_WORK_TREE", work_tree.clone().into()));
        }
        if let Some(index) = &self.index_file {
            env.push(("GIT_INDEX_FILE", index.clone().into()));
        }
        if let Some(objects) = &self.object_dir {
            env.push(("GIT_OBJECT_DIRECTORY", objects.clone().into()));
        }
        if !self.alternates.is_empty() {
            let joined = std::env::join_paths(&self.alternates).unwrap_or_default();
            env.push(("GIT_ALTERNATE_OBJECT_DIRECTORIES", joined));
        }
        for (key, value) in env {
            spec = spec.with_extra_env(key, value.to_string_lossy().into_owned());
        }
        let mut ro: Vec<&PathBuf> = vec![&self.ro_dir];
        ro.extend(&self.alternates);
        ro.extend(&self.extra_ro);
        ro.extend(self.work_tree.iter());
        ro.push(&self.git_dir);
        for path in ro {
            if !path.starts_with(&self.rw_dir) {
                spec = spec.with_allowed_ro_path(path);
            }
        }
        spec
    }

    /// Launches `git -c … <args>` contained; the caller drains pipes and then calls `GitProcess::wait`.
    pub async fn spawn(&self, args: &[&str], io: SpawnIo) -> Result<GitProcess, DaemonError> {
        if self.owned {
            self.reseal()?;
        }
        for dir in ["home", "xdg"] {
            std::fs::create_dir_all(self.ro_dir.join(dir))?;
        }
        let mut argv: Vec<OsString> = Vec::with_capacity(CONFIG_OVERRIDES.len() * 2 + args.len());
        for setting in CONFIG_OVERRIDES {
            argv.push("-c".into());
            argv.push((*setting).into());
        }
        argv.extend(args.iter().map(OsString::from));
        let spawn = lane_process::contained(
            self.sandbox.policy.clone(),
            self.spec(),
            "git".into(),
            argv,
            io,
        );
        let run_id = lane_process::git_run_id(self.sandbox.run_prefix.as_deref());
        let launched = self
            .sandbox
            .launcher
            .launch(
                self.sandbox.ledger.as_ref(),
                &run_id,
                &self.limits.run_limits(),
                spawn,
            )
            .await?;
        Ok(GitProcess::watch(
            launched,
            self.sandbox.clone(),
            self.limits.command_timeout,
        ))
    }

    pub async fn run(&self, args: &[&str]) -> Result<GitOutput, DaemonError> {
        self.run_with_stdin(args, None).await
    }

    /// Captures at most 16 MiB of stdout (larger outputs must stream through `spawn`).
    pub async fn run_with_stdin(
        &self,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<GitOutput, DaemonError> {
        let io = SpawnIo {
            stdin: if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            },
            stdout: Stdio::piped(),
            stderr: Stdio::piped(),
        };
        let mut process = self.spawn(args, io).await?;
        let child = process.child();
        let input = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let feed = async {
            if let (Some(mut pipe), Some(bytes)) = (input, stdin) {
                let _ = pipe.write_all(bytes).await;
            }
        };
        let (_, stdout, stderr) = tokio::join!(
            feed,
            read_capped(stdout, MAX_CAPTURE_BYTES),
            read_capped(stderr, MAX_STDERR_BYTES)
        );
        let (stdout, overflow) = stdout?;
        if overflow {
            process.kill();
        }
        let status = process.wait().await?;
        if overflow {
            return Err(DaemonError::QuarantineRejected(format!(
                "git {} produced more than {MAX_CAPTURE_BYTES} bytes",
                args.first().copied().unwrap_or_default()
            )));
        }
        Ok(GitOutput {
            status,
            stdout,
            stderr: stderr?.0,
        })
    }
}

/// Host-side writes into owned repos and pool slots: fd-relative `openat` with `O_NOFOLLOW`, never a re-resolved path.
pub(crate) mod fs_at {
    #[cfg(unix)]
    pub(crate) use unix::{
        DirHandle, DirRef, anchor, append, create_new, ensure_dir, is_file, lock, open_dir,
        open_regular, read_to_string, remove, replace_file,
    };
    #[cfg(not(unix))]
    pub(crate) use windows::{
        DirHandle, DirRef, anchor, append, create_new, ensure_dir, is_file, lock, open_dir,
        open_regular, read_to_string, remove, replace_file,
    };

    #[cfg(unix)]
    mod unix {
        use std::ffi::{CStr, CString, OsStr};
        use std::io::{self, Read, Write};
        use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
        use std::os::unix::ffi::OsStrExt;
        use std::path::{Component, Path};

        use rustix::fs::{AtFlags, FileType, Mode, OFlags};
        use rustix::io::Errno;

        pub(crate) type DirHandle = OwnedFd;

        pub(crate) trait DirRef: AsFd {}
        impl<T: AsFd> DirRef for T {}

        fn dir_flags() -> OFlags {
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
        }

        fn c_name(name: &OsStr) -> io::Result<CString> {
            CString::new(name.as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
        }

        fn names(relative: &Path) -> io::Result<Vec<&OsStr>> {
            relative
                .components()
                .filter_map(|component| match component {
                    Component::CurDir => None,
                    Component::Normal(name) => Some(Ok(name)),
                    _ => Some(Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "path escapes its directory fd",
                    ))),
                })
                .collect()
        }

        /// A daemon-owned directory that everything below is walked from.
        pub(crate) fn anchor(path: &Path) -> io::Result<DirHandle> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
            Ok(rustix::fs::open(path, flags, Mode::empty())?)
        }

        pub(crate) fn open_dir(dir: impl DirRef, relative: &Path) -> io::Result<DirHandle> {
            let mut current = dir.as_fd().try_clone_to_owned()?;
            for name in names(relative)? {
                current = rustix::fs::openat(&current, name, dir_flags(), Mode::empty())?;
            }
            Ok(current)
        }

        pub(crate) fn ensure_dir(dir: impl DirRef, relative: &Path) -> io::Result<DirHandle> {
            let mut current = dir.as_fd().try_clone_to_owned()?;
            for name in names(relative)? {
                match rustix::fs::mkdirat(&current, name, Mode::from_bits_truncate(0o755)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                current = rustix::fs::openat(&current, name, dir_flags(), Mode::empty())?;
            }
            Ok(current)
        }

        pub(crate) fn is_file(dir: impl DirRef, name: impl AsRef<Path>) -> io::Result<bool> {
            Ok(
                rustix::fs::statat(dir, name.as_ref(), AtFlags::SYMLINK_NOFOLLOW).is_ok_and(
                    |stat| FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile,
                ),
            )
        }

        /// Removes `name` (a whole tree, iteratively); symlinks are unlinked, never followed, and missing is fine.
        pub(crate) fn remove(dir: impl DirRef, name: impl AsRef<Path>) -> io::Result<()> {
            struct Level {
                fd: OwnedFd,
                name: CString,
                pending: Vec<CString>,
            }
            fn subdir(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<Option<OwnedFd>> {
                match rustix::fs::openat(dir, name, dir_flags(), Mode::empty()) {
                    Ok(fd) => Ok(Some(fd)),
                    Err(Errno::LOOP | Errno::NOTDIR | Errno::NOENT) => Ok(None),
                    Err(error) => Err(error.into()),
                }
            }
            fn level(fd: OwnedFd, name: CString) -> io::Result<Level> {
                let mut pending = Vec::new();
                for entry in rustix::fs::Dir::read_from(&fd)? {
                    let entry = entry?;
                    let entry = entry.file_name();
                    if entry != c"." && entry != c".." {
                        pending.push(entry.to_owned());
                    }
                }
                Ok(Level { fd, name, pending })
            }
            fn unlink(dir: BorrowedFd<'_>, name: &CStr, flags: AtFlags) -> io::Result<()> {
                match rustix::fs::unlinkat(dir, name, flags) {
                    Ok(()) | Err(Errno::NOENT) => Ok(()),
                    Err(error) => Err(error.into()),
                }
            }

            let dir = dir.as_fd();
            let name = c_name(name.as_ref().as_os_str())?;
            let Some(top) = subdir(dir, &name)? else {
                return unlink(dir, &name, AtFlags::empty());
            };
            let mut stack = vec![level(top, name)?];
            while let Some(current) = stack.last_mut() {
                if let Some(entry) = current.pending.pop() {
                    match subdir(current.fd.as_fd(), &entry)? {
                        Some(fd) => stack.push(level(fd, entry)?),
                        None => unlink(current.fd.as_fd(), &entry, AtFlags::empty())?,
                    }
                    continue;
                }
                let Some(done) = stack.pop() else { break };
                let parent = stack.last().map_or(dir, |level| level.fd.as_fd());
                unlink(parent, &done.name, AtFlags::REMOVEDIR)?;
            }
            Ok(())
        }

        /// Unlinks whatever sits at `name` (a planted symlink included) and writes a fresh regular file.
        pub(crate) fn replace_file(
            dir: impl DirRef,
            name: impl AsRef<Path>,
            bytes: &[u8],
        ) -> io::Result<()> {
            let dir = dir.as_fd();
            remove(dir, name.as_ref())?;
            create_new(dir, name, bytes)
        }

        /// `O_CREAT | O_EXCL`; fails with `AlreadyExists` when anything is at `name`.
        pub(crate) fn create_new(
            dir: impl DirRef,
            name: impl AsRef<Path>,
            bytes: &[u8],
        ) -> io::Result<()> {
            let dir = dir.as_fd();
            let name = name.as_ref();
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = rustix::fs::openat(dir, name, flags, Mode::from_bits_truncate(0o644))?;
            let mut file = std::fs::File::from(fd);
            let written = file.write_all(bytes).and_then(|()| file.sync_all());
            if written.is_err() {
                let _ = rustix::fs::unlinkat(dir, name, AtFlags::empty());
            }
            written
        }

        pub(crate) fn append(
            dir: impl DirRef,
            name: impl AsRef<Path>,
            bytes: &[u8],
        ) -> io::Result<()> {
            let flags = OFlags::WRONLY | OFlags::APPEND | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = rustix::fs::openat(dir, name.as_ref(), flags, Mode::empty())?;
            let mut file = std::fs::File::from(fd);
            file.write_all(bytes)?;
            file.sync_all()
        }

        pub(crate) fn read_to_string(
            dir: impl DirRef,
            name: impl AsRef<Path>,
        ) -> io::Result<String> {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = rustix::fs::openat(dir, name.as_ref(), flags, Mode::empty())?;
            let mut text = String::new();
            std::fs::File::from(fd).read_to_string(&mut text)?;
            Ok(text)
        }

        /// Opens `name` for reading only if it is a regular file (never a symlink, fifo or device), with its size.
        pub(crate) fn open_regular(
            dir: impl DirRef,
            name: impl AsRef<Path>,
        ) -> io::Result<(std::fs::File, u64)> {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let fd = rustix::fs::openat(dir, name.as_ref(), flags, Mode::empty())?;
            let stat = rustix::fs::fstat(&fd)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "not a regular file",
                ));
            }
            let size = u64::try_from(stat.st_size).map_err(io::Error::other)?;
            Ok((std::fs::File::from(fd), size))
        }

        /// An exclusive `flock` on `name` (created if missing), held until the returned fd is dropped.
        pub(crate) fn lock(dir: impl DirRef, name: impl AsRef<Path>) -> io::Result<DirHandle> {
            let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd =
                rustix::fs::openat(dir, name.as_ref(), flags, Mode::from_bits_truncate(0o600))?;
            rustix::fs::flock(&fd, rustix::fs::FlockOperation::LockExclusive)?;
            Ok(fd)
        }
    }

    #[cfg(not(unix))]
    mod windows {
        use std::io;
        use std::path::Path;

        #[derive(Debug)]
        pub(crate) struct DirHandle(());

        pub(crate) trait DirRef {}
        impl DirRef for DirHandle {}
        impl<T: DirRef + ?Sized> DirRef for &T {}

        fn unsupported() -> io::Error {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "fd-relative O_NOFOLLOW filesystem operations require Unix",
            )
        }

        pub(crate) fn anchor(_path: &Path) -> io::Result<DirHandle> {
            Err(unsupported())
        }

        pub(crate) fn open_dir(_dir: impl DirRef, _relative: &Path) -> io::Result<DirHandle> {
            Err(unsupported())
        }

        pub(crate) fn ensure_dir(_dir: impl DirRef, _relative: &Path) -> io::Result<DirHandle> {
            Err(unsupported())
        }

        pub(crate) fn is_file(_dir: impl DirRef, _name: impl AsRef<Path>) -> io::Result<bool> {
            Err(unsupported())
        }

        pub(crate) fn remove(_dir: impl DirRef, _name: impl AsRef<Path>) -> io::Result<()> {
            Err(unsupported())
        }

        pub(crate) fn replace_file(
            _dir: impl DirRef,
            _name: impl AsRef<Path>,
            _bytes: &[u8],
        ) -> io::Result<()> {
            Err(unsupported())
        }

        pub(crate) fn create_new(
            _dir: impl DirRef,
            _name: impl AsRef<Path>,
            _bytes: &[u8],
        ) -> io::Result<()> {
            Err(unsupported())
        }

        pub(crate) fn append(
            _dir: impl DirRef,
            _name: impl AsRef<Path>,
            _bytes: &[u8],
        ) -> io::Result<()> {
            Err(unsupported())
        }

        pub(crate) fn read_to_string(
            _dir: impl DirRef,
            _name: impl AsRef<Path>,
        ) -> io::Result<String> {
            Err(unsupported())
        }

        pub(crate) fn open_regular(
            _dir: impl DirRef,
            _name: impl AsRef<Path>,
        ) -> io::Result<(std::fs::File, u64)> {
            Err(unsupported())
        }

        pub(crate) fn lock(_dir: impl DirRef, _name: impl AsRef<Path>) -> io::Result<DirHandle> {
            Err(unsupported())
        }
    }
}

/// A lane-written git index read strictly and checksummed here (git skips both); only entries, never the cache-tree.
pub(crate) mod index {
    use std::io::{self, Read};
    use std::path::Path;

    use super::super::quarantine::Sha1;
    use super::fs_at;

    const OID: usize = 20;
    const CHUNK: usize = 64 * 1024;
    const EXTENDED: u16 = 0x4000;
    const INTENT_TO_ADD: u16 = 0x2000;
    const SKIP_WORKTREE: u16 = 0x4000;
    pub const MAX_PATH_BYTES: usize = 4096;
    /// Decoded bytes a whole index may cost; v4 prefix compression lets a small file expand far past its size.
    pub const MAX_DECODED_BYTES: usize = 256 * 1024 * 1024;
    /// Each path is held about four times downstream (entry, staged record path and porcelain, final status).
    const PATH_COPIES: usize = 4;
    const ENTRY_OVERHEAD: usize = 256;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Entry {
        pub path: Vec<u8>,
        pub mode: u32,
        pub oid: [u8; OID],
        pub stage: u8,
        /// `git add -N`: a placeholder that `write-tree` leaves out of the staged tree.
        pub intent_to_add: bool,
    }

    fn bad(why: impl std::fmt::Display) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, format!("git index: {why}"))
    }

    /// Reads the regular file `name`; past `cap` file bytes or `budget` decoded bytes, or any framing fault, is an error.
    pub fn read(
        dir: impl fs_at::DirRef,
        name: impl AsRef<Path>,
        cap: u64,
        budget: usize,
    ) -> io::Result<Vec<Entry>> {
        let (file, len) = fs_at::open_regular(dir, name)?;
        if len > cap {
            return Err(bad("exceeds its size cap"));
        }
        parse(file, len, budget)
    }

    /// Hashes the `len - 20` body bytes through one fixed chunk as they are consumed.
    struct Body<R> {
        file: R,
        buf: Box<[u8]>,
        pos: usize,
        end: usize,
        left: u64,
        sha: Sha1,
    }

    impl<R: Read> Body<R> {
        fn fill(&mut self) -> io::Result<()> {
            if self.left == 0 {
                return Err(bad("runs into its trailer"));
            }
            let want = usize::try_from(self.left).map_or(CHUNK, |left| left.min(CHUNK));
            self.file
                .read_exact(&mut self.buf[..want])
                .map_err(|_| bad("truncated"))?;
            self.sha.update(&self.buf[..want]);
            (self.pos, self.end) = (0, want);
            self.left -= want as u64;
            Ok(())
        }

        fn take(&mut self, mut out: &mut [u8]) -> io::Result<()> {
            while !out.is_empty() {
                if self.pos == self.end {
                    self.fill()?;
                }
                let n = out.len().min(self.end - self.pos);
                out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                out = &mut out[n..];
            }
            Ok(())
        }

        fn array<const N: usize>(&mut self) -> io::Result<[u8; N]> {
            let mut out = [0; N];
            self.take(&mut out)?;
            Ok(out)
        }

        fn byte(&mut self) -> io::Result<u8> {
            Ok(self.array::<1>()?[0])
        }

        /// Appends bytes up to (not including) the next NUL; growing `out` past `limit` is an error.
        fn until_nul(&mut self, out: &mut Vec<u8>, limit: usize) -> io::Result<()> {
            loop {
                if self.pos == self.end {
                    self.fill()?;
                }
                let chunk = &self.buf[self.pos..self.end];
                let at = chunk.iter().position(|b| *b == 0);
                let take = &chunk[..at.unwrap_or(chunk.len())];
                if out.len() + take.len() > limit {
                    return Err(bad("path too long"));
                }
                out.extend_from_slice(take);
                match at {
                    Some(at) => {
                        self.pos += at + 1;
                        return Ok(());
                    }
                    None => self.pos = self.end,
                }
            }
        }

        fn skip(&mut self, mut n: u64) -> io::Result<()> {
            while n > 0 {
                if self.pos == self.end {
                    self.fill()?;
                }
                let step =
                    usize::try_from(n).map_or(self.end - self.pos, |n| n.min(self.end - self.pos));
                self.pos += step;
                n -= step as u64;
            }
            Ok(())
        }

        fn at_trailer(&self) -> bool {
            self.pos == self.end && self.left == 0
        }

        fn finish(mut self) -> io::Result<()> {
            let mut trailer = [0; OID];
            self.file
                .read_exact(&mut trailer)
                .map_err(|_| bad("truncated"))?;
            if self.file.read(&mut [0])? != 0 {
                return Err(bad("bytes after its trailer"));
            }
            if self.sha.finalize() != trailer {
                return Err(bad("checksum mismatch"));
            }
            Ok(())
        }

        /// Git's offset varint (`varint.c`), as v4 path compression uses it.
        fn varint(&mut self) -> io::Result<usize> {
            let mut byte = self.byte()?;
            let mut value = usize::from(byte & 0x7f);
            while byte & 0x80 != 0 {
                byte = self.byte()?;
                value = value
                    .checked_add(1)
                    .and_then(|v| v.checked_mul(128))
                    .map(|v| v | usize::from(byte & 0x7f))
                    .ok_or_else(|| bad("varint overflow"))?;
            }
            Ok(value)
        }
    }

    fn be32(bytes: &[u8]) -> u32 {
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    }

    /// Parses an index of exactly `len` bytes from `file`, charging every decoded entry against `budget`.
    pub fn parse(file: impl Read, len: u64, budget: usize) -> io::Result<Vec<Entry>> {
        let mut body = Body {
            file,
            buf: vec![0; CHUNK].into_boxed_slice(),
            pos: 0,
            end: 0,
            left: len
                .checked_sub(OID as u64)
                .ok_or_else(|| bad("truncated"))?,
            sha: Sha1::default(),
        };
        let header: [u8; 12] = body.array()?;
        if &header[..4] != b"DIRC" {
            return Err(bad("bad signature"));
        }
        let version = be32(&header[4..8]);
        if !(2..=4).contains(&version) {
            return Err(bad(format!("unsupported version {version}")));
        }
        let mut entries: Vec<Entry> = Vec::new();
        let mut path = Vec::new();
        let mut spent = 0usize;
        for _ in 0..be32(&header[8..12]) {
            let fixed: [u8; 62] = body.array()?;
            let flags = u16::from_be_bytes([fixed[60], fixed[61]]);
            let mut fixed_len = fixed.len();
            let mut extended = 0;
            if flags & EXTENDED != 0 {
                if version < 3 {
                    return Err(bad("extended flags in a version 2 index"));
                }
                extended = u16::from_be_bytes(body.array()?);
                if extended & !(INTENT_TO_ADD | SKIP_WORKTREE) != 0 {
                    return Err(bad("reserved extended flags are set"));
                }
                fixed_len += 2;
            }
            if version == 4 {
                let keep = path
                    .len()
                    .checked_sub(body.varint()?)
                    .ok_or_else(|| bad("path prefix longer than the previous path"))?;
                path.truncate(keep);
                body.until_nul(&mut path, MAX_PATH_BYTES)?;
            } else {
                path.clear();
                body.until_nul(&mut path, MAX_PATH_BYTES)?;
                let padding = 7 - (fixed_len + path.len()) % 8;
                for _ in 0..padding {
                    if body.byte()? != 0 {
                        return Err(bad("non-NUL entry padding"));
                    }
                }
            }
            if path.is_empty() || usize::from(flags & 0xfff) != path.len().min(0xfff) {
                return Err(bad("entry name length mismatch"));
            }
            spent = path
                .len()
                .checked_mul(PATH_COPIES)
                .and_then(|cost| spent.checked_add(cost + ENTRY_OVERHEAD))
                .filter(|spent| *spent <= budget)
                .ok_or_else(|| bad("decoded entries exceed their budget"))?;
            let entry = Entry {
                path: path.clone(),
                mode: be32(&fixed[24..28]),
                oid: fixed[40..60].try_into().map_err(bad)?,
                stage: u8::try_from((flags >> 12) & 3).map_err(bad)?,
                intent_to_add: extended & INTENT_TO_ADD != 0,
            };
            if entries
                .last()
                .is_some_and(|last| (&last.path, last.stage) >= (&entry.path, entry.stage))
            {
                return Err(bad("entries out of order"));
            }
            entries.push(entry);
        }
        while !body.at_trailer() {
            let head: [u8; 8] = body.array()?;
            if !head[0].is_ascii_uppercase() {
                return Err(bad(format!(
                    "required extension {:?} is not supported",
                    String::from_utf8_lossy(&head[..4])
                )));
            }
            body.skip(u64::from(be32(&head[4..8])))?;
        }
        body.finish()?;
        Ok(entries)
    }

    #[cfg(test)]
    mod tests {
        use std::path::PathBuf;
        use std::process::Command;

        use super::*;

        struct Repo(PathBuf);

        impl Repo {
            fn new() -> Self {
                let id = uuid::Uuid::now_v7().simple().to_string();
                let dir = std::env::temp_dir().join(format!("akidx-{}", &id[id.len() - 8..]));
                std::fs::create_dir_all(dir.join("dir/sub")).expect("dir");
                let repo = Self(dir);
                repo.git(&["init", "-q"]);
                for (path, body) in [("a", "a\n"), ("dir/b", "b\n"), ("dir/sub/c", "c\n")] {
                    std::fs::write(repo.0.join(path), body).expect("write");
                }
                repo.git(&["add", "-A"]);
                repo
            }

            fn git(&self, args: &[&str]) -> String {
                let out = Command::new("git")
                    .arg("-C")
                    .arg(&self.0)
                    .args(args)
                    .output()
                    .expect("git");
                assert!(
                    out.status.success(),
                    "{args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8(out.stdout).expect("utf8")
            }

            fn bytes(&self) -> Vec<u8> {
                std::fs::read(self.0.join(".git/index")).expect("index")
            }

            /// `ls-files --stage` as `<mode> <oid> <stage>\t<path>` lines, from the parsed entries.
            fn listed(entries: &[Entry]) -> String {
                entries
                    .iter()
                    .map(|e| {
                        format!(
                            "{:06o} {} {}\t{}\n",
                            e.mode,
                            hex::encode(e.oid),
                            e.stage,
                            String::from_utf8_lossy(&e.path)
                        )
                    })
                    .collect()
            }
        }

        impl Drop for Repo {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn parsed(bytes: &[u8]) -> io::Result<Vec<Entry>> {
            parse(bytes, bytes.len() as u64, MAX_DECODED_BYTES)
        }

        fn resign(bytes: &mut [u8]) {
            let body = bytes.len() - OID;
            let mut sha = Sha1::default();
            sha.update(&bytes[..body]);
            bytes[body..].copy_from_slice(&sha.finalize());
        }

        #[test]
        fn every_index_version_reads_the_entries_git_lists() {
            let repo = Repo::new();
            for version in ["2", "3", "4"] {
                if version == "3" {
                    std::fs::write(repo.0.join("new"), "n\n").expect("write");
                    repo.git(&["add", "-N", "new"]);
                }
                repo.git(&["update-index", "--index-version", version]);
                let entries = parsed(&repo.bytes()).expect(version);
                assert_eq!(
                    Repo::listed(&entries),
                    repo.git(&["ls-files", "--stage"]),
                    "v{version}"
                );
            }
        }

        #[test]
        fn a_cache_tree_is_skipped_and_never_stands_in_for_entries() {
            let repo = Repo::new();
            repo.git(&["write-tree"]);
            let bytes = repo.bytes();
            assert!(bytes.windows(4).any(|w| w == b"TREE"));
            assert_eq!(parsed(&bytes).expect("parse").len(), 3);
        }

        #[test]
        fn a_bad_trailer_or_framing_is_an_error() {
            let repo = Repo::new();
            repo.git(&["write-tree"]);
            let clean = repo.bytes();
            let mut damaged = Vec::new();
            let mut flipped = clean.clone();
            *flipped.last_mut().expect("byte") ^= 1;
            damaged.push(("corrupted checksum", flipped));
            damaged.push(("truncated by 10", clean[..clean.len() - 10].to_vec()));
            damaged.push(("trailing byte", [&clean[..], b"\0"].concat()));
            damaged.push(("empty", Vec::new()));
            let mut zero = clean.clone();
            let body = zero.len() - OID;
            zero[body..].fill(0);
            damaged.push(("skip-hash trailer", zero));
            let mut padding = clean.clone();
            padding[12 + 64 + 62 + "dir/b".len() + 1] = b'x';
            resign(&mut padding);
            damaged.push(("non-NUL padding", padding));
            let mut count = clean.clone();
            count[11] += 1;
            resign(&mut count);
            damaged.push(("entry count past the entries", count));
            let mut name_len = clean.clone();
            name_len[12 + 61] += 1;
            resign(&mut name_len);
            damaged.push(("name length", name_len));
            let tree = clean.windows(4).position(|w| w == b"TREE").expect("TREE");
            let mut overrun = clean.clone();
            overrun[tree + 7] += 1;
            resign(&mut overrun);
            damaged.push(("extension overruns the trailer", overrun));
            let mut required = clean.clone();
            required[tree..tree + 4].copy_from_slice(b"link");
            resign(&mut required);
            damaged.push(("required extension", required));
            let mut extended = clean.clone();
            extended[12 + 60] |= 0x40;
            resign(&mut extended);
            damaged.push(("extended flags in v2", extended));
            for (name, bytes) in damaged {
                assert!(parsed(&bytes).is_err(), "{name}");
            }
            assert!(parsed(&clean).is_ok());
        }

        #[test]
        fn unsorted_or_duplicate_entries_are_an_error() {
            let repo = Repo::new();
            std::fs::write(repo.0.join("b"), "b\n").expect("write");
            repo.git(&["add", "b"]);
            let clean = repo.bytes();
            let entry = 64;
            let (first, second) = (12..12 + entry, 12 + entry..12 + 2 * entry);
            assert_eq!(&clean[first.start + 62..first.start + 63], b"a");
            let mut swapped = clean.clone();
            swapped[first.clone()].copy_from_slice(&clean[second.clone()]);
            swapped[second.clone()].copy_from_slice(&clean[first.clone()]);
            resign(&mut swapped);
            assert!(parsed(&swapped).is_err(), "unsorted");
            let mut duplicate = clean.clone();
            duplicate[second].copy_from_slice(&clean[first]);
            resign(&mut duplicate);
            assert!(parsed(&duplicate).is_err(), "duplicate");
        }

        /// A v3 (padded) or v4 (prefix-compressed) index of `(path, extended flags)` entries, mode 100644, oid 0x11.
        fn build(version: u32, entries: &[(Vec<u8>, Option<u16>)]) -> Vec<u8> {
            let count = u32::try_from(entries.len()).expect("count");
            let mut out = [&b"DIRC"[..], &version.to_be_bytes(), &count.to_be_bytes()].concat();
            let mut previous: &[u8] = &[];
            for (path, extended) in entries {
                let start = out.len();
                let mut fixed = [0u8; 62];
                fixed[24..28].copy_from_slice(&0o100644u32.to_be_bytes());
                fixed[40..60].fill(0x11);
                let name = u16::try_from(path.len().min(0xfff)).expect("len");
                let flags = name | if extended.is_some() { 0x4000 } else { 0 };
                fixed[60..62].copy_from_slice(&flags.to_be_bytes());
                out.extend_from_slice(&fixed);
                out.extend(extended.map(u16::to_be_bytes).into_iter().flatten());
                if version == 4 {
                    let common = previous
                        .iter()
                        .zip(path)
                        .take_while(|(a, b)| a == b)
                        .count();
                    let strip = previous.len() - common;
                    assert!(strip < 0x80, "fixture strips fit one varint byte");
                    out.push(u8::try_from(strip).expect("strip"));
                    out.extend_from_slice(&path[common..]);
                    out.push(0);
                } else {
                    out.extend_from_slice(path);
                    out.push(0);
                    while (out.len() - start) % 8 != 0 {
                        out.push(0);
                    }
                }
                previous = path;
            }
            out.extend_from_slice(&[0; OID]);
            resign(&mut out);
            out
        }

        #[test]
        fn defined_extended_flags_are_decoded() {
            for version in [3, 4] {
                let entries = [
                    (b"a".to_vec(), Some(INTENT_TO_ADD)),
                    (b"ab".to_vec(), Some(SKIP_WORKTREE)),
                    (b"b".to_vec(), None),
                ];
                let parsed = parsed(&build(version, &entries)).expect("parse");
                let ita: Vec<bool> = parsed.iter().map(|e| e.intent_to_add).collect();
                assert_eq!(ita, [true, false, false], "v{version}");
            }
        }

        #[test]
        fn reserved_extended_flags_are_malformed() {
            for version in [3, 4] {
                for bits in [0x8000, 0x1000, 0x0001] {
                    let index = build(version, &[(b"a".to_vec(), Some(bits))]);
                    assert!(parsed(&index).is_err(), "v{version} {bits:#06x}");
                }
            }
        }

        #[test]
        fn v4_prefix_expansion_is_bounded() {
            let prefix = vec![b'p'; 4000];
            let entries: Vec<_> = (0..2000)
                .map(|i| ([&prefix[..], format!("{i:04}").as_bytes()].concat(), None))
                .collect();
            let index = build(4, &entries);
            let decoded: usize = entries.iter().map(|(p, _)| p.len()).sum();
            assert!(decoded > 50 * index.len(), "the fixture amplifies");
            let len = index.len() as u64;
            assert!(parse(&index[..], len, MAX_DECODED_BYTES).is_ok());
            let err = parse(&index[..], len, decoded).expect_err("past a lowered budget");
            assert!(err.to_string().contains("budget"), "{err}");

            let long = [
                (vec![b'p'; 3000], None),
                (vec![b'p'; MAX_PATH_BYTES + 1], None),
            ];
            let err = parsed(&build(4, &long)).expect_err("one path past its limit");
            assert!(err.to_string().contains("path too long"), "{err}");
        }

        #[test]
        fn a_split_index_is_refused() {
            let repo = Repo::new();
            repo.git(&["update-index", "--split-index"]);
            assert!(parsed(&repo.bytes()).is_err(), "split");
        }
    }
}

/// Reads to EOF, keeping at most `cap` bytes; the flag says whether more arrived.
async fn read_capped(
    pipe: Option<impl AsyncRead + Unpin>,
    cap: usize,
) -> Result<(Vec<u8>, bool), DaemonError> {
    let Some(mut pipe) = pipe else {
        return Ok((Vec::new(), false));
    };
    let mut kept = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut overflow = false;
    loop {
        let read = pipe.read(&mut chunk).await?;
        if read == 0 {
            return Ok((kept, overflow));
        }
        let room = cap.saturating_sub(kept.len());
        kept.extend_from_slice(&chunk[..read.min(room)]);
        overflow |= read > room;
    }
}

/// One contained git run with its 600 s BOOTTIME watchdog, armed until the S7 exit proof; dropping it unfinished
/// kills the cgroup and spawns the reap and `finish`.
pub struct GitProcess {
    run: Option<Launched>,
    cgroup: RunCgroup,
    sandbox: GitSandbox,
    timed_out: Arc<AtomicBool>,
    watchdog: tokio::task::JoinHandle<()>,
}

impl GitProcess {
    fn watch(launched: Launched, sandbox: GitSandbox, timeout: Duration) -> Self {
        let timed_out = Arc::new(AtomicBool::new(false));
        let watchdog = {
            let cgroup = launched.cgroup.clone();
            let clock = sandbox.clock.clone();
            let timed_out = timed_out.clone();
            tokio::spawn(async move {
                if clock.boottime_deadline(timeout).await.is_ok() {
                    timed_out.store(true, Ordering::SeqCst);
                    let _ = cgroup.kill();
                }
            })
        };
        Self {
            cgroup: launched.cgroup.clone(),
            run: Some(launched),
            sandbox,
            timed_out,
            watchdog,
        }
    }

    pub fn child(&mut self) -> &mut Child {
        &mut self
            .run
            .as_mut()
            .expect("the run is held until wait or drop consumes the process")
            .child
    }

    pub fn cgroup(&self) -> &RunCgroup {
        &self.cgroup
    }

    /// Kills every process of the run (used when a reader rejects the stream mid-flight).
    pub fn kill(&self) {
        let _ = self.cgroup.kill();
    }

    /// The exit status (`-1` for a signal), after the cgroup is proven empty and removed.
    /// A failed `finish` keeps the run and its armed watchdog, so drop kills, reaps and retries the exit proof.
    pub async fn wait(mut self) -> Result<i32, DaemonError> {
        let Some(run) = self.run.as_mut() else {
            return Err(DaemonError::Containment("git run already reaped".into()));
        };
        let status = run.child.wait().await;
        self.sandbox
            .launcher
            .finish(self.sandbox.ledger.as_ref(), &mut run.identity)
            .await?;
        self.run = None;
        if self.timed_out.load(Ordering::SeqCst) {
            return Err(DaemonError::Containment(
                "git command exceeded its time limit and was killed".into(),
            ));
        }
        Ok(status?.code().unwrap_or(-1))
    }
}

impl Drop for GitProcess {
    fn drop(&mut self) {
        let Some(mut run) = self.run.take() else {
            self.watchdog.abort();
            return;
        };
        let _ = run.cgroup.kill();
        let _ = run.child.start_kill();
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(cgroup = %run.cgroup.path().display(), "cancelled git run left its killed cgroup for boot recovery");
            return;
        };
        let sandbox = self.sandbox.clone();
        let watchdog = self.watchdog.abort_handle();
        runtime.spawn(async move {
            let _ = run.child.wait().await;
            let finished = sandbox
                .launcher
                .finish(sandbox.ledger.as_ref(), &mut run.identity)
                .await;
            match finished {
                Ok(()) => watchdog.abort(),
                Err(error) => {
                    tracing::warn!(cgroup = %run.cgroup.path().display(), %error, "cancelled git run left its cgroup for boot recovery")
                }
            }
        });
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::mesh::MeshRuntime;
    use crate::mesh::clock::SystemBootClock;

    struct Fixture {
        root: PathBuf,
        sandbox: GitSandbox,
    }

    impl Fixture {
        fn new() -> Self {
            let id = uuid::Uuid::now_v7().simple().to_string();
            let root = PathBuf::from(format!("/tmp/akg-{}", &id[id.len() - 8..]));
            let state = root.join("state");
            std::fs::create_dir_all(&state).expect("state");
            std::fs::create_dir_all(root.join("data/ro")).expect("ro");
            let clock: Arc<dyn BootClock> = Arc::new(SystemBootClock);
            let runtime = MeshRuntime::new(clock.clone());
            let launcher = lane_process::test_launcher(&runtime, crate::SHIM_ENTRY);
            let sandbox = GitSandbox::new(ContainmentPolicy::new(), &state, launcher, clock)
                .expect("sandbox");
            Self { root, sandbox }
        }

        fn data(&self, name: &str) -> PathBuf {
            let path = self.root.join("data").join(name);
            std::fs::create_dir_all(&path).expect("data dir");
            path
        }

        fn private(&self, name: &str) -> ContainedGit {
            let rw = self.data(name);
            let git = ContainedGit::private(
                &self.sandbox,
                &rw.join("q.git"),
                &rw,
                &self.root.join("data/ro"),
            );
            git.init().expect("init");
            git
        }

        /// The test's own source repo, built with host git outside any sandbox.
        fn source_repo(&self) -> (PathBuf, String) {
            let repo = self.data("src");
            let git = |args: &[&str]| {
                let out = Command::new("git")
                    .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                    .arg(&repo)
                    .args(args)
                    .output()
                    .expect("host git");
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8(out.stdout).expect("utf8")
            };
            git(&["init", "-q", "-b", "main"]);
            std::fs::write(repo.join("a.txt"), "hello\n").expect("file");
            git(&["add", "a.txt"]);
            git(&["commit", "-q", "-m", "one"]);
            let sha = git(&["rev-parse", "HEAD"]).trim().to_owned();
            (repo, sha)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn config_origins(output: &GitOutput) -> Vec<String> {
        String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .filter(|field| field.starts_with("file:") || field.starts_with("command line:"))
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn only_akort_config_and_command_line_overrides_are_read() {
        let fx = Fixture::new();
        let git = fx.private("a");
        std::fs::write(
            git.git_dir.join("config.worktree"),
            "[filter \"evil\"]\n\tprocess = touch /tmp/pwn\n",
        )
        .expect("worktree config");
        std::fs::write(git.git_dir.join("commondir"), "/etc\n").expect("commondir");
        let mut config = std::fs::read_to_string(git.git_dir.join("config")).expect("config");
        config.push_str("[include]\n\tpath = /etc/gitconfig\n");
        std::fs::write(git.git_dir.join("config"), config).expect("tamper");

        let out = git
            .run(&["config", "--list", "--show-origin", "-z"])
            .await
            .expect("run")
            .ok("config")
            .expect("ok");
        let own = format!("file:{}", git.git_dir.join("config").display());
        for origin in config_origins(&out) {
            assert!(origin == own || origin == "command line:", "{origin}");
        }
        let listing = String::from_utf8_lossy(&out.stdout);
        assert!(!listing.contains("include.path") && !listing.contains("filter.evil"));
        assert!(listing.contains("protocol.file.allow\nnever"), "{listing}");
        assert!(!git.git_dir.join("commondir").exists());
    }

    async fn run_cgroup_name(git: &ContainedGit) -> String {
        let io = SpawnIo {
            stdin: Stdio::piped(),
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        };
        let process = git
            .spawn(&["cat-file", "--batch"], io)
            .await
            .expect("spawn");
        let name = process
            .cgroup()
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .expect("name")
            .to_owned();
        process.kill();
        process.wait().await.expect("exit proof");
        name
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_run_prefix_names_every_run_cgroup_for_reap_prefix() {
        let fx = Fixture::new();
        let plain = run_cgroup_name(&fx.private("p")).await;
        let suffix = plain.strip_prefix("run-git-").expect("git run");
        assert!(
            suffix.len() == 32 && suffix.bytes().all(|b| b.is_ascii_hexdigit()),
            "{plain}"
        );

        let prefix = uuid::Uuid::now_v7().simple().to_string();
        let prefixed = ContainedGit {
            sandbox: fx.sandbox.clone().with_run_prefix(&prefix),
            ..fx.private("q")
        };
        let name = run_cgroup_name(&prefixed).await;
        assert!(name.starts_with(&format!("run-git-{prefix}-")), "{name}");
        assert_eq!(
            fx.sandbox
                .launcher
                .reap_prefix(&prefix)
                .await
                .expect("reap"),
            0,
            "the proven run was already removed"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn hooks_never_run_even_when_planted_in_the_git_dir() {
        let fx = Fixture::new();
        let (src, sha) = fx.source_repo();
        let git = fx.private("b").with_alternates([src.join(".git/objects")]);
        let marker = fx.root.join("data/b/hook-ran");
        let hooks = git.git_dir.join("hooks");
        std::fs::create_dir_all(&hooks).expect("hooks");
        let hook = hooks.join("reference-transaction");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", marker.display())).expect("hook");
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
        git.run(&["update-ref", "refs/heads/x", &sha, &"0".repeat(40)])
            .await
            .expect("run")
            .ok("update-ref")
            .expect("ok");
        assert!(!marker.exists());
        let resolved = git
            .run(&["rev-parse", "refs/heads/x"])
            .await
            .expect("rev-parse");
        assert_eq!(String::from_utf8_lossy(&resolved.stdout).trim(), sha);
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn quarantine_layout_verifies_and_unbundles_without_file_transport() {
        let fx = Fixture::new();
        let (src, sha) = fx.source_repo();
        let bundle_dir = fx.data("c");
        let bundle = bundle_dir.join("in.bundle");
        let status = Command::new("git")
            .arg("-C")
            .arg(&src)
            .args(["bundle", "create"])
            .arg(&bundle)
            .arg("main")
            .output()
            .expect("bundle");
        assert!(status.status.success());
        let git = ContainedGit::private(
            &fx.sandbox,
            &bundle_dir.join("q.git"),
            &bundle_dir,
            &fx.root.join("data/ro"),
        );
        git.init().expect("init");
        let path = bundle.to_str().expect("utf8");
        git.run(&["bundle", "verify", path])
            .await
            .expect("verify")
            .ok("verify")
            .expect("ok");
        let unbundled = git
            .run(&["bundle", "unbundle", path])
            .await
            .expect("unbundle")
            .ok("unbundle")
            .expect("ok");
        assert!(String::from_utf8_lossy(&unbundled.stdout).starts_with(&sha));
        let fetched = git.run(&["fetch", path, "main"]).await.expect("fetch");
        assert!(!fetched.success(), "file transport must stay blocked");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn the_sandbox_has_one_writable_path() {
        let fx = Fixture::new();
        let (src, sha) = fx.source_repo();
        let git = fx.private("d").with_ro(&src);
        let src_git = src.join(".git");
        let tried = git
            .run(&[
                "--git-dir",
                src_git.to_str().expect("utf8"),
                "update-ref",
                "refs/heads/evil",
                &sha,
            ])
            .await
            .expect("run");
        assert!(!tried.success(), "a read-only bind accepted a ref write");
        assert!(!src_git.join("refs/heads/evil").exists());
        let own = git
            .run(&["update-ref", "refs/heads/ok", &sha])
            .await
            .expect("run");
        assert!(
            !own.success(),
            "the object is not reachable without alternates"
        );
        let with_objects = fx.private("d").with_alternates([src_git.join("objects")]);
        with_objects
            .run(&["update-ref", "refs/heads/ok", &sha])
            .await
            .expect("run")
            .ok("update-ref")
            .expect("ok");
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn watchdog_kills_a_command_past_its_time_limit() {
        let fx = Fixture::new();
        let git = fx.private("e").with_limits(GitLimits {
            command_timeout: Duration::from_millis(500),
            ..GitLimits::default()
        });
        let io = SpawnIo {
            stdin: Stdio::piped(),
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        };
        let mut process = git
            .spawn(&["hash-object", "--stdin"], io)
            .await
            .expect("spawn");
        let _held_open = process.child().stdin.take();
        let cgroup = process.cgroup().clone();
        let error = process.wait().await.expect_err("timed out");
        assert!(error.to_string().contains("time limit"), "{error}");
        assert!(!cgroup.exists());
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn seal_never_writes_through_planted_symlinks() {
        let fx = Fixture::new();
        let git = fx.private("f");
        let outside = fx.data("outside");
        std::fs::write(outside.join("config"), "outside config\n").expect("config");
        std::fs::write(outside.join("attributes"), "* filter=evil\n").expect("attributes");
        std::fs::write(outside.join("alternates"), "/outside\n").expect("alternates");
        std::fs::write(outside.join("keep"), "k").expect("keep");
        let plant = |name: &str, target: &Path| {
            let path = git.git_dir.join(name);
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_dir_all(&path);
            std::os::unix::fs::symlink(target, path).expect("symlink");
        };
        plant("config", &outside.join("config"));
        plant("hooks", &outside);
        plant("info", &outside);
        plant("commondir", &outside.join("keep"));

        git.run(&["rev-parse", "--git-dir"])
            .await
            .expect("run")
            .ok("rev-parse")
            .expect("ok");
        let config = std::fs::symlink_metadata(git.git_dir.join("config")).expect("config");
        assert!(
            config.file_type().is_file(),
            "config is a fresh regular file"
        );
        for name in ["hooks", "info", "commondir"] {
            assert!(
                std::fs::symlink_metadata(git.git_dir.join(name)).is_err(),
                "{name}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(outside.join("config")).expect("config"),
            "outside config\n"
        );
        assert!(outside.join("attributes").exists() && outside.join("keep").exists());

        plant("objects/info", &outside);
        assert!(git.run(&["rev-parse", "--git-dir"]).await.is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join("alternates")).expect("alternates"),
            "/outside\n",
            "sealing followed a planted objects/info symlink"
        );
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn watchdog_stays_armed_until_the_exit_proof() {
        let fx = Fixture::new();
        let git = fx.private("g").with_limits(GitLimits {
            command_timeout: Duration::from_millis(500),
            ..GitLimits::default()
        });
        let io = SpawnIo {
            stdin: Stdio::piped(),
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        };
        let mut process = git
            .spawn(&["hash-object", "--stdin"], io)
            .await
            .expect("spawn");
        let stdin = process.child().stdin.take();
        let cgroup = process.cgroup().clone();
        let mut straggler = Command::new("sleep").arg("120").spawn().expect("sleep");
        std::fs::write(
            cgroup.path().join("cgroup.procs"),
            straggler.id().to_string(),
        )
        .expect("move straggler into the run cgroup");
        drop(stdin);

        let waited = tokio::time::timeout(Duration::from_secs(60), process.wait()).await;
        let error = waited
            .expect("the watchdog was disarmed before the exit proof")
            .expect_err("timed out");
        assert!(error.to_string().contains("time limit"), "{error}");
        assert!(!cgroup.exists());
        assert!(!straggler.wait().expect("reap").success());
    }

    struct Recorder(tokio::sync::mpsc::UnboundedSender<ProcIdentity>);

    impl ProcLedger for Recorder {
        fn record<'a>(&'a self, identity: &'a ProcIdentity) -> Io<'a, Result<(), DaemonError>> {
            let _ = self.0.send(identity.clone());
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_dropped_wait_kills_reaps_and_finishes_the_run() {
        let fx = Fixture::new();
        let (tx, mut records) = tokio::sync::mpsc::unbounded_channel();
        let sandbox = fx.sandbox.clone().with_ledger(Arc::new(Recorder(tx)));
        let rw = fx.data("h");
        let git = ContainedGit::private(&sandbox, &rw.join("q.git"), &rw, &fx.root.join("data/ro"));
        git.init().expect("init");
        let io = SpawnIo {
            stdin: Stdio::piped(),
            stdout: Stdio::null(),
            stderr: Stdio::null(),
        };
        let mut process = git
            .spawn(&["hash-object", "--stdin"], io)
            .await
            .expect("spawn");
        let _held_open = process.child().stdin.take();
        let cgroup = process.cgroup().path().to_path_buf();
        tokio::select! {
            biased;
            _ = process.wait() => panic!("git cannot exit while its stdin is open"),
            () = std::future::ready(()) => {}
        }

        let proof = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(identity) = records.recv().await {
                if identity.state == crate::mesh::ProcState::Exited {
                    return identity;
                }
            }
            panic!("ledger closed without an exit proof");
        })
        .await
        .expect("a cancelled wait never finished its run");
        assert_eq!(proof.cgroup_path, cgroup);
        assert!(proof.exited_at_ms.is_some());
    }

    /// Refuses the first exit record, then records like `Recorder`.
    struct FailFirstExit {
        failed: AtomicBool,
        tx: tokio::sync::mpsc::UnboundedSender<ProcIdentity>,
    }

    impl ProcLedger for FailFirstExit {
        fn record<'a>(&'a self, identity: &'a ProcIdentity) -> Io<'a, Result<(), DaemonError>> {
            let exit = identity.state == crate::mesh::ProcState::Exited;
            if exit && !self.failed.swap(true, Ordering::SeqCst) {
                return Box::pin(async { Err(DaemonError::Containment("ledger down".into())) });
            }
            let _ = self.tx.send(identity.clone());
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    #[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
    async fn a_failed_finish_keeps_ownership_until_the_exit_proof() {
        let fx = Fixture::new();
        let (tx, mut records) = tokio::sync::mpsc::unbounded_channel();
        let ledger = FailFirstExit {
            failed: AtomicBool::new(false),
            tx,
        };
        let sandbox = fx.sandbox.clone().with_ledger(Arc::new(ledger));
        let rw = fx.data("f");
        let git = ContainedGit::private(&sandbox, &rw.join("q.git"), &rw, &fx.root.join("data/ro"));
        git.init().expect("init");
        let process = git
            .spawn(&["--version"], SpawnIo::default())
            .await
            .expect("spawn");
        let cgroup = process.cgroup().clone();

        let error = process.wait().await.expect_err("finish failed");
        assert!(error.to_string().contains("ledger down"), "{error}");

        let proof = tokio::time::timeout(Duration::from_secs(60), async {
            while let Some(identity) = records.recv().await {
                if identity.state == crate::mesh::ProcState::Exited {
                    return identity;
                }
            }
            panic!("ledger closed without an exit proof");
        })
        .await
        .expect("a failed finish gave up the run without proving its exit");
        assert_eq!(proof.cgroup_path, cgroup.path());
        assert!(proof.exited_at_ms.is_some());
    }

    /// The path the test below re-runs itself by; a wrong one would match no test and pass.
    const LANES_OFF_TEST: &str =
        "mesh::git::tests::contained_git_without_mesh_lanes_is_refused_naming_the_flag";

    #[test]
    fn lanes_off_constant_names_the_test_that_re_runs_itself() {
        let (_, module) = module_path!().split_once("::").expect("module path");
        let name = stringify!(contained_git_without_mesh_lanes_is_refused_naming_the_flag);
        let _: fn() = contained_git_without_mesh_lanes_is_refused_naming_the_flag;
        assert_eq!(LANES_OFF_TEST, format!("{module}::{name}"));
    }

    /// Without `--mesh-lanes` nothing called `CgroupRoot::ensure`, so contained git (and every origin
    /// dispatch step built on it) is refused with the typed error naming the flag, never set up lazily.
    #[test]
    fn contained_git_without_mesh_lanes_is_refused_naming_the_flag() {
        const CHILD: &str = "AKORT_MESH_LANES_OFF_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // A fresh process: this binary's other tests may already have set up the cgroup root.
            let status = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args(["--exact", LANES_OFF_TEST, "--test-threads=1"])
                .env(CHILD, "1")
                .status()
                .expect("child");
            assert!(status.success(), "refusal child failed");
            return;
        }
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akg-off-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(root.join("state")).expect("state");
        std::fs::create_dir_all(root.join("data/q")).expect("q");
        std::fs::create_dir_all(root.join("data/ro")).expect("ro");
        let clock: Arc<dyn BootClock> = Arc::new(SystemBootClock);
        let runtime = MeshRuntime::new(clock.clone());
        let launcher = LaneLauncher::new(&runtime).expect("launcher");
        let sandbox = GitSandbox::new(
            ContainmentPolicy::new(),
            &root.join("state"),
            launcher,
            clock,
        )
        .expect("sandbox");
        let git = ContainedGit::private(
            &sandbox,
            &root.join("data/q/q.git"),
            &root.join("data/q"),
            &root.join("data/ro"),
        );
        git.init().expect("host-side init needs no lane");
        let refused = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt")
            .block_on(git.run(&["--version"]));
        let _ = std::fs::remove_dir_all(&root);
        match refused {
            Err(DaemonError::Containment(message)) => {
                assert!(message.contains("--mesh-lanes"), "{message}")
            }
            other => panic!("expected a Containment refusal, got {other:?}"),
        }
    }
}
